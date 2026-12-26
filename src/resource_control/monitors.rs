//! The monitor rule (neodeskapp/neodesk#707): the most screens on at once,
//! the highest resolution, the highest brightness and when the screens
//! switch off. plan.rs works out what to change; each system's part reads
//! and changes the screens of the signed-in session:
//!
//! - Windows: the display configuration of the session the installed
//!   service's host process runs in (SetDisplayConfig,
//!   ChangeDisplaySettingsEx, both for this session only), brightness
//!   through WMI on built-in screens, the screens' power message after a
//!   minute without input.
//! - Linux: xrandr and xset on the X display of the signed-in desktop,
//!   brightness through the kernel's backlights. Wayland has no common way
//!   to change screens, so there only brightness is followed.
//! - macOS: the screens' resolution for the session through CoreGraphics,
//!   switched off with pmset after a minute without input. macOS has no
//!   public way to switch a screen off or to set its brightness.
//!
//! The rule never switches off the primary screen or the last one, and
//! what NeoDesk changed goes back when the rule goes (or limits less), as
//! far as the person hasn't changed it since. NeoDesk's changes last for
//! the session only, so a restart also brings the person's own settings
//! back until the rule is applied again.

use serde_json::{json, Value};

use super::{combine, Outcome, COMPLIANT, NONCOMPLIANT, NOT_INSTALLED, UNSUPPORTED};

pub mod plan;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod xrandr;

use plan::{Light, Plan, Rule, Screen, Size};

/// The parts of the rule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Count,
    Resolution,
    Brightness,
    Power,
}

/// What a system can do with its screens.
pub trait Screens {
    /// Why this system can't hold `part` now, None when it can
    fn cannot(&mut self, part: Part) -> Option<String>;
    fn screens(&mut self) -> Result<Vec<Screen>, String>;
    /// Switches screens off and on again and gives them their sizes
    fn apply(&mut self, plan: &Plan, state: &mut State) -> Result<(), String>;
    /// The screens whose brightness NeoDesk can set, and how many screens
    /// that are on can't be set
    fn lights(&mut self) -> Result<(Vec<Light>, usize), String>;
    fn set_light(&mut self, id: &str, percent: u8) -> Result<(), String>;
    /// Minutes after midnight on this computer's clock
    fn minute_of_day(&self) -> u16 {
        use chrono::Timelike;
        let now = chrono::Local::now();
        (now.hour() * 60 + now.minute()) as u16
    }
    /// Seconds since the last input in the session
    fn idle_seconds(&mut self) -> Result<u64, String>;
    fn switch_off(&mut self) -> Result<(), String>;
    /// A system that switches its screens off by itself after a minute
    /// without input once told so: inside or outside the window now.
    /// None for systems that leave it to switch_off.
    fn power_window(&mut self, _inside: bool, _state: &mut State) -> Option<Result<(), String>> {
        None
    }
}

/// What NeoDesk changed, kept across restarts of the app so it can put it
/// back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub changed: plan::Changed,
    /// (screen, brightness before, brightness NeoDesk set)
    pub lights: Vec<(String, u8, u8)>,
    /// A system's own notes on what it changed, by name
    pub notes: Vec<(String, String)>,
    /// The idle time when NeoDesk last switched the screens off (not kept)
    pub blanked_at_idle: Option<u64>,
    /// The brightness limit the screens were last set for (not kept)
    pub capped_at: Option<u8>,
}

impl State {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.lights.is_empty() && self.notes.is_empty()
    }

    pub fn note(&self, name: &str) -> Option<&str> {
        self.notes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn set_note(&mut self, name: &str, value: Option<String>) {
        self.notes.retain(|(n, _)| n != name);
        if let Some(value) = value {
            self.notes.push((name.to_owned(), value));
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "off": self.changed.off,
            "sizes": self.changed.sizes.iter().map(|(id, (bw, bh), (sw, sh))| json!([id, bw, bh, sw, sh])).collect::<Vec<_>>(),
            "lights": self.lights.iter().map(|(id, before, set)| json!([id, before, set])).collect::<Vec<_>>(),
            "notes": self.notes.iter().map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Self {
        let list = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let n = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
        let percent = |v: &Value| v.as_u64().and_then(|n| u8::try_from(n).ok());
        Self {
            changed: plan::Changed {
                off: list("off").iter().filter_map(text).collect(),
                sizes: list("sizes")
                    .iter()
                    .filter_map(|e| {
                        Some((
                            text(e.get(0)?)?,
                            (n(e.get(1)?)?, n(e.get(2)?)?),
                            (n(e.get(3)?)?, n(e.get(4)?)?),
                        ))
                    })
                    .collect(),
            },
            lights: list("lights")
                .iter()
                .filter_map(|e| Some((text(e.get(0)?)?, percent(e.get(1)?)?, percent(e.get(2)?)?)))
                .collect(),
            notes: list("notes")
                .iter()
                .filter_map(|e| Some((text(e.get(0)?)?, text(e.get(1)?)?)))
                .collect(),
            blanked_at_idle: None,
            capped_at: None,
        }
    }
}

/// Reads the monitor rule of an answer; None for no rule, Err for one
/// that can't be read.
pub fn rule_of(rule: Option<&Value>) -> Result<Option<Rule>, String> {
    let Some(rule) = rule.filter(|rule| !rule.is_null()) else {
        return Ok(None);
    };
    if !rule.is_object() {
        return Err("not an object".to_owned());
    }
    let n = |field: &str| match rule.get(field) {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_i64()
            .ok_or_else(|| format!("{field} is not a number")),
    };
    let text = |field: &str| match rule.get(field) {
        None | Some(Value::Null) => Ok(""),
        Some(value) => value.as_str().ok_or_else(|| format!("{field} is not text")),
    };
    Rule::parse(
        n("max_count")?,
        text("resolution")?,
        n("brightness_percent")?,
        text("power_schedule")?,
    )
    .map(Some)
}

fn size_text((w, h): Size) -> String {
    format!("{w}x{h}")
}

/// Makes the screens follow `rule` (the rule that limits nothing puts
/// back what NeoDesk changed) and says per part what came of it. Parts the
/// rule doesn't limit say nothing unless putting things back failed.
pub fn enforce(rule: &Rule, sys: &mut dyn Screens, state: &mut State) -> Vec<Outcome> {
    let mut parts = Vec::new();
    let wants_layout = rule.max_count.is_some() || rule.resolution.is_some();
    let layout_part = |part: Part| match part {
        Part::Count => rule.max_count.is_some(),
        _ => rule.resolution.is_some(),
    };
    let cannot_count = rule.max_count.and_then(|_| sys.cannot(Part::Count));
    let cannot_size = rule.resolution.and_then(|_| sys.cannot(Part::Resolution));
    for (part, why) in [(Part::Count, &cannot_count), (Part::Resolution, &cannot_size)] {
        if let Some(why) = why.as_ref().filter(|_| layout_part(part)) {
            parts.push(Outcome::new(UNSUPPORTED, why.clone()));
        }
    }
    // What this system can hold of the layout; the rest of it allows all
    let held = Rule {
        max_count: rule.max_count.filter(|_| cannot_count.is_none()),
        resolution: rule.resolution.filter(|_| cannot_size.is_none()),
        ..Rule::default()
    };
    if held.limits() || !state.changed.is_empty() {
        match layout(&held, sys, state) {
            Ok(mut outcomes) => parts.append(&mut outcomes),
            Err(err) => parts.push(Outcome::new(
                NONCOMPLIANT,
                if wants_layout {
                    format!("Could not change the screens: {err}")
                } else {
                    format!("Could not put the screens back: {err}")
                },
            )),
        }
    }
    parts.append(&mut brightness(rule.brightness_percent, sys, state));
    if let Some(outcome) = power(rule, sys, state) {
        parts.push(outcome);
    }
    parts
}

fn layout(rule: &Rule, sys: &mut dyn Screens, state: &mut State) -> Result<Vec<Outcome>, String> {
    let screens = sys.screens()?;
    let plan = plan::plan(rule, &screens, &state.changed);
    if plan.changes_something() {
        let result = sys.apply(&plan, state);
        // What changed is what the screens show now: read them again
        let now = match sys.screens() {
            Ok(now) => now,
            Err(err) => {
                if result.is_ok() {
                    state.changed = plan.changed;
                }
                return Err(err);
            }
        };
        let mut changed = took(&plan.changed, &now);
        if result.is_err() {
            // What could not be put back is still NeoDesk's to put back
            let before = took(&state.changed, &now);
            for id in before.off {
                if !changed.off.contains(&id) {
                    changed.off.push(id);
                }
            }
            for size in before.sizes {
                if !changed.sizes.iter().any(|(id, _, _)| *id == size.0) {
                    changed.sizes.push(size);
                }
            }
        }
        state.changed = changed;
        result?;
        let again = plan::plan(rule, &now, &state.changed);
        return Ok(layout_outcomes(rule, &now, &again));
    }
    state.changed = plan.changed.clone();
    Ok(layout_outcomes(rule, &screens, &plan))
}

/// The part of `changed` the screens show: screens still off, sizes still
/// set.
fn took(changed: &plan::Changed, now: &[Screen]) -> plan::Changed {
    plan::Changed {
        off: changed
            .off
            .iter()
            .filter(|id| now.iter().any(|s| &s.id == *id && !s.on))
            .cloned()
            .collect(),
        sizes: changed
            .sizes
            .iter()
            .filter(|(id, _, set)| {
                now.iter()
                    .any(|s| &s.id == id && (!s.on || plan::same(s.size, *set)))
            })
            .cloned()
            .collect(),
    }
}

fn layout_outcomes(rule: &Rule, screens: &[Screen], plan: &Plan) -> Vec<Outcome> {
    let mut out = Vec::new();
    let on = screens.iter().filter(|s| s.on).count();
    if let Some(max) = rule.max_count {
        out.push(if on <= max {
            Outcome::new(COMPLIANT, format!("{on} of at most {max} screens on"))
        } else {
            Outcome::new(
                NONCOMPLIANT,
                format!("{on} screens are on, the rule allows {max}"),
            )
        });
    }
    if let Some(cap) = rule.resolution {
        let over: Vec<_> = screens
            .iter()
            .filter(|s| s.on && !plan::fits(s.size, cap))
            .collect();
        out.push(if over.is_empty() {
            Outcome::new(
                COMPLIANT,
                format!("Screens run at {} or less", size_text(cap)),
            )
        } else if !plan.no_fit.is_empty() {
            Outcome::new(
                NONCOMPLIANT,
                format!(
                    "{} offers no resolution within {}",
                    plan.no_fit.join(", "),
                    size_text(cap)
                ),
            )
        } else {
            Outcome::new(
                NONCOMPLIANT,
                format!(
                    "{} still runs above {}",
                    over.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", "),
                    size_text(cap)
                ),
            )
        });
    }
    out
}

pub const NO_BRIGHTNESS: &str = "No screen of this computer lets NeoDesk set its brightness";

fn brightness(cap: Option<u8>, sys: &mut dyn Screens, state: &mut State) -> Vec<Outcome> {
    if cap.is_none() && state.lights.is_empty() {
        return vec![];
    }
    if let Some(why) = cap.and_then(|_| sys.cannot(Part::Brightness)) {
        return vec![Outcome::new(UNSUPPORTED, why)];
    }
    let (lights, unset) = match sys.lights() {
        Ok(found) => found,
        Err(err) => {
            return vec![Outcome::new(
                NONCOMPLIANT,
                format!("Could not read the screens' brightness: {err}"),
            )]
        }
    };
    let (mut changes, record) = plan::brightness(cap, &lights, &state.lights);
    if let Some(cap) = cap.filter(|_| state.capped_at == cap) {
        // A screen on the step below the limit isn't set again each time
        changes.retain(|(id, _)| lights.iter().any(|l| &l.id == id && l.percent > cap));
    }
    let mut failed = None;
    let mut not_set = Vec::new();
    for (id, percent) in &changes {
        if let Err(err) = sys.set_light(id, *percent) {
            failed = Some(err);
            not_set.push(id);
        }
    }
    // Only a limit that took: one that failed is set again in the next run
    state.capped_at = cap.filter(|_| failed.is_none() && !lights.is_empty());
    // Read again after a change: a screen with few steps takes the nearest
    let now = if changes.is_empty() {
        Ok(lights.clone())
    } else {
        sys.lights().map(|(l, _)| l)
    };
    let shown = now.as_deref().unwrap_or_default();
    // No screen answers (a closed lid, a failed call): the record stays
    if !lights.is_empty() {
        let (mut kept, before) = (Vec::new(), std::mem::take(&mut state.lights));
        for (id, base, set) in record.into_iter().filter(|r| !not_set.contains(&&r.0)) {
            let set = shown.iter().find(|l| l.id == id).map_or(set, |l| l.percent);
            if set != base {
                kept.push((id, base, set));
            }
        }
        kept.extend(before.into_iter().filter(|r| not_set.contains(&&r.0)));
        state.lights = kept;
    }
    let Some(cap) = cap else {
        return failed
            .map(|err| {
                Outcome::new(
                    NONCOMPLIANT,
                    format!("Could not put the brightness back: {err}"),
                )
            })
            .into_iter()
            .collect();
    };
    if let Some(err) = failed {
        return vec![Outcome::new(
            NONCOMPLIANT,
            format!("Could not set the brightness: {err}"),
        )];
    }
    let lights = match now {
        Ok(lights) => lights,
        Err(err) => {
            return vec![Outcome::new(
                NONCOMPLIANT,
                format!("Could not read the screens' brightness: {err}"),
            )]
        }
    };
    if lights.is_empty() {
        return vec![Outcome::new(UNSUPPORTED, NO_BRIGHTNESS)];
    }
    let over = lights.iter().filter(|l| l.percent > cap).count();
    if over > 0 {
        return vec![Outcome::new(
            NONCOMPLIANT,
            format!("{over} screens stay above {cap} percent brightness"),
        )];
    }
    let mut out = vec![Outcome::new(
        COMPLIANT,
        format!("Brightness at {cap} percent or less"),
    )];
    if unset > 0 {
        // A part of its own, so the report says partly followed
        out.push(Outcome::new(
            UNSUPPORTED,
            format!("{unset} screens don't let NeoDesk set their brightness"),
        ));
    }
    out
}

const POWER_NOTE: &str = "power-window";

fn power(rule: &Rule, sys: &mut dyn Screens, state: &mut State) -> Option<Outcome> {
    let window = rule.screens_off;
    let was_inside = state.note(POWER_NOTE).is_some();
    if window.is_none() && !was_inside {
        state.blanked_at_idle = None;
        return None;
    }
    if let Some(why) = window.and_then(|_| sys.cannot(Part::Power)) {
        return Some(Outcome::new(UNSUPPORTED, why));
    }
    let minute = sys.minute_of_day();
    let inside = window.map_or(false, |w| w.contains(minute));
    let result = match sys.power_window(inside, state) {
        Some(result) => result,
        None => {
            state.set_note(POWER_NOTE, None);
            if !inside {
                state.blanked_at_idle = None;
                Ok(())
            } else {
                sys.idle_seconds().and_then(|idle| {
                    if plan::switch_off_now(window, minute, idle, state.blanked_at_idle) {
                        state.blanked_at_idle = Some(idle);
                        sys.switch_off()
                    } else {
                        if state.blanked_at_idle.map_or(false, |at| idle < at) {
                            state.blanked_at_idle = None;
                        }
                        Ok(())
                    }
                })
            }
        }
    };
    let window = window?;
    Some(match result {
        Ok(()) => Outcome::new(
            COMPLIANT,
            format!(
                "Screens switch off after a minute without use from {}",
                window.text()
            ),
        ),
        Err(err) => Outcome::new(
            NONCOMPLIANT,
            format!("Could not switch the screens off: {err}"),
        ),
    })
}

/// The report on the monitor rule. `rule` is the policy's rule of this
/// kind (None when it has none: NeoDesk then only puts back what it
/// changed); without full rights nothing changes. None when there is
/// nothing to report.
pub fn outcome(
    rule: Option<&Value>,
    elevated: bool,
    sys: &mut dyn Screens,
    state: &mut State,
) -> Option<Outcome> {
    let given = rule.map_or(false, |rule| !rule.is_null());
    let rule = match rule_of(rule) {
        Ok(rule) => rule,
        Err(_) => {
            return Some(Outcome::new(NONCOMPLIANT, "The rule could not be read"));
        }
    };
    let rule = rule.unwrap_or_default();
    if !elevated {
        return given.then(|| super::nothing_to_do_or(rule.limits(), NOT_INSTALLED));
    }
    let parts = enforce(&rule, sys, state);
    if !given {
        // No rule: only a failure to put things back is worth a report
        let failed: Vec<_> = parts
            .into_iter()
            .filter(|part| part.state == NONCOMPLIANT)
            .collect();
        return (!failed.is_empty()).then(|| combine(failed));
    }
    Some(combine(parts))
}

/// This computer's screens, the monitor rule NeoDesk follows now and
/// what it changed, between the policy reads (`run`) and the checks in
/// between them (`hold`).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod host {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    use hbb_common::log;
    use serde_json::Value;

    use super::{Outcome, Screens, State};

    /// How often the screens are checked between policy reads: a screen
    /// plugged in or a resolution the person changed back follows the
    /// rule again within this time
    const HOLD_EVERY: Duration = Duration::from_secs(10);

    struct Host {
        state: State,
        /// The rule of the last policy read; None when it had none
        rule: Option<Value>,
        held_at: Option<Instant>,
    }

    static HOST: Mutex<Option<Host>> = Mutex::new(None);

    fn system() -> Box<dyn Screens> {
        #[cfg(windows)]
        return Box::new(super::windows::Windows::default());
        #[cfg(target_os = "linux")]
        return Box::new(super::linux::Linux::new(super::linux::Session::active()));
        #[cfg(target_os = "macos")]
        return Box::new(super::macos::Mac);
    }

    #[cfg(windows)]
    fn load() -> Result<State, String> {
        use winreg::{enums::*, RegKey};
        let key = format!(r"SOFTWARE\{}\ResourceControl", crate::get_app_name());
        match RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(&key, KEY_READ | KEY_WOW64_64KEY)
            .and_then(|key| key.get_value::<String, _>("Monitors"))
        {
            Ok(text) => serde_json::from_str(&text)
                .map(|value| State::from_json(&value))
                .map_err(|err| err.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(err) => Err(err.to_string()),
        }
    }

    #[cfg(windows)]
    fn save(state: &State) -> Result<(), String> {
        use winreg::{enums::*, RegKey};
        let key = format!(r"SOFTWARE\{}\ResourceControl", crate::get_app_name());
        let root = RegKey::predef(HKEY_LOCAL_MACHINE);
        if state.is_empty() {
            return match root
                .open_subkey_with_flags(&key, KEY_SET_VALUE | KEY_WOW64_64KEY)
                .and_then(|key| key.delete_value("Monitors"))
            {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
                _ => Ok(()),
            };
        }
        root.create_subkey_with_flags(&key, KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY)
            .and_then(|(key, _)| key.set_value("Monitors", &state.to_json().to_string()))
            .map_err(|err| err.to_string())
    }

    #[cfg(not(windows))]
    fn path() -> std::path::PathBuf {
        hbb_common::config::Config::file().with_file_name("resource-monitors.json")
    }

    #[cfg(not(windows))]
    fn load() -> Result<State, String> {
        match std::fs::read(path()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(|value| State::from_json(&value))
                .map_err(|err| err.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(err) => Err(err.to_string()),
        }
    }

    #[cfg(not(windows))]
    fn save(state: &State) -> Result<(), String> {
        let path = path();
        if state.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
                _ => Ok(()),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, state.to_json().to_string())
            .and_then(|_| std::fs::rename(&temp, &path))
            .map_err(|err| err.to_string())
    }

    fn with_host<T>(f: impl FnOnce(&mut Host) -> T) -> Result<T, String> {
        let mut host = HOST.lock().unwrap_or_else(|err| err.into_inner());
        if host.is_none() {
            *host = Some(Host {
                state: load()?,
                rule: None,
                held_at: None,
            });
        }
        let host = host.as_mut().expect("set above");
        let before = host.state.clone();
        let out = f(host);
        if host.state.changed != before.changed
            || host.state.lights != before.lights
            || host.state.notes != before.notes
        {
            if let Err(err) = save(&host.state) {
                log::warn!("resource control: the monitor changes could not be recorded: {err}");
            }
        }
        Ok(out)
    }

    /// The report on the policy's monitor rule after applying it. Runs
    /// under resource_control's lock.
    pub fn run(rule: Option<&Value>, elevated: bool) -> Option<Outcome> {
        if !elevated {
            return super::outcome(rule, false, &mut super::NoScreens, &mut State::default());
        }
        let result = with_host(|host| {
            host.rule = rule.cloned().filter(|rule| !rule.is_null());
            host.held_at = Some(Instant::now());
            let mut sys = system();
            super::outcome(host.rule.as_ref(), true, sys.as_mut(), &mut host.state)
        });
        match result {
            Ok(outcome) => outcome,
            Err(err) => {
                log::warn!("resource control: the monitor changes could not be read: {err}");
                Some(Outcome::new(
                    super::NONCOMPLIANT,
                    "Could not read the earlier monitor changes",
                ))
            }
        }
    }

    /// Between policy reads: makes the screens follow the last rule again
    /// (a screen plugged in, a resolution changed back, the time of the
    /// power schedule). Only in a process that applies rules.
    pub fn hold() {
        let Ok(_one) = super::super::APPLYING.try_lock() else {
            return;
        };
        let _ = with_host(|host| {
            let due = host.held_at.map_or(false, |at| at.elapsed() >= HOLD_EVERY);
            if !due || (host.rule.is_none() && host.state.is_empty()) {
                return;
            }
            host.held_at = Some(Instant::now());
            let mut sys = system();
            let outcome = super::outcome(host.rule.as_ref(), true, sys.as_mut(), &mut host.state);
            if let Some(outcome) = outcome.filter(|o| o.state != super::COMPLIANT) {
                log::debug!("resource control: monitors {}: {}", outcome.state, outcome.detail);
            }
        });
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use host::{hold, run};

/// A process that may not change the screens.
pub struct NoScreens;

impl Screens for NoScreens {
    fn cannot(&mut self, _part: Part) -> Option<String> {
        Some(NOT_INSTALLED.to_owned())
    }
    fn screens(&mut self) -> Result<Vec<Screen>, String> {
        Ok(vec![])
    }
    fn apply(&mut self, _plan: &Plan, _state: &mut State) -> Result<(), String> {
        Err(NOT_INSTALLED.to_owned())
    }
    fn lights(&mut self) -> Result<(Vec<Light>, usize), String> {
        Ok((vec![], 0))
    }
    fn set_light(&mut self, _id: &str, _percent: u8) -> Result<(), String> {
        Err(NOT_INSTALLED.to_owned())
    }
    fn idle_seconds(&mut self) -> Result<u64, String> {
        Err(NOT_INSTALLED.to_owned())
    }
    fn switch_off(&mut self) -> Result<(), String> {
        Err(NOT_INSTALLED.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource_control::{PARTIAL, UNSUPPORTED};

    /// Screens in memory, as a system would show them.
    #[derive(Default)]
    struct Fake {
        screens: Vec<Screen>,
        lights: Vec<Light>,
        unset: usize,
        cannot: Vec<(Part, &'static str)>,
        idle: u64,
        minute: u16,
        calls: Vec<String>,
        /// apply and set_light fail with this
        fail: Option<&'static str>,
        /// So many brightness readings work before one fails
        reads: Option<usize>,
        /// The brightness steps of the panels, in percent
        steps: Vec<u8>,
    }

    impl Screens for Fake {
        fn cannot(&mut self, part: Part) -> Option<String> {
            self.cannot
                .iter()
                .find(|(p, _)| *p == part)
                .map(|(_, why)| why.to_string())
        }
        fn screens(&mut self) -> Result<Vec<Screen>, String> {
            Ok(self.screens.clone())
        }
        fn apply(&mut self, plan: &Plan, _: &mut State) -> Result<(), String> {
            self.calls.push(format!(
                "apply on {:?} off {:?} resize {:?}",
                plan.switch_on, plan.switch_off, plan.resize
            ));
            if let Some(err) = self.fail {
                return Err(err.to_owned());
            }
            for screen in &mut self.screens {
                if plan.switch_off.contains(&screen.id) {
                    screen.on = false;
                    screen.size = (0, 0);
                }
                if plan.switch_on.contains(&screen.id) {
                    screen.on = true;
                    screen.size = screen.sizes[0];
                }
                if let Some((_, size)) = plan.resize.iter().find(|(id, _)| id == &screen.id) {
                    screen.size = *size;
                }
            }
            Ok(())
        }
        fn lights(&mut self) -> Result<(Vec<Light>, usize), String> {
            match self.reads.as_mut() {
                Some(0) => {
                    self.reads = None;
                    return Err("busy".to_owned());
                }
                Some(left) => *left -= 1,
                None => {}
            }
            Ok((self.lights.clone(), self.unset))
        }
        fn set_light(&mut self, id: &str, percent: u8) -> Result<(), String> {
            self.calls.push(format!("light {id} {percent}"));
            if let Some(err) = self.fail {
                return Err(err.to_owned());
            }
            let below = |step: &&u8| **step <= percent;
            let percent = self.steps.iter().rfind(below).copied().unwrap_or(percent);
            for light in &mut self.lights {
                if light.id == id {
                    light.percent = percent;
                }
            }
            Ok(())
        }
        fn minute_of_day(&self) -> u16 {
            self.minute
        }
        fn idle_seconds(&mut self) -> Result<u64, String> {
            Ok(self.idle)
        }
        fn switch_off(&mut self) -> Result<(), String> {
            self.calls.push("off".to_owned());
            Ok(())
        }
    }

    fn screen(id: &str, primary: bool, size: Size) -> Screen {
        Screen {
            id: id.to_owned(),
            primary,
            on: true,
            size,
            sizes: vec![(3840, 2160), (2560, 1440), (1920, 1080)],
        }
    }

    fn two_screens() -> Fake {
        Fake {
            screens: vec![
                screen("A", true, (3840, 2160)),
                screen("B", false, (1920, 1080)),
            ],
            ..Fake::default()
        }
    }

    fn report(rule: Value, fake: &mut Fake, state: &mut State) -> Outcome {
        outcome(Some(&rule), true, fake, state).expect("a report")
    }

    #[test]
    fn the_rule_is_held_and_lifting_it_puts_the_screens_back() {
        let mut fake = two_screens();
        let mut state = State::default();
        let out = report(
            json!({"max_count": 1, "resolution": "1920x1080", "brightness_percent": 100, "power_schedule": ""}),
            &mut fake,
            &mut state,
        );
        assert_eq!(out.state, COMPLIANT, "{out:?}");
        assert_eq!(
            out.detail,
            "1 of at most 1 screens on. Screens run at 1920x1080 or less"
        );
        assert!(!fake.screens[1].on);
        assert_eq!(fake.screens[0].size, (1920, 1080));
        assert_eq!(state.changed.off, vec!["B"]);
        // The state survives a restart of the app
        let mut state = State::from_json(&state.to_json());
        // The server sends no rule any more
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        assert!(fake.screens[1].on);
        assert_eq!(fake.screens[0].size, (3840, 2160));
        assert!(state.is_empty(), "{state:?}");
        // And a rule that allows everything does the same, and says so
        let mut fake = two_screens();
        let mut state = State::default();
        report(json!({"max_count": 1}), &mut fake, &mut state);
        let out = report(json!({"max_count": 0, "resolution": "any"}), &mut fake, &mut state);
        assert_eq!((out.state, out.detail.as_str()), (COMPLIANT, ""));
        assert!(fake.screens[1].on);
    }

    #[test]
    fn a_rule_the_screens_already_follow_changes_nothing() {
        let mut fake = two_screens();
        let mut state = State::default();
        let out = report(json!({"max_count": 2}), &mut fake, &mut state);
        assert_eq!(out.state, COMPLIANT);
        assert!(fake.calls.is_empty(), "{:?}", fake.calls);
        assert!(state.is_empty());
    }

    #[test]
    fn parts_a_system_cannot_hold_are_unsupported_and_the_rest_is_held() {
        let mut fake = two_screens();
        fake.cannot = vec![(Part::Count, "no way to switch screens off")];
        let mut state = State::default();
        let out = report(
            json!({"max_count": 1, "resolution": "1920x1080"}),
            &mut fake,
            &mut state,
        );
        assert_eq!(out.state, PARTIAL, "{out:?}");
        assert_eq!(
            out.detail,
            "no way to switch screens off. Screens run at 1920x1080 or less"
        );
        assert!(fake.screens[1].on, "B stays on");
        // Nothing of it: unsupported, and the screens are left alone
        let mut fake = two_screens();
        fake.cannot = vec![(Part::Count, "no"), (Part::Resolution, "no")];
        let out = report(
            json!({"max_count": 1, "resolution": "1920x1080"}),
            &mut fake,
            &mut state,
        );
        assert_eq!(out.state, UNSUPPORTED);
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn a_failed_change_is_not_followed() {
        let mut fake = two_screens();
        fake.fail = Some("SetDisplayConfig 87");
        let mut state = State::default();
        let out = report(json!({"max_count": 1}), &mut fake, &mut state);
        assert_eq!(out.state, NONCOMPLIANT);
        assert!(out.detail.ends_with("SetDisplayConfig 87"), "{out:?}");
        // Nothing changed, so nothing is remembered as changed
        assert!(state.is_empty());
    }

    #[test]
    fn screens_that_could_not_be_put_back_are_tried_again() {
        let mut fake = two_screens();
        let mut state = State::default();
        let rule = json!({"max_count": 1, "resolution": "1920x1080"});
        report(rule, &mut fake, &mut state);
        fake.fail = Some("SetDisplayConfig 87");
        let out = outcome(None, true, &mut fake, &mut state).expect("a report");
        assert!(out.detail.ends_with("SetDisplayConfig 87"), "{out:?}");
        fake.fail = None;
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        assert!(fake.screens[1].on);
        assert_eq!(fake.screens[0].size, (3840, 2160));
        assert!(state.is_empty(), "{state:?}");
    }

    #[test]
    fn the_old_brightness_outlives_a_failed_call() {
        let panel = |percent| Light {
            id: "panel".into(),
            percent,
        };
        let mut fake = two_screens();
        fake.lights = vec![panel(90)];
        let mut state = State::default();
        // The reading right after the change fails
        fake.reads = Some(1);
        let out = report(json!({"brightness_percent": 50}), &mut fake, &mut state);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (NONCOMPLIANT, "Could not read the screens' brightness: busy")
        );
        // Putting it back fails
        fake.fail = Some("no");
        assert!(outcome(None, true, &mut fake, &mut state).is_some());
        fake.fail = None;
        // No screen answers
        let lights = std::mem::take(&mut fake.lights);
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        fake.lights = lights;
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        assert_eq!(fake.lights, [panel(90)]);
        assert!(state.is_empty(), "{state:?}");
    }

    #[test]
    fn a_panel_with_few_steps_gets_its_old_brightness_back() {
        let mut fake = two_screens();
        fake.steps = vec![14, 29, 43, 57, 71, 86, 100];
        fake.lights = vec![Light {
            id: "panel".into(),
            percent: 100,
        }];
        let mut state = State::default();
        for _ in 0..2 {
            let out = report(json!({"brightness_percent": 50}), &mut fake, &mut state);
            assert_eq!(out.state, COMPLIANT, "{out:?}");
            assert_eq!(fake.lights[0].percent, 43);
        }
        assert_eq!(fake.calls, ["light panel 50"], "set once");
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        assert_eq!(fake.lights[0].percent, 100);
    }

    #[test]
    fn a_raised_brightness_limit_is_tried_again_after_a_failed_call() {
        let mut fake = two_screens();
        let panel = Light {
            id: "panel".into(),
            percent: 90,
        };
        fake.lights = vec![panel];
        let mut state = State::default();
        report(json!({"brightness_percent": 50}), &mut fake, &mut state);
        fake.fail = Some("no");
        report(json!({"brightness_percent": 80}), &mut fake, &mut state);
        fake.fail = None;
        report(json!({"brightness_percent": 80}), &mut fake, &mut state);
        assert_eq!(fake.lights[0].percent, 80);
        // The same when no screen answers
        let lights = std::mem::take(&mut fake.lights);
        report(json!({"brightness_percent": 85}), &mut fake, &mut state);
        fake.lights = lights;
        report(json!({"brightness_percent": 85}), &mut fake, &mut state);
        assert_eq!(fake.lights[0].percent, 85);
    }

    #[test]
    fn brightness_is_capped_where_screens_allow_it_and_given_back() {
        let mut fake = two_screens();
        fake.lights = vec![Light {
            id: "panel".into(),
            percent: 90,
        }];
        let mut state = State::default();
        let out = report(json!({"brightness_percent": 50}), &mut fake, &mut state);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (COMPLIANT, "Brightness at 50 percent or less")
        );
        assert_eq!(fake.lights[0].percent, 50);
        // An external screen without control besides it: partly
        fake.unset = 1;
        let out = report(json!({"brightness_percent": 50}), &mut fake, &mut state);
        assert_eq!(out.state, PARTIAL, "{out:?}");
        // Lifted: back to 90
        assert_eq!(outcome(None, true, &mut fake, &mut state), None);
        assert_eq!(fake.lights[0].percent, 90);
        // No screen with control at all
        let mut fake = two_screens();
        let out = report(json!({"brightness_percent": 50}), &mut fake, &mut state);
        assert_eq!((out.state, out.detail.as_str()), (UNSUPPORTED, NO_BRIGHTNESS));
    }

    #[test]
    fn screens_switch_off_inside_the_window_once_nobody_uses_the_computer() {
        let mut fake = two_screens();
        let mut state = State::default();
        let rule = json!({"power_schedule": "off:22:00-06:00"});
        fake.minute = 23 * 60;
        fake.idle = 10;
        let out = report(rule.clone(), &mut fake, &mut state);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (
                COMPLIANT,
                "Screens switch off after a minute without use from 22:00 to 06:00"
            )
        );
        assert!(fake.calls.is_empty());
        fake.idle = 61;
        report(rule.clone(), &mut fake, &mut state);
        fake.idle = 120;
        report(rule.clone(), &mut fake, &mut state);
        assert_eq!(fake.calls, vec!["off"], "once per idle spell");
        fake.minute = 12 * 60;
        fake.idle = 600;
        report(rule, &mut fake, &mut state);
        assert_eq!(fake.calls, vec!["off"], "not outside the window");
    }

    #[test]
    fn without_full_rights_nothing_changes() {
        let mut fake = two_screens();
        let mut state = State::default();
        let out = outcome(Some(&json!({"max_count": 1})), false, &mut fake, &mut state).unwrap();
        assert_eq!((out.state, out.detail.as_str()), (UNSUPPORTED, NOT_INSTALLED));
        assert!(fake.calls.is_empty());
        assert_eq!(
            outcome(Some(&json!({"max_count": 0})), false, &mut fake, &mut state)
                .unwrap()
                .state,
            COMPLIANT
        );
    }

    #[test]
    fn a_rule_that_cannot_be_read_is_not_followed() {
        let mut fake = two_screens();
        let mut state = State::default();
        for rule in [
            json!({"max_count": "two"}),
            json!({"resolution": "huge"}),
            json!([1]),
        ] {
            let out = outcome(Some(&rule), true, &mut fake, &mut state).unwrap();
            assert_eq!(out.state, NONCOMPLIANT, "{rule}");
        }
        assert!(fake.calls.is_empty());
    }
}
