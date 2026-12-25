//! The lasting state (wire format sections 5 and 6): which revision the
//! device applied, the block, the isolation with its confirmation window
//! and its end, the release after a silent server, and the report. The
//! clock and the firewall come from outside ([`Now`], [`Enforcer`]), so
//! the tests drive every rule with a fake clock and a fake firewall.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::rules::{Plan, Target};
use super::wire::{self, code, AllowList, Me, StateRefusal};

/// How long an isolation waits for a sealed answer that confirms it.
pub const CONFIRM_WINDOW_MS: u64 = 10 * 60 * 1000;
/// How often the allow list's names are resolved again.
pub const RESOLVE_EVERY_MS: u64 = 5 * 60 * 1000;
/// Sealed answers without a state in a row, and the time they span, that
/// release a lasting state.
pub const SILENT_ANSWERS: usize = 3;
pub const SILENT_SPAN_MS: u64 = 5 * 60 * 1000;
/// How long every tick tries to put an isolation back that is out of force,
/// and how often it goes on after that.
pub const RESTORE_RETRY_MS: u64 = 5 * 60 * 1000;

/// The device's clocks at one moment: the monotonic one in milliseconds
/// since any start, and the wall clock, used only to say times in the
/// report and to carry `until` across a restart.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub mono_ms: u64,
    pub wall: DateTime<Utc>,
}

/// An error of the firewall: a code of section 4.3 or 6 and a short text.
pub type FwError = (&'static str, String);

/// What applies the isolation on the computer.
pub trait Enforcer {
    /// The allow list resolved, with the device's own servers on top and
    /// the system's resolvers. `keep` holds addresses allowed before, which
    /// stay. With `resolve` false the names are not looked up again (only
    /// the resolvers are read). Err when the server's own entries don't
    /// resolve (`server_unresolved`) or the platform can't isolate.
    fn plan(&mut self, allow: &AllowList, keep: &BTreeSet<Target>, resolve: bool) -> Result<Plan, FwError>;
    /// Puts the rules for `plan` in force, replacing NeoDesk's earlier
    /// ones without a moment between the two sets. On Err the rules in
    /// force before stay as they were where the platform can keep them;
    /// [`Enforcer::check`] says whether they did.
    fn isolate(&mut self, plan: &Plan) -> Result<(), FwError>;
    /// Removes every rule of NeoDesk's.
    fn release(&mut self) -> Result<(), String>;
    /// Whether NeoDesk's rules are in the firewall now (Windows keeps them
    /// over a reboot; on Linux the boot unit loaded them). None when the
    /// firewall could not be listed at all, which must not be taken for
    /// "no rules".
    fn rules_present(&mut self) -> Option<bool> {
        Some(false)
    }
    /// Whether the rules for `plan` are in force as the firewall enforces
    /// them now: still there, and not kept out by a policy or a firewall
    /// switched off. Asked at every tick; a platform may answer from its
    /// last look for a while when looking is slow.
    fn check(&mut self, _plan: &Plan) -> Result<(), FwError> {
        Ok(())
    }
}

// Every member has a default: a state file of an older build, without a
// member a later build added, still reads, and never drops a live
// isolation
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedBlock {
    pub action_id: String,
    /// When the device put it in force, device clock.
    pub since: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedIsolation {
    pub action_id: String,
    pub since: String,
    /// The revision that started this isolation; the confirmation is for
    /// it or a higher one.
    pub revision: u64,
    pub confirmed: bool,
    /// When it ends by itself, device clock, carried across a restart.
    pub until: Option<String>,
    pub allow: Value,
    pub allow_version: String,
    pub targets: Vec<(String, u16, bool)>,
    pub resolvers: Vec<String>,
}

/// What survives a restart, in the state file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub revision: u64,
    pub outcome: String,
    pub code: String,
    pub message: String,
    pub it_name: String,
    pub block: Option<SavedBlock>,
    pub isolation: Option<SavedIsolation>,
    pub released_by: String,
}

/// What a local release took away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Released {
    pub block: bool,
    pub isolation: bool,
}

impl Released {
    pub fn any(&self) -> bool {
        self.block || self.isolation
    }
}

/// The lasting state of the device.
pub struct Lasting {
    pub saved: Saved,
    confirm_deadline: Option<u64>,
    until_deadline: Option<u64>,
    last_resolve: Option<u64>,
    /// Monotonic times of the sealed answers without a state, in a row.
    silent: Vec<u64>,
    /// A release of the rules failed and waits for the next try.
    release_pending: bool,
    /// The saved isolation is out of force (the firewall not up yet or
    /// switched off, a failed call): since when, and the next try, monotonic.
    /// It is never given up: its rules can still be there and count again as
    /// soon as the firewall does.
    out_of_force: Option<(u64, u64)>,
    /// The outcome the report had before the rules went out of force; it
    /// comes back when they are in force again.
    lapsed: Option<(String, String, String)>,
    /// The state file couldn't be read: NeoDesk's rules found at the start
    /// stay in force and are reported, until a sealed answer's state
    /// settles what holds.
    unreadable: bool,
}

/// Why the report says what it says while the state file can't be read.
pub const STATE_UNREADABLE: &str = "state_unreadable";

fn allow_to_json(allow: &AllowList) -> Value {
    json!({
        "version": allow.version,
        "entries": allow.entries.iter().map(|e| json!({
            "role": e.role,
            "host": e.host,
            "ports": e.ports.iter().map(|p| json!({"port": p.port, "proto": if p.tcp {"tcp"} else {"udp"}})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn allow_from_json(value: &Value) -> Option<AllowList> {
    // The saved list was checked when it came; read it the same way
    let me = Me { device_id: "d".into(), key_fp: "0".repeat(64) };
    let state = json!({"v": 1, "device_id": "d", "key_fp": "0".repeat(64), "revision": 0,
        "server_time": "2000-01-01T00:00:00.000Z",
        "isolation": {"action_id": "0".repeat(32), "allow": value}});
    wire::parse_state(&state, &me).ok()?.isolation.and_then(|i| i.allow)
}

fn plan_to_saved(plan: &Plan) -> (Vec<(String, u16, bool)>, Vec<String>) {
    (
        plan.targets.iter().map(|t| (t.addr.to_string(), t.port, t.tcp)).collect(),
        plan.resolvers.iter().map(|r| r.to_string()).collect(),
    )
}

pub fn saved_plan(iso: &SavedIsolation) -> Plan {
    Plan {
        targets: iso
            .targets
            .iter()
            .filter_map(|(a, port, tcp)| Some(Target { addr: a.parse().ok()?, port: *port, tcp: *tcp }))
            .collect(),
        resolvers: iso.resolvers.iter().filter_map(|r| r.parse().ok()).collect(),
    }
}

fn is_refusal(code: &str) -> bool {
    matches!(
        code,
        code::SERVER_UNRESOLVED | code::FIREWALL_UNAVAILABLE | code::UNSUPPORTED_OS | code::NOT_ELEVATED
    )
}

impl Lasting {
    /// The state as the file had it, after a start: the 10 minutes of an
    /// unconfirmed isolation begin anew, and `until` counts from the saved
    /// end on the wall clock (the monotonic clock doesn't survive a
    /// restart).
    pub fn load(saved: Saved, now: Now) -> Self {
        let mut s = Self {
            saved,
            confirm_deadline: None,
            until_deadline: None,
            last_resolve: None,
            silent: Vec::new(),
            release_pending: false,
            out_of_force: None,
            lapsed: None,
            unreadable: false,
        };
        if let Some(iso) = &s.saved.isolation {
            if !iso.confirmed {
                s.confirm_deadline = Some(now.mono_ms + CONFIRM_WINDOW_MS);
            }
            if let Some(until) = iso.until.as_deref().and_then(wire::parse_time) {
                let left = (until - now.wall).num_milliseconds().max(0) as u64;
                s.until_deadline = Some(now.mono_ms + left);
            }
        }
        s
    }

    /// After a start whose state file couldn't be read: nothing is known,
    /// and rules found in the firewall stay (see [`Lasting::restore`]).
    pub fn unreadable(now: Now) -> Self {
        let mut s = Self::load(Saved::default(), now);
        s.unreadable = true;
        s
    }

    pub fn blocked(&self) -> bool {
        self.saved.block.is_some()
    }

    pub fn isolated(&self) -> bool {
        self.saved.isolation.is_some()
    }

    pub fn in_force(&self) -> bool {
        self.blocked() || self.isolated()
    }

    /// Whether an isolation waits for its confirmation: the device then
    /// sends a sealed heartbeat at least every minute.
    pub fn awaiting_confirmation(&self) -> bool {
        self.saved.isolation.as_ref().map_or(false, |i| !i.confirmed)
    }

    pub fn it_name(&self) -> &str {
        &self.saved.it_name
    }

    /// When the isolation ends by itself, device clock.
    pub fn isolated_until(&self, now: Now) -> Option<DateTime<Utc>> {
        let deadline = self.until_deadline?;
        self.saved.isolation.as_ref()?;
        Some(now.wall + ChronoDuration::milliseconds(deadline.saturating_sub(now.mono_ms) as i64))
    }

    fn set_outcome(&mut self, outcome: &str, code: &str, message: &str) {
        self.saved.outcome = outcome.to_owned();
        self.saved.code = code.to_owned();
        self.saved.message = message.chars().take(200).collect();
    }

    fn release_isolation(&mut self, enf: &mut dyn Enforcer, by: &str) {
        if self.saved.isolation.is_none() && !self.release_pending {
            return;
        }
        match enf.release() {
            Ok(()) => {
                self.release_pending = false;
            }
            Err(err) => {
                // The rules may still be there: try again at every tick
                hbb_common::log::error!("response: the isolation rules were not removed: {err}");
                self.release_pending = true;
            }
        }
        self.saved.isolation = None;
        self.confirm_deadline = None;
        self.until_deadline = None;
        self.out_of_force = None;
        self.lapsed = None;
        if !by.is_empty() {
            self.saved.released_by = by.to_owned();
        }
    }

    /// A sealed answer arrived. `state` is its `response_state`, None when
    /// it had none. Returns whether anything changed.
    pub fn on_answer(&mut self, state: Option<&Value>, me: &Me, now: Now, enf: &mut dyn Enforcer) -> bool {
        let Some(value) = state else {
            if !self.in_force() {
                self.silent.clear();
                return false;
            }
            self.silent.push(now.mono_ms);
            let n = self.silent.len();
            if n >= SILENT_ANSWERS && now.mono_ms - self.silent[n - SILENT_ANSWERS] >= SILENT_SPAN_MS {
                self.silent.clear();
                self.saved.block = None;
                self.release_isolation(enf, "server_silent");
                self.saved.released_by = "server_silent".to_owned();
                return true;
            }
            return false;
        };
        self.silent.clear();
        let state = match wire::parse_state(value, me) {
            Ok(state) => state,
            Err(StateRefusal::UnknownVersion) => return false,
            Err(StateRefusal::Mismatch(c)) => {
                self.set_outcome("refused", c, "");
                return true;
            }
            Err(StateRefusal::Invalid) => {
                self.set_outcome("refused", code::INVALID_COMMAND, "");
                return true;
            }
        };
        let arrived = now.mono_ms;
        let left_ms = |until: DateTime<Utc>| (until - state.server_time).num_milliseconds();
        // The state file couldn't be read: the server's state settles
        // what holds, whatever its revision, and rules it doesn't name go
        let settle = std::mem::take(&mut self.unreadable);
        let prev_revision = self.saved.revision;
        if settle {
            self.release_pending = true;
        }
        // A sealed answer that carries the isolating revision or a higher
        // one confirms it; the answer that brought it doesn't
        let mut changed = false;
        if let Some(iso) = self.saved.isolation.as_mut() {
            if !iso.confirmed && state.revision >= iso.revision {
                iso.confirmed = true;
                self.confirm_deadline = None;
                changed = true;
            }
        }
        if state.revision < self.saved.revision && !settle {
            return changed;
        }
        if state.revision == self.saved.revision && !settle {
            // Only the allow list and the time left change
            if let (Some(new), Some(iso)) = (state.isolation.as_ref(), self.saved.isolation.as_mut()) {
                if let Some(until) = new.until {
                    let left = left_ms(until).max(0) as u64;
                    self.until_deadline = Some(arrived + left);
                    iso.until = Some(wire::format_time(now.wall + ChronoDuration::milliseconds(left as i64)));
                }
                // A null list keeps the one in force. A new list applies in
                // place even while the rules are out of force: refresh keeps
                // the new addresses saved and retries them, it never releases
                if let Some(allow) = new.allow.as_ref().filter(|a| a.version != iso.allow_version) {
                    changed |= self.refresh(allow, now, enf, true);
                }
            }
            return changed;
        }
        // A higher revision: apply it
        self.saved.revision = state.revision;
        self.saved.released_by.clear();
        self.saved.it_name = state.it_name.clone();
        self.set_outcome("done", "", "");
        match &state.block {
            Some(block) => {
                let since = self
                    .saved
                    .block
                    .as_ref()
                    .map(|b| b.since.clone())
                    .unwrap_or_else(|| wire::format_time(now.wall));
                self.saved.block = Some(SavedBlock { action_id: block.action_id.clone(), since });
            }
            None => self.saved.block = None,
        }
        match &state.isolation {
            None => {
                // Rules nothing saved stands behind go too. The server wants
                // no isolation, so release them even when the firewall can't
                // be listed: a release of nothing is harmless and a release
                // that fails is retried at every tick
                self.release_pending |= self.saved.isolation.is_none() && enf.rules_present() != Some(false);
                self.release_isolation(enf, "");
            }
            Some(new) => {
                let until_left = new.until.map(left_ms);
                if until_left.map_or(false, |left| left <= 0) {
                    // Its end has passed already
                    self.release_isolation(enf, "until");
                    self.saved.released_by = "until".to_owned();
                    return true;
                }
                // A null list keeps the list in force; with none in force
                // there is nothing to isolate with, and never an empty list
                let allow = match new.allow.clone().or_else(|| {
                    self.saved.isolation.as_ref().and_then(|i| allow_from_json(&i.allow))
                }) {
                    Some(allow) => allow,
                    None => {
                        self.set_outcome("refused", code::INVALID_COMMAND, "");
                        // The server still holds the isolation; a pending
                        // release must not take the rules away while no list
                        // can be built yet
                        self.release_pending = false;
                        if settle {
                            self.keep_unreadable(prev_revision);
                            return false;
                        }
                        return true;
                    }
                };
                let keep = self
                    .saved
                    .isolation
                    .as_ref()
                    .map(|i| saved_plan(i).targets)
                    .unwrap_or_default();
                let plan = match enf.plan(&allow, &keep, true) {
                    Ok(plan) => plan,
                    Err((c, message)) => {
                        // The names didn't resolve (often a start before DNS
                        // is up): keep an isolation already in force, keep the
                        // rules found on an unreadable state and settle again
                        // on the next answer, and report the failure
                        let outcome =
                            if is_refusal(c) && state.block.is_none() { "refused" } else { "failed" };
                        if settle {
                            self.keep_unreadable(prev_revision);
                            return false;
                        }
                        self.set_outcome(outcome, c, &message);
                        return true;
                    }
                };
                let (targets, resolvers) = plan_to_saved(&plan);
                // An isolation in force stays confirmed when a new revision
                // keeps it; a new one waits for its confirmation
                let (since, confirmed, revision) = match self.saved.isolation.as_ref() {
                    Some(old) if old.confirmed => (old.since.clone(), true, old.revision),
                    Some(old) => (old.since.clone(), false, state.revision),
                    None => (wire::format_time(now.wall), false, state.revision),
                };
                let until = until_left
                    .map(|left| wire::format_time(now.wall + ChronoDuration::milliseconds(left)));
                let new_isolation = |targets, resolvers| SavedIsolation {
                    action_id: new.action_id.clone(),
                    since: since.clone(),
                    revision,
                    confirmed,
                    until: until.clone(),
                    allow: allow_to_json(&allow),
                    allow_version: allow.version.clone(),
                    targets,
                    resolvers,
                };
                match enf.isolate(&plan) {
                    Ok(()) => {
                        self.until_deadline = until_left.map(|left| arrived + left as u64);
                        if until.is_none() {
                            self.until_deadline = None;
                        }
                        if !confirmed {
                            self.confirm_deadline = Some(arrived + CONFIRM_WINDOW_MS);
                        }
                        self.saved.isolation = Some(new_isolation(targets, resolvers));
                        self.last_resolve = Some(arrived);
                        // In force now: a retry after a start or a lapse is
                        // over, and the report says so at once
                        self.out_of_force = None;
                        self.lapsed = None;
                        self.release_pending = false;
                    }
                    Err((c, message)) => {
                        // The new rules didn't apply.
                        let outcome =
                            if is_refusal(c) && state.block.is_none() { "refused" } else { "failed" };
                        if self.saved.isolation.is_none() {
                            // Nothing was in force. A fresh isolation that
                            // can't be applied is reported failed and not
                            // retried at the same revision (the server
                            // isolates again); but rules found on an
                            // unreadable state stay and the next answer
                            // settles anew.
                            if settle {
                                self.keep_unreadable(prev_revision);
                                return false;
                            }
                            self.set_outcome(outcome, c, &message);
                            return true;
                        }
                        let old_in_force = self.saved.isolation.as_ref().map_or(false, |old| {
                            let old = saved_plan(old);
                            enf.check(&old).is_ok() || enf.isolate(&old).is_ok()
                        });
                        if old_in_force {
                            // The earlier isolation is back in force: it is no
                            // longer out of force, and the change's failure is
                            // reported with no gap.
                            self.out_of_force = None;
                            self.lapsed = None;
                            self.set_outcome(outcome, c, &message);
                            return true;
                        }
                        // An isolation that was in force and can't be set now
                        // (the firewall is off): keep the server's new list
                        // saved and retry it at every tick instead of
                        // releasing it, so a change that arrives while the
                        // firewall is off is not lost.
                        self.until_deadline = until_left.map(|left| arrived + left as u64);
                        if until.is_none() {
                            self.until_deadline = None;
                        }
                        if !confirmed {
                            self.confirm_deadline = Some(arrived + CONFIRM_WINDOW_MS);
                        }
                        self.saved.isolation = Some(new_isolation(targets, resolvers));
                        self.last_resolve = Some(arrived);
                        self.release_pending = false;
                        self.lapse(c, &message, now);
                    }
                }
            }
        }
        true
    }

    /// The server still wants the isolation but it could not be put in force
    /// while settling an unreadable state (DNS not up yet, the firewall not
    /// ready, or no list to build one from). Keep the rules found on disk,
    /// leave the state unreadable so the next answer settles it anew whatever
    /// its revision, and don't advance or persist a released state.
    fn keep_unreadable(&mut self, prev_revision: u64) {
        self.unreadable = true;
        self.release_pending = false;
        self.saved.revision = prev_revision;
    }

    /// Applies `allow` in place, keeping every address allowed before.
    fn refresh(&mut self, allow: &AllowList, now: Now, enf: &mut dyn Enforcer, resolve: bool) -> bool {
        let Some(iso) = self.saved.isolation.as_ref() else {
            return false;
        };
        let old = saved_plan(iso);
        if resolve {
            self.last_resolve = Some(now.mono_ms);
        }
        let plan = match enf.plan(allow, &old.targets, resolve) {
            Ok(plan) => plan,
            Err((c, message)) => {
                hbb_common::log::warn!("response: the allow list was not refreshed: {c} {message}");
                return false;
            }
        };
        if plan == old && iso.allow_version == allow.version {
            return false;
        }
        let mut applied = false;
        if plan != old {
            if let Err((c, message)) = enf.isolate(&plan) {
                // The old rules go back unless the platform kept them
                hbb_common::log::error!("response: the refreshed rules failed ({c}): {message}");
                if enf.check(&old).is_err() && enf.isolate(&old).is_err() {
                    // The old rules aren't in force either (the firewall is
                    // off): keep the new list saved and retry at every tick
                    // instead of releasing the isolation
                    let (targets, resolvers) = plan_to_saved(&plan);
                    {
                        let iso = self.saved.isolation.as_mut().unwrap();
                        iso.targets = targets;
                        iso.resolvers = resolvers;
                        iso.allow = allow_to_json(allow);
                        iso.allow_version = allow.version.clone();
                    }
                    self.lapse(c, &message, now);
                } else {
                    // The old rules are in force again: the isolation is no
                    // longer out of force, even though the new list didn't
                    // apply, so the report says isolated at once
                    self.out_of_force = None;
                    if let Some((outcome, c, message)) = self.lapsed.take() {
                        self.set_outcome(&outcome, &c, &message);
                    }
                }
                return true;
            }
            applied = true;
        }
        let (targets, resolvers) = plan_to_saved(&plan);
        {
            let iso = self.saved.isolation.as_mut().unwrap();
            iso.targets = targets;
            iso.resolvers = resolvers;
            iso.allow = allow_to_json(allow);
            iso.allow_version = allow.version.clone();
        }
        if applied {
            // The new list is in force now: no longer out of force, and the
            // outcome from before the lapse comes back
            self.out_of_force = None;
            if let Some((outcome, c, message)) = self.lapsed.take() {
                self.set_outcome(&outcome, &c, &message);
            }
        }
        true
    }

    /// Runs the timers: the confirmation window, the end of the isolation,
    /// the new resolution of names every 5 minutes and of the system's
    /// resolvers each time. Returns whether anything changed.
    pub fn tick(&mut self, now: Now, enf: &mut dyn Enforcer) -> bool {
        if self.release_pending && self.saved.isolation.is_none() && !self.unreadable {
            self.release_isolation(enf, "");
        }
        if self.saved.isolation.is_none() {
            return false;
        }
        if self.confirm_deadline.map_or(false, |at| now.mono_ms >= at) {
            self.release_isolation(enf, "server_unreachable");
            return true;
        }
        if self.until_deadline.map_or(false, |at| now.mono_ms >= at) {
            self.release_isolation(enf, "until");
            return true;
        }
        if let (Some((since, next)), Some(iso)) = (self.out_of_force, self.saved.isolation.as_ref()) {
            if now.mono_ms < next {
                return false;
            }
            return match enf.isolate(&saved_plan(iso)) {
                Ok(()) => {
                    self.out_of_force = None;
                    if let Some((outcome, c, message)) = self.lapsed.take() {
                        self.set_outcome(&outcome, &c, &message);
                    }
                    true
                }
                Err((c, message)) => {
                    if now.mono_ms.saturating_sub(since) >= RESTORE_RETRY_MS {
                        hbb_common::log::error!("response: the isolation is still not back ({c}): {message}");
                        self.out_of_force = Some((since, now.mono_ms + RESTORE_RETRY_MS));
                    }
                    let before = self.saved.clone();
                    self.set_outcome("failed", c, &message);
                    self.saved != before
                }
            };
        }
        // The rules can go without NeoDesk: a firewall service that flushes
        // the ruleset, a policy that keeps local rules out of force. They
        // go back at once; when they can't, the report says not isolated,
        // with the reason, and the device tries again
        if let Some(iso) = self.saved.isolation.as_ref() {
            let plan = saved_plan(iso);
            if let Err((c, message)) = enf.check(&plan) {
                hbb_common::log::warn!("response: the isolation is not in force ({c}): {message}; applying it again");
                if let Err((c, message)) = enf.isolate(&plan) {
                    hbb_common::log::error!("response: the isolation is not back ({c}): {message}");
                    self.lapse(c, &message, now);
                    return true;
                }
            }
        }
        let resolve = self
            .last_resolve
            .map_or(true, |at| now.mono_ms.saturating_sub(at) >= RESOLVE_EVERY_MS);
        let allow = self
            .saved
            .isolation
            .as_ref()
            .and_then(|i| allow_from_json(&i.allow));
        match allow {
            Some(allow) => self.refresh(&allow, now, enf, resolve),
            None => false,
        }
    }

    /// Puts the saved isolation back in force after a start, before any
    /// other connection: with the addresses saved, without asking DNS.
    pub fn restore(&mut self, enf: &mut dyn Enforcer, now: Now) {
        let Some(iso) = self.saved.isolation.as_ref() else {
            if self.unreadable {
                // Nothing to keep only when the firewall was listed and holds
                // no rule of NeoDesk's; a listing that failed keeps them
                match enf.rules_present() {
                    Some(false) => self.unreadable = false,
                    _ => hbb_common::log::warn!(
                        "response: the state file can't be read; the isolation rules found stay until the server's state arrives"
                    ),
                }
            }
            return;
        };
        // Rules the firewall kept and enforces (Windows over a reboot, the
        // boot unit on Linux) stay as they are
        let plan = saved_plan(iso);
        if enf.check(&plan).is_ok() {
            return;
        }
        if let Err((c, message)) = enf.isolate(&plan) {
            // A start-up race (the firewall service not up yet) is no
            // reason to give the isolation up: try again for a while
            hbb_common::log::warn!("response: the isolation is not back yet ({c}): {message}");
            self.lapse(c, &message, now);
        }
    }

    /// The rules are out of force and couldn't go back: the report says
    /// not isolated with the reason, and the ticks try again, after
    /// [`RESTORE_RETRY_MS`] less often.
    fn lapse(&mut self, c: &str, message: &str, now: Now) {
        if self.lapsed.is_none() {
            self.lapsed = Some((self.saved.outcome.clone(), self.saved.code.clone(), self.saved.message.clone()));
        }
        self.set_outcome("failed", c, message);
        if self.out_of_force.is_none() {
            self.out_of_force = Some((now.mono_ms, now.mono_ms));
        }
    }

    /// Rules with no saved isolation behind them go, once after a start: a
    /// process stopped in the middle of an isolation left them without
    /// saving it, and nothing would ever report or release them.
    pub fn drop_unsaved_rules(&mut self, enf: &mut dyn Enforcer) {
        if self.saved.isolation.is_some() || self.release_pending || self.unreadable || enf.rules_present() != Some(true) {
            return;
        }
        hbb_common::log::info!("response: removing isolation rules that no saved state stands behind");
        self.release_pending = true;
        self.release_isolation(enf, "");
    }

    /// Whether the isolation is in force: saved and not waiting to be put
    /// back after a start.
    fn isolation_in_force(&self) -> bool {
        self.saved.isolation.is_some() && self.out_of_force.is_none()
    }

    /// An administrator of the device released block and isolation
    /// (section 5.4). Returns whether anything was in force.
    pub fn release_local(&mut self, enf: &mut dyn Enforcer) -> Released {
        let was = Released { block: self.blocked(), isolation: self.isolated() || self.unreadable };
        self.unreadable = false;
        self.saved.block = None;
        // The rules go even when the state says nothing is in force
        self.release_pending = true;
        self.release_isolation(enf, "");
        if was.any() {
            self.saved.released_by = "local_admin".to_owned();
        }
        was
    }

    /// `response_report` (section 6).
    pub fn report(&self, now: Now) -> Value {
        let s = &self.saved;
        if self.unreadable {
            return json!({
                "v": 1,
                "revision": 0,
                "outcome": "failed",
                "code": STATE_UNREADABLE,
                "message": "The saved state can't be read; the isolation rules found stay until the server's state arrives.",
                "blocked": false,
                "blocked_since": "",
                "isolated": true,
                "isolated_since": "",
                "isolated_until": "",
                "allow_version": "",
                "confirmed": false,
                "released_by": "",
            });
        }
        json!({
            "v": 1,
            "revision": s.revision,
            "outcome": s.outcome,
            "code": s.code,
            "message": s.message,
            "blocked": s.block.is_some(),
            "blocked_since": s.block.as_ref().map(|b| b.since.clone()).unwrap_or_default(),
            "isolated": self.isolation_in_force(),
            "isolated_since": s.isolation.as_ref().map(|i| i.since.clone()).unwrap_or_default(),
            "isolated_until": self.isolated_until(now).map(wire::format_time).unwrap_or_default(),
            "allow_version": s.isolation.as_ref().map(|i| i.allow_version.clone()).unwrap_or_default(),
            "confirmed": s.isolation.as_ref().map_or(false, |i| i.confirmed),
            "released_by": s.released_by,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    /// A firewall that remembers what is in force.
    #[derive(Default)]
    struct Fake {
        rules: Option<Plan>,
        fail_isolate: Option<&'static str>,
        /// The failure happens once, the next isolate works
        fail_once: bool,
        unresolved: bool,
        resolves: usize,
        /// The address the server's name resolves to now
        api_addr: Option<&'static str>,
        resolvers: Vec<&'static str>,
        releases: usize,
        /// The rules are there but out of force (a policy, the firewall
        /// off): the check fails and so does a new apply
        out_of_force: Option<&'static str>,
        /// A failed apply leaves the rules in force before as they were
        /// (Linux's one transaction, Windows' new set removed alone)
        keeps_on_failure: bool,
        /// The firewall can't be listed at all (rules_present can't tell)
        list_fails: bool,
        isolates: usize,
    }

    impl Enforcer for Fake {
        fn plan(&mut self, allow: &AllowList, keep: &BTreeSet<Target>, resolve: bool) -> Result<Plan, FwError> {
            if self.unresolved {
                return Err((code::SERVER_UNRESOLVED, "no address".into()));
            }
            if resolve {
                self.resolves += 1;
            }
            let mut targets = keep.clone();
            for e in &allow.entries {
                let addr: IpAddr = match e.host.parse() {
                    Ok(a) => a,
                    Err(_) => self.api_addr.unwrap_or("192.0.2.10").parse().unwrap(),
                };
                for p in &e.ports {
                    targets.insert(Target { addr, port: p.port, tcp: p.tcp });
                }
            }
            Ok(Plan { targets, resolvers: self.resolvers.iter().map(|r| r.parse().unwrap()).collect() })
        }
        fn isolate(&mut self, plan: &Plan) -> Result<(), FwError> {
            self.isolates += 1;
            if let Some(c) = self.out_of_force {
                return Err((c, "out of force".into()));
            }
            if let Some(c) = self.fail_isolate {
                if !self.keeps_on_failure {
                    self.rules = None;
                }
                if self.fail_once {
                    self.fail_isolate = None;
                }
                return Err((c, "broken".into()));
            }
            self.rules = Some(plan.clone());
            Ok(())
        }
        fn release(&mut self) -> Result<(), String> {
            self.rules = None;
            self.releases += 1;
            Ok(())
        }
        fn rules_present(&mut self) -> Option<bool> {
            if self.list_fails {
                return None;
            }
            Some(self.rules.is_some())
        }
        fn check(&mut self, _plan: &Plan) -> Result<(), FwError> {
            if let Some(c) = self.out_of_force {
                return Err((c, "out of force".into()));
            }
            if self.rules.is_some() {
                Ok(())
            } else {
                Err((code::FAILED, "gone".into()))
            }
        }
    }

    fn me() -> Me {
        Me { device_id: "123456789".into(), key_fp: "a".repeat(64) }
    }

    fn at(mono_s: u64) -> Now {
        Now {
            mono_ms: mono_s * 1000,
            wall: wire::parse_time("2026-12-07T10:00:00.000Z").unwrap()
                + ChronoDuration::seconds(mono_s as i64),
        }
    }

    fn state(revision: u64, block: bool, isolate: bool, until: Option<&str>, version: char) -> Value {
        json!({
            "v": 1, "device_id": "123456789", "key_fp": "a".repeat(64),
            "revision": revision,
            "server_time": "2026-12-07T10:00:00.000Z",
            "it_name": "Example Ltd",
            "block_sessions": if block { json!({"since": "2026-12-07T09:58:00.000Z", "action_id": "b".repeat(32)}) } else { Value::Null },
            "isolation": if isolate { json!({
                "since": "2026-12-07T10:00:00.000Z",
                "until": until,
                "action_id": "1".repeat(32),
                "allow": {"version": version.to_string().repeat(64), "entries": [
                    {"role": "api", "host": "desk.example.com", "ports": [{"port": 443, "proto": "tcp"}]}
                ]}
            }) } else { Value::Null },
        })
    }

    fn fresh() -> Lasting {
        Lasting::load(Saved::default(), at(0))
    }

    #[test]
    fn a_higher_revision_isolates_and_reports_it_unconfirmed() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        assert!(s.on_answer(Some(&state(1, true, true, None, 'c')), &me(), at(0), &mut fw));
        assert!(fw.rules.is_some());
        let r = s.report(at(1));
        assert_eq!(r["revision"], 1);
        assert_eq!(r["outcome"], "done");
        assert_eq!(r["blocked"], true);
        assert_eq!(r["isolated"], true);
        assert_eq!(r["confirmed"], false);
        assert_eq!(r["allow_version"], "c".repeat(64));
        assert_eq!(r["isolated_until"], "");
    }

    #[test]
    fn a_lower_or_equal_revision_changes_nothing() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(5, true, false, None, 'c')), &me(), at(0), &mut fw);
        // A lower revision that would release is ignored
        s.on_answer(Some(&state(4, false, false, None, 'c')), &me(), at(1), &mut fw);
        assert!(s.blocked());
        // So is an equal one that says something else
        s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(2), &mut fw);
        assert!(s.blocked());
        assert!(!s.isolated());
        assert!(fw.rules.is_none());
        assert_eq!(s.report(at(3))["revision"], 5);
    }

    #[test]
    fn a_state_for_another_device_or_key_is_ignored_and_reported() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        let mut other = state(3, true, false, None, 'c');
        other["device_id"] = json!("1");
        s.on_answer(Some(&other), &me(), at(0), &mut fw);
        assert!(!s.blocked());
        assert_eq!(s.report(at(0))["code"], "wrong_device");
        let mut other = state(3, true, false, None, 'c');
        other["key_fp"] = json!("f".repeat(64));
        s.on_answer(Some(&other), &me(), at(0), &mut fw);
        assert!(!s.blocked());
        assert_eq!(s.report(at(0))["code"], "wrong_key");
    }

    #[test]
    fn an_unconfirmed_isolation_rolls_back_after_ten_minutes() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        assert!(!s.tick(at(599), &mut fw));
        assert!(fw.rules.is_some());
        assert!(s.tick(at(600), &mut fw));
        assert!(fw.rules.is_none());
        let r = s.report(at(601));
        assert_eq!(r["isolated"], false);
        assert_eq!(r["released_by"], "server_unreachable");
        // The same revision is not applied again, only a higher one
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(700), &mut fw);
        assert!(fw.rules.is_none());
        s.on_answer(Some(&state(3, false, true, None, 'c')), &me(), at(800), &mut fw);
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(801))["released_by"], "");
    }

    #[test]
    fn a_confirmed_isolation_holds_when_the_server_goes_away() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        // The next sealed answer carries the revision: confirmed
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(60), &mut fw);
        assert_eq!(s.report(at(61))["confirmed"], true);
        assert!(!s.awaiting_confirmation());
        // No answer for hours: still isolated
        for minute in 2..600 {
            s.tick(at(minute * 60), &mut fw);
        }
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(36_000))["isolated"], true);
    }

    #[test]
    fn a_higher_revision_that_keeps_a_confirmed_isolation_doesnt_roll_it_back() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(60), &mut fw);
        // The block is added: revision 3 keeps the isolation
        s.on_answer(Some(&state(3, true, true, None, 'c')), &me(), at(120), &mut fw);
        assert_eq!(s.report(at(121))["confirmed"], true);
        // Then the server goes away for good
        s.tick(at(120 + 3600), &mut fw);
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(4000))["isolated"], true);
    }

    #[test]
    fn the_answer_that_brings_the_isolation_does_not_confirm_it() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        assert!(s.awaiting_confirmation());
        // A lower revision confirms nothing either
        s.on_answer(Some(&state(1, false, false, None, 'c')), &me(), at(10), &mut fw);
        assert!(s.awaiting_confirmation());
    }

    #[test]
    fn a_restart_inside_the_window_starts_it_anew_and_keeps_a_confirmation() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        // Restarted after 9 minutes: 10 more minutes
        let mut s = Lasting::load(s.saved.clone(), at(540));
        s.restore(&mut fw, at(540));
        assert!(!s.tick(at(1139), &mut fw));
        assert!(s.tick(at(1140), &mut fw));
        assert_eq!(s.saved.released_by, "server_unreachable");
        // Confirmed, restarted: holds
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(30), &mut fw);
        let mut s = Lasting::load(s.saved.clone(), at(40));
        s.restore(&mut fw, at(40));
        assert!(!s.tick(at(5000), &mut fw));
        assert!(s.isolated());
    }

    #[test]
    fn a_start_keeps_the_rules_the_firewall_kept() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        let releases = fw.releases;
        // The firewall can't take rules yet, but it kept NeoDesk's
        fw.fail_isolate = Some(code::FIREWALL_UNAVAILABLE);
        fw.rules = Some(Plan::default());
        let mut s = Lasting::load(s.saved.clone(), at(100));
        s.restore(&mut fw, at(100));
        assert_eq!(fw.releases, releases, "kept rules must not be removed");
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(101))["isolated"], true);
    }

    #[test]
    fn rules_without_a_saved_isolation_go_after_a_start() {
        let (s, mut fw) = (fresh(), Fake::default());
        // A process stopped in the middle of an isolation: the rules are
        // there, the state never said so
        fw.rules = Some(Plan::default());
        let mut s = Lasting::load(s.saved.clone(), at(100));
        s.restore(&mut fw, at(100));
        s.drop_unsaved_rules(&mut fw);
        assert!(fw.rules.is_none(), "rules nothing stands behind must go");
        assert_eq!(fw.releases, 1);
        assert_eq!(s.report(at(101))["isolated"], false);
        // With a saved isolation they stay
        let (mut t, mut fw) = (fresh(), Fake::default());
        t.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        let releases = fw.releases;
        t.drop_unsaved_rules(&mut fw);
        assert_eq!(fw.releases, releases);
        assert!(fw.rules.is_some());
    }

    #[test]
    fn rules_that_vanish_go_back_at_the_next_tick() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        let plan = fw.rules.clone();
        // nftables.service flushed the ruleset
        fw.rules = None;
        s.tick(at(25), &mut fw);
        assert_eq!(fw.rules, plan, "the rules must go back at the next tick");
        let r = s.report(at(26));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["outcome"], "done");
    }

    #[test]
    fn rules_kept_out_of_force_are_reported_with_the_reason_until_they_are_back() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // A policy keeps local rules out of force: they are there, Windows
        // doesn't enforce them, and a new apply is refused
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        assert!(s.tick(at(25), &mut fw));
        let r = s.report(at(26));
        assert_eq!(r["isolated"], false, "rules out of force are no isolation");
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["code"], code::FIREWALL_UNAVAILABLE);
        // The policy goes: the next tick puts the rules back, and the
        // report is as before
        fw.out_of_force = None;
        assert!(s.tick(at(40), &mut fw));
        let r = s.report(at(41));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["confirmed"], true);
        assert_eq!(r["outcome"], "done");
        assert_eq!(r["code"], "");
    }

    #[test]
    fn an_unreadable_state_file_keeps_the_rules_until_the_servers_state() {
        // NeoDesk's rules are there, the state file can't be read
        let mut fw = Fake { rules: Some(Plan::default()), ..Fake::default() };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        s.drop_unsaved_rules(&mut fw);
        s.tick(at(15), &mut fw);
        assert!(fw.rules.is_some(), "rules must stay while the state is unknown");
        assert_eq!(fw.releases, 0);
        let r = s.report(at(16));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["code"], STATE_UNREADABLE);
        // The server's state settles it: nothing in force, the rules go
        assert!(s.on_answer(Some(&state(4, false, false, None, 'c')), &me(), at(20), &mut fw));
        assert!(fw.rules.is_none());
        let r = s.report(at(21));
        assert_eq!(r["isolated"], false);
        assert_eq!(r["revision"], 4);
        assert_eq!(r["code"], "");
        // Or it isolates: the server's rules replace the ones found
        let mut fw = Fake { rules: Some(Plan::default()), ..Fake::default() };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        // The same revision the device can't know it had
        assert!(s.on_answer(Some(&state(0, false, true, None, 'c')), &me(), at(20), &mut fw));
        assert_ne!(fw.rules, Some(Plan::default()));
        assert_eq!(s.report(at(21))["isolated"], true);
        s.tick(at(35), &mut fw);
        assert!(fw.rules.is_some());
        // With no rule of NeoDesk's there is nothing to keep
        let mut fw = Fake::default();
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        let r = s.report(at(1));
        assert_eq!(r["isolated"], false);
        assert_eq!(r["code"], "");
    }

    #[test]
    fn a_state_file_without_a_newer_member_still_reads() {
        let saved: Saved = serde_json::from_str(
            r#"{"revision":3,"outcome":"done","isolation":{"action_id":"x","since":"2026-12-07T10:00:00.000Z","revision":3,"confirmed":true}}"#,
        )
        .unwrap();
        assert_eq!(saved.revision, 3);
        assert!(saved.isolation.as_ref().map_or(false, |i| i.confirmed));
        assert_eq!(saved.released_by, "");
    }

    #[test]
    fn a_higher_revision_during_the_start_retry_is_reported_at_once() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        fw.rules = None;
        fw.fail_isolate = Some(code::FIREWALL_UNAVAILABLE);
        fw.fail_once = true;
        let mut s = Lasting::load(s.saved.clone(), at(100));
        s.restore(&mut fw, at(100));
        assert_eq!(s.report(at(101))["isolated"], false);
        // The firewall is up; a higher revision comes before the next tick
        assert!(s.on_answer(Some(&state(3, false, true, None, 'd')), &me(), at(102), &mut fw));
        let r = s.report(at(102));
        assert!(fw.rules.is_some());
        assert_eq!(r["isolated"], true, "applied, so reported isolated at once");
        assert_eq!(r["outcome"], "done");
    }

    #[test]
    fn a_failed_new_set_leaves_the_old_one_in_force_without_a_gap() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        let old = fw.rules.clone();
        // The new set fails; the platform kept the old one through it
        fw.api_addr = Some("192.0.2.11");
        fw.fail_isolate = Some(code::FAILED);
        fw.keeps_on_failure = true;
        let isolates = fw.isolates;
        s.on_answer(Some(&state(3, false, true, None, 'd')), &me(), at(10), &mut fw);
        assert_eq!(fw.isolates, isolates + 1, "the old set must not be taken out and put back");
        assert_eq!(fw.rules, old);
        assert_eq!(fw.releases, 0);
        let r = s.report(at(11));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["outcome"], "failed");
    }

    #[test]
    fn a_start_race_retries_instead_of_giving_the_isolation_up() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // After a reboot nothing is in force and the firewall isn't up
        fw.rules = None;
        fw.fail_isolate = Some(code::FIREWALL_UNAVAILABLE);
        let mut s = Lasting::load(s.saved.clone(), at(100));
        s.restore(&mut fw, at(100));
        // Not reported isolated while nothing is in force, but not given up
        assert_eq!(s.report(at(101))["isolated"], false);
        s.tick(at(115), &mut fw);
        // The firewall is up now
        fw.fail_isolate = None;
        assert!(s.tick(at(130), &mut fw));
        assert!(fw.rules.is_some());
        let r = s.report(at(131));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["confirmed"], true);
    }

    #[test]
    fn an_isolation_out_of_force_is_never_given_up_and_can_still_be_released() {
        let out = || {
            let (mut s, mut fw) = (fresh(), Fake::default());
            s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
            s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
            // The firewall is switched off: the rules are there and don't count
            fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
            assert!(s.tick(at(100), &mut fw));
            for seconds in (115..3600).step_by(15) {
                s.tick(at(seconds), &mut fw);
                let r = s.report(at(seconds));
                assert_eq!((&r["isolated"], &r["outcome"]), (&json!(false), &json!("failed")), "{seconds}");
            }
            (s, fw)
        };
        // At every tick for five minutes, then every five minutes
        let (mut s, mut fw) = out();
        assert!((25..45).contains(&fw.isolates), "{}", fw.isolates);
        // It is on again, an hour later
        fw.out_of_force = None;
        s.tick(at(3900), &mut fw);
        let r = s.report(at(3900));
        assert_eq!((&r["isolated"], &r["outcome"]), (&json!(true), &json!("done")));

        // The server ends it while it is out of force: the rules go
        let (mut s, mut fw) = out();
        assert!(fw.rules.is_some());
        s.on_answer(Some(&state(3, false, false, None, 'c')), &me(), at(3600), &mut fw);
        assert!(fw.rules.is_none());
        let r = s.report(at(3600));
        assert_eq!((&r["isolated"], &r["outcome"]), (&json!(false), &json!("done")));
        // And so does its own end
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, Some("2026-12-07T12:10:00.000Z"), 'c')), &me(), at(0), &mut fw);
        let ends = s.until_deadline.unwrap() / 1000;
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        s.tick(at(15), &mut fw);
        s.tick(at(ends + 1), &mut fw);
        assert!(fw.rules.is_none() && !s.isolated());
    }

    #[test]
    fn a_failed_listing_at_start_keeps_an_isolated_computer_isolated() {
        // The state file can't be read and NeoDesk's rules are there, but the
        // firewall can't be listed yet at the start
        let mut fw = Fake { rules: Some(Plan::default()), list_fails: true, ..Default::default() };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        // The listing works again on a later look: the rules must not be taken
        // for leftovers and removed
        fw.list_fails = false;
        s.drop_unsaved_rules(&mut fw);
        assert!(fw.rules.is_some(), "a listing that failed at the start must not drop the rules");
    }

    #[test]
    fn a_change_that_arrives_while_the_firewall_is_off_keeps_the_isolation() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // The firewall is switched off: the new and the old rules both fail
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        // A higher revision adds a block and keeps the isolation
        assert!(s.on_answer(Some(&state(3, true, true, None, 'c')), &me(), at(20), &mut fw));
        let r = s.report(at(21));
        assert_eq!(r["revision"], 3);
        assert_eq!(r["blocked"], true);
        assert_eq!(r["isolated"], false, "out of force while the firewall is off");
        assert_eq!(r["released_by"], "", "the isolation must not be released");
        // A later answer with the same revision and a new list must not release
        // it either while it is out of force
        s.on_answer(Some(&state(3, true, true, None, 'd')), &me(), at(30), &mut fw);
        assert_eq!(s.report(at(31))["released_by"], "");
        // The firewall comes back: the next tick puts the isolation in force
        fw.out_of_force = None;
        assert!(s.tick(at(40), &mut fw));
        assert!(fw.rules.is_some());
        let r = s.report(at(41));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["outcome"], "done");
    }

    #[test]
    fn a_broken_state_and_an_answer_without_a_list_keeps_the_rules() {
        // The state file can't be read and NeoDesk's rules are there
        let mut fw = Fake { rules: Some(Plan::default()), ..Default::default() };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        // The server holds the isolation but sends no list yet (it took the
        // isolation from the device's report and can't build one): the rules
        // stay and the state stays unreadable, not released
        let mut ans = state(5, false, true, None, 'c');
        ans["isolation"]["allow"] = Value::Null;
        assert!(!s.on_answer(Some(&ans), &me(), at(10), &mut fw));
        assert_eq!(s.report(at(11))["isolated"], true);
        assert_eq!(s.report(at(11))["code"], STATE_UNREADABLE);
        s.tick(at(25), &mut fw);
        assert!(fw.rules.is_some(), "the rules stay while the server still wants isolation");
        // A later answer brings the list: now it settles, isolates and saves
        assert!(s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(30), &mut fw));
        assert!(fw.rules.is_some());
        let r = s.report(at(31));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["revision"], 5);
        assert_eq!(r["allow_version"], "c".repeat(64));
    }

    #[test]
    fn a_broken_state_whose_names_dont_resolve_keeps_the_rules() {
        let mut fw = Fake { rules: Some(Plan::default()), unresolved: true, ..Default::default() };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        // The server wants the isolation but its names don't resolve yet (a
        // start before DNS is up): the rules stay, not released
        assert!(!s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(10), &mut fw));
        assert_eq!(s.report(at(11))["isolated"], true);
        s.tick(at(25), &mut fw);
        assert!(fw.rules.is_some(), "a start that can't resolve must not drop the rules");
        // DNS comes up: the next answer settles and isolates
        fw.unresolved = false;
        assert!(s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(30), &mut fw));
        assert!(fw.rules.is_some());
        let r = s.report(at(31));
        assert_eq!(r["isolated"], true);
        assert_eq!(r["revision"], 5);
    }

    #[test]
    fn a_broken_state_whose_firewall_is_off_keeps_the_rules() {
        let mut fw = Fake {
            rules: Some(Plan::default()),
            out_of_force: Some(code::FIREWALL_UNAVAILABLE),
            ..Default::default()
        };
        let mut s = Lasting::unreadable(at(0));
        s.restore(&mut fw, at(0));
        // The firewall is off: the server's isolation can't be put in force,
        // but the rules found stay and the state stays unreadable
        assert!(!s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(10), &mut fw));
        assert_eq!(s.report(at(11))["isolated"], true);
        s.tick(at(25), &mut fw);
        assert!(fw.rules.is_some(), "a firewall that is off must not drop the rules");
        // The firewall comes back: the next answer settles and isolates
        fw.out_of_force = None;
        assert!(s.on_answer(Some(&state(5, false, true, None, 'c')), &me(), at(30), &mut fw));
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(31))["isolated"], true);
    }

    #[test]
    fn a_change_that_fails_while_the_old_isolation_is_back_stays_isolated_and_failed() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // The firewall goes off and the isolation lapses out of force
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        assert!(s.tick(at(20), &mut fw));
        assert_eq!(s.report(at(21))["isolated"], false);
        // The firewall holds the old rules again, but a change at a higher
        // revision can't be applied
        fw.out_of_force = None;
        fw.fail_isolate = Some("failed");
        fw.fail_once = true;
        fw.keeps_on_failure = true;
        assert!(s.on_answer(Some(&state(3, true, true, None, 'd')), &me(), at(30), &mut fw));
        let r = s.report(at(31));
        assert_eq!(r["isolated"], true, "the old isolation is back in force");
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["revision"], 3);
        // The next tick must not report the failed change as done
        assert!(!s.tick(at(40), &mut fw));
        assert_eq!(s.report(at(41))["outcome"], "failed");
        assert_eq!(s.report(at(41))["isolated"], true);
    }

    #[test]
    fn a_new_list_at_the_same_revision_applies_while_the_firewall_is_off() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // The firewall goes off and the isolation lapses out of force
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        assert!(s.tick(at(15), &mut fw));
        // The server then moves its address and sends a new list at the same
        // revision, while the isolation is still out of force
        fw.api_addr = Some("192.0.2.99");
        s.on_answer(Some(&state(2, false, true, None, 'd')), &me(), at(20), &mut fw);
        // The new list is kept, not dropped for being out of force
        assert_eq!(s.report(at(21))["allow_version"], "d".repeat(64));
        // The firewall comes back: the saved new list is what goes in force
        fw.out_of_force = None;
        assert!(s.tick(at(30), &mut fw));
        let rules = fw.rules.clone().unwrap();
        let addrs: BTreeSet<String> = rules.targets.iter().map(|t| t.addr.to_string()).collect();
        assert!(addrs.contains("192.0.2.99"), "the new address must be in force");
        assert_eq!(s.report(at(31))["isolated"], true);
    }

    #[test]
    fn a_new_list_that_fails_while_the_old_stays_in_force_reports_isolated() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // The isolation lapses out of force
        fw.out_of_force = Some(code::FIREWALL_UNAVAILABLE);
        assert!(s.tick(at(15), &mut fw));
        assert_eq!(s.report(at(16))["isolated"], false);
        // The firewall is back, but a new list at the same revision can't be
        // applied while the old rules stay in force
        fw.out_of_force = None;
        fw.fail_isolate = Some("failed");
        fw.fail_once = true;
        fw.keeps_on_failure = true;
        fw.api_addr = Some("192.0.2.99");
        s.on_answer(Some(&state(2, false, true, None, 'd')), &me(), at(20), &mut fw);
        let r = s.report(at(21));
        assert_eq!(r["isolated"], true, "the old rules are in force, the report must say so at once");
        assert_eq!(r["outcome"], "done");
    }

    #[test]
    fn a_release_with_an_unlistable_firewall_removes_leftover_rules() {
        // A crash left NeoDesk's rules with no saved isolation, and the
        // firewall can't be listed yet
        let mut fw = Fake { rules: Some(Plan::default()), list_fails: true, ..Default::default() };
        let mut s = fresh();
        // The server says there is no isolation: the leftover rules go even
        // though the firewall can't be listed
        s.on_answer(Some(&state(5, false, false, None, 'c')), &me(), at(0), &mut fw);
        assert!(fw.rules.is_none(), "leftover rules must be removed on an explicit release");
    }

    #[test]
    fn a_release_takes_rules_that_nothing_saved_stands_behind() {
        let (mut s, mut fw) = (fresh(), Fake { rules: Some(Plan::default()), ..Fake::default() });
        s.on_answer(Some(&state(3, false, false, None, 'c')), &me(), at(0), &mut fw);
        assert!(fw.rules.is_none());
    }

    #[test]
    fn until_counts_on_the_monotonic_clock_from_the_servers_time() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        // server_time 10:00:00, until 10:30:00: 30 minutes from arrival,
        // whatever the device's wall clock says
        let mut now = at(100);
        now.wall = wire::parse_time("2031-01-01T00:00:00.000Z").unwrap();
        s.on_answer(Some(&state(2, false, true, Some("2026-12-07T10:30:00.000Z"), 'c')), &me(), now, &mut fw);
        s.on_answer(Some(&state(2, false, true, Some("2026-12-07T10:30:00.000Z"), 'c')), &me(), at(110), &mut fw);
        assert_eq!(s.report(at(110))["confirmed"], true);
        // The second answer said the same server_time, so the count starts
        // again from it: 30 minutes from 110 s
        assert!(!s.tick(at(110 + 1799), &mut fw));
        assert!(s.tick(at(110 + 1800), &mut fw));
        assert!(fw.rules.is_none());
        assert_eq!(s.report(at(2000))["released_by"], "until");
    }

    #[test]
    fn an_until_in_the_past_does_not_isolate() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, Some("2026-12-07T09:00:00.000Z"), 'c')), &me(), at(0), &mut fw);
        assert!(fw.rules.is_none());
        assert_eq!(s.report(at(1))["released_by"], "until");
    }

    #[test]
    fn three_silent_answers_over_five_minutes_release_both() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(60), &mut fw);
        // Three answers without a state, but within 5 minutes: nothing
        s.on_answer(None, &me(), at(100), &mut fw);
        s.on_answer(None, &me(), at(200), &mut fw);
        s.on_answer(None, &me(), at(300), &mut fw);
        assert!(s.in_force());
        // One with a state in between starts the count again
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(350), &mut fw);
        s.on_answer(None, &me(), at(400), &mut fw);
        s.on_answer(None, &me(), at(500), &mut fw);
        assert!(s.in_force());
        // The third, 5 minutes after the first of the row
        assert!(s.on_answer(None, &me(), at(700), &mut fw));
        assert!(!s.in_force());
        assert!(fw.rules.is_none());
        assert_eq!(s.report(at(701))["released_by"], "server_silent");
    }

    #[test]
    fn silence_without_a_state_in_force_does_nothing() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        for i in 0..10 {
            assert!(!s.on_answer(None, &me(), at(i * 120), &mut fw));
        }
        assert_eq!(s.report(at(2000))["released_by"], "");
    }

    #[test]
    fn a_server_that_doesnt_resolve_is_refused_and_nothing_is_isolated() {
        let (mut s, mut fw) = (fresh(), Fake { unresolved: true, ..Default::default() });
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        assert!(fw.rules.is_none());
        let r = s.report(at(1));
        assert_eq!(r["outcome"], "refused");
        assert_eq!(r["code"], "server_unresolved");
        assert_eq!(r["isolated"], false);
        // With a block in the same revision: the block took effect, the
        // revision is reported failed with the isolation's code
        let (mut s, mut fw) = (fresh(), Fake { unresolved: true, ..Default::default() });
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        let r = s.report(at(1));
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["code"], "server_unresolved");
        assert_eq!(r["blocked"], true);
        assert_eq!(r["isolated"], false);
    }

    #[test]
    fn a_failing_firewall_leaves_the_device_not_isolated_and_says_so() {
        let (mut s, mut fw) = (fresh(), Fake { fail_isolate: Some("failed"), ..Default::default() });
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        let r = s.report(at(1));
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["isolated"], false);
        assert_eq!(r["blocked"], true);
        assert!(fw.rules.is_none());
        let (mut s, mut fw) = (fresh(), Fake { fail_isolate: Some(code::FIREWALL_UNAVAILABLE), ..Default::default() });
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        assert_eq!(s.report(at(1))["outcome"], "refused");
    }

    #[test]
    fn a_failed_higher_revision_puts_the_isolation_in_force_back() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // Revision 3 keeps the isolation; applying it fails once, which
        // removes every rule of NeoDesk's
        fw.fail_isolate = Some("failed");
        fw.fail_once = true;
        s.on_answer(Some(&state(3, true, true, None, 'd')), &me(), at(20), &mut fw);
        let r = s.report(at(21));
        assert!(fw.rules.is_some(), "the isolation in force must be back");
        assert_eq!(r["isolated"], true);
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["allow_version"], "c".repeat(64));
    }

    #[test]
    fn a_failed_apply_of_a_change_keeps_the_isolation_and_retries() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        fw.fail_isolate = Some("failed");
        s.on_answer(Some(&state(3, true, true, None, 'd')), &me(), at(20), &mut fw);
        let r = s.report(at(21));
        assert!(fw.rules.is_none());
        assert_eq!(r["isolated"], false, "not in force while it can't be applied");
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["blocked"], true);
        assert_eq!(r["revision"], 3);
        // The change is not given up: when the firewall works again the new
        // isolation is applied
        fw.fail_isolate = None;
        assert!(s.tick(at(40), &mut fw));
        assert!(fw.rules.is_some());
        assert_eq!(s.report(at(41))["isolated"], true);
    }

    #[test]
    fn a_block_with_a_refused_isolation_is_reported_failed() {
        let (mut s, mut fw) = (fresh(), Fake { fail_isolate: Some(code::FIREWALL_UNAVAILABLE), ..Default::default() });
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        let r = s.report(at(1));
        assert_eq!(r["outcome"], "failed");
        assert_eq!(r["code"], "firewall_unavailable");
        assert_eq!(r["blocked"], true);
        assert_eq!(r["isolated"], false);
    }

    #[test]
    fn a_release_revision_removes_the_rules() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(3, false, false, None, 'c')), &me(), at(10), &mut fw);
        assert!(fw.rules.is_none());
        assert!(!s.in_force());
        let r = s.report(at(11));
        assert_eq!(r["revision"], 3);
        assert_eq!(r["released_by"], "");
    }

    #[test]
    fn a_new_allow_list_applies_in_place_and_keeps_old_addresses() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        // The server's name moves to another address and the list changes
        fw.api_addr = Some("192.0.2.99");
        s.on_answer(Some(&state(2, false, true, None, 'd')), &me(), at(20), &mut fw);
        let rules = fw.rules.clone().unwrap();
        let addrs: BTreeSet<String> = rules.targets.iter().map(|t| t.addr.to_string()).collect();
        assert!(addrs.contains("192.0.2.10") && addrs.contains("192.0.2.99"));
        assert_eq!(s.report(at(21))["allow_version"], "d".repeat(64));
        assert_eq!(s.report(at(21))["confirmed"], true);
    }

    #[test]
    fn a_null_allow_list_keeps_the_list_in_force_and_isolates_nothing_alone() {
        let null_allow = |revision| {
            let mut s = state(revision, true, true, None, 'c');
            s["isolation"]["allow"] = Value::Null;
            s
        };
        // Nothing in force: a null list isolates nothing, and says so
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&null_allow(2)), &me(), at(0), &mut fw);
        assert!(fw.rules.is_none());
        assert_eq!(s.report(at(1))["code"], "invalid_command");
        assert_eq!(s.report(at(1))["blocked"], true);
        // In force: a higher revision with a null list keeps that list
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(10), &mut fw);
        s.on_answer(Some(&null_allow(3)), &me(), at(20), &mut fw);
        assert!(fw.rules.is_some());
        let r = s.report(at(21));
        assert_eq!(r["revision"], 3);
        assert_eq!(r["outcome"], "done");
        assert_eq!(r["isolated"], true);
        assert_eq!(r["allow_version"], "c".repeat(64));
        assert_eq!(r["blocked"], true);
        // ... and at the same revision too
        s.on_answer(Some(&null_allow(3)), &me(), at(30), &mut fw);
        assert_eq!(s.report(at(31))["allow_version"], "c".repeat(64));
        assert!(fw.rules.is_some());
    }

    #[test]
    fn names_resolve_again_every_five_minutes_and_resolvers_follow_the_system() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(0), &mut fw);
        s.on_answer(Some(&state(2, false, true, None, 'c')), &me(), at(5), &mut fw);
        let resolves = fw.resolves;
        s.tick(at(60), &mut fw);
        assert_eq!(fw.resolves, resolves);
        // A new DHCP lease brings another resolver: the rule follows at once
        fw.resolvers = vec!["198.51.100.53"];
        s.tick(at(90), &mut fw);
        assert!(fw.rules.as_ref().unwrap().resolvers.contains(&"198.51.100.53".parse().unwrap()));
        s.tick(at(300), &mut fw);
        assert_eq!(fw.resolves, resolves + 1);
    }

    #[test]
    fn the_local_release_removes_everything_and_reports_local_admin() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(0), &mut fw);
        assert_eq!(s.release_local(&mut fw), Released { block: true, isolation: true });
        assert!(fw.rules.is_none());
        assert!(!s.in_force());
        let r = s.report(at(1));
        assert_eq!(r["released_by"], "local_admin");
        assert_eq!(r["revision"], 2);
        // Revision 2 isn't applied again
        s.on_answer(Some(&state(2, true, true, None, 'c')), &me(), at(30), &mut fw);
        assert!(!s.in_force());
    }

    #[test]
    fn the_state_file_round_trips() {
        let (mut s, mut fw) = (fresh(), Fake::default());
        s.on_answer(Some(&state(2, true, true, Some("2026-12-07T11:00:00.000Z"), 'c')), &me(), at(0), &mut fw);
        let text = serde_json::to_string(&s.saved).unwrap();
        let back: Saved = serde_json::from_str(&text).unwrap();
        assert_eq!(back, s.saved);
        // until survives the restart on the wall clock
        let s2 = Lasting::load(back, at(600));
        assert_eq!(
            s2.isolated_until(at(600)).map(wire::format_time).as_deref(),
            Some("2026-12-07T11:00:00.000Z")
        );
    }
}
