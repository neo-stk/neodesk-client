//! The monitor rule on Linux: xrandr and xset on the X display of the
//! signed-in desktop, which the root service reaches with the session's
//! DISPLAY and XAUTHORITY, and brightness through the kernel's backlights
//! (/sys/class/backlight), which works on X11 and Wayland alike.
//!
//! Wayland has no common way to change screens from outside the
//! compositor, so there the screen count, the resolution and the power
//! schedule are unsupported.

use std::{path::Path, process::Command};

use super::{
    plan::{Light, Plan, Screen},
    xrandr, Part, Screens, State,
};

const BACKLIGHTS: &str = "/sys/class/backlight";
const XRANDR: &str = "xrandr";
const XSET: &str = "xset";
/// Outputs of built-in panels, the ones a backlight belongs to
const BUILT_IN: [&str; 3] = ["eDP", "LVDS", "DSI"];

pub const WAYLAND: &str =
    "The desktop runs on Wayland, which gives NeoDesk no common way to change the screens";
pub const NOBODY: &str = "Nobody is signed in to a desktop, so NeoDesk can't reach the screens";
pub const NO_DPMS: &str = "The X server of this desktop can't switch the screens off (no DPMS)";

fn missing(tool: &str) -> String {
    format!("{tool} is not installed (package x11-xserver-utils), so NeoDesk can't change the screens")
}

/// The X display of the signed-in desktop.
#[derive(Clone, Debug, Default)]
pub struct Session {
    pub display: String,
    pub xauth: String,
    pub wayland: bool,
}

impl Session {
    /// The active desktop on seat0, as the service sees it.
    pub fn active() -> Self {
        let mut desktop = crate::platform::linux::Desktop::default();
        desktop.refresh(&crate::server::uinput::session::FallbackSeat::detached());
        Self {
            display: desktop.display.clone(),
            xauth: desktop.xauth.clone(),
            // Xwayland's display can't change the compositor's screens
            wayland: desktop.is_wayland(),
        }
    }
}

pub struct Linux {
    pub session: Session,
    /// Root of /sys, for tests
    pub sys: std::path::PathBuf,
    outputs: Option<Vec<xrandr::Output>>,
}

impl Linux {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            sys: Path::new("/").to_path_buf(),
            outputs: None,
        }
    }

    fn x(&self, tool: &str, args: &[String]) -> Result<String, String> {
        let out = Command::new(tool)
            .args(args)
            .env("DISPLAY", &self.session.display)
            .env("XAUTHORITY", &self.session.xauth)
            .output()
            .map_err(|err| format!("{tool}: {err}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{tool} {}: {}", args.join(" "), err.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn has(tool: &str) -> bool {
        Command::new(tool)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    fn query(&mut self) -> Result<Vec<xrandr::Output>, String> {
        let outputs = xrandr::outputs(&self.x(XRANDR, &["--query".to_owned()])?);
        self.outputs = Some(outputs.clone());
        Ok(outputs)
    }

    fn backlights(&self) -> Result<Vec<(String, u64, u64)>, String> {
        let dir = self.sys.join(BACKLIGHTS.trim_start_matches('/'));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(err) => return Err(format!("{}: {err}", dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let read = |name: &str| -> Result<u64, String> {
                let path = entry.path().join(name);
                std::fs::read_to_string(&path)
                    .map_err(|err| err.to_string())
                    .and_then(|text| text.trim().parse().map_err(|_| "no number".to_owned()))
                    .map_err(|err| format!("{}: {err}", path.display()))
            };
            let (now, max) = (read("brightness")?, read("max_brightness")?);
            if max > 0 {
                out.push((entry.file_name().to_string_lossy().into_owned(), now, max));
            }
        }
        out.sort();
        Ok(out)
    }
}

/// A backlight's value in percent, and the value for a percent.
pub fn percent_of(now: u64, max: u64) -> u8 {
    ((now * 100 + max / 2) / max).min(100) as u8
}

pub fn value_of(percent: u8, max: u64) -> u64 {
    // The nearest step, or the one below when that is more than asked for
    let nearest = (u64::from(percent) * max + 50) / 100;
    let above = percent_of(nearest, max) > percent;
    // Never 0: some panels go dark at 0
    nearest.saturating_sub(above.into()).max(1)
}

impl Screens for Linux {
    fn cannot(&mut self, part: Part) -> Option<String> {
        if part == Part::Brightness {
            return None;
        }
        if self.session.wayland {
            return Some(WAYLAND.to_owned());
        }
        if self.session.display.is_empty() {
            return Some(NOBODY.to_owned());
        }
        let tool = if part == Part::Power { XSET } else { XRANDR };
        if !Self::has(tool) {
            return Some(missing(tool));
        }
        if part == Part::Power {
            match self.x(XSET, &["q".to_owned()]) {
                Ok(q) if xrandr::dpms(&q).is_none() => return Some(NO_DPMS.to_owned()),
                Err(err) => return Some(err),
                Ok(_) => {}
            }
        }
        None
    }

    fn screens(&mut self) -> Result<Vec<Screen>, String> {
        Ok(self.query()?.into_iter().map(|o| o.screen).collect())
    }

    fn apply(&mut self, plan: &Plan, state: &mut State) -> Result<(), String> {
        let outputs = match self.outputs.clone() {
            Some(outputs) => outputs,
            None => self.query()?,
        };
        let note = |id: &str| format!("xrandr {id}");
        for id in &plan.switch_on {
            self.x(XRANDR, &xrandr::on_args(id, state.note(&note(id))))?;
            state.set_note(&note(id), None);
        }
        for id in &plan.switch_off {
            // How it was, to put it back
            if let Some(output) = outputs.iter().find(|o| &o.screen.id == id) {
                state.set_note(&note(id), Some(output.layout.join(" ")));
            }
            if let Err(err) = self.x(XRANDR, &xrandr::off_args(id)) {
                state.set_note(&note(id), None);
                return Err(err);
            }
        }
        for (id, size) in &plan.resize {
            self.x(XRANDR, &xrandr::mode_args(id, *size))?;
        }
        // Notes of screens no longer switched off by NeoDesk
        let off = plan.changed.off.clone();
        state
            .notes
            .retain(|(name, _)| !name.starts_with("xrandr ") || off.iter().any(|id| *name == note(id)));
        self.outputs = None;
        Ok(())
    }

    fn lights(&mut self) -> Result<(Vec<Light>, usize), String> {
        let lights: Vec<Light> = self
            .backlights()?
            .into_iter()
            .map(|(id, now, max)| Light {
                id,
                percent: percent_of(now, max),
            })
            .collect();
        // External screens on X11 have no backlight NeoDesk can set
        let external = if self.session.wayland || self.session.display.is_empty() {
            0
        } else {
            self.query()
                .map(|outputs| {
                    outputs
                        .iter()
                        .filter(|o| {
                            o.screen.on && !BUILT_IN.iter().any(|p| o.screen.id.starts_with(p))
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        Ok((lights, external))
    }

    fn set_light(&mut self, id: &str, percent: u8) -> Result<(), String> {
        if id.contains('/') || id.starts_with('.') {
            return Err(format!("{id} is no backlight"));
        }
        let dir = self.sys.join(BACKLIGHTS.trim_start_matches('/')).join(id);
        let max: u64 = std::fs::read_to_string(dir.join("max_brightness"))
            .map_err(|err| format!("{id}: {err}"))?
            .trim()
            .parse()
            .map_err(|_| format!("{id}: max_brightness is no number"))?;
        std::fs::write(dir.join("brightness"), value_of(percent, max).to_string())
            .map_err(|err| format!("{id}: {err}"))
    }

    fn idle_seconds(&mut self) -> Result<u64, String> {
        Err("not used on Linux".to_owned())
    }

    fn switch_off(&mut self) -> Result<(), String> {
        self.x(XSET, &["dpms".into(), "force".into(), "off".into()])
            .map(|_| ())
    }

    /// Inside the window the X server switches the screens off after a
    /// minute without input (DPMS); outside it gets its own timeouts back.
    fn power_window(&mut self, inside: bool, state: &mut State) -> Option<Result<(), String>> {
        const NOTE: &str = "power-window";
        let saved = state.note(NOTE).map(str::to_owned);
        if !inside && saved.is_none() {
            return Some(Ok(()));
        }
        if self.session.display.is_empty() || self.session.wayland {
            // The session is gone; its X server and settings with it
            if !inside {
                state.set_note(NOTE, None);
                return Some(Ok(()));
            }
            return Some(Err(NOBODY.to_owned()));
        }
        let result = (|| {
            let q = self.x(XSET, &["q".to_owned()])?;
            let (enabled, timeouts) = xrandr::dpms(&q).ok_or_else(|| NO_DPMS.to_owned())?;
            let idle = super::plan::IDLE_SECONDS as u32;
            if inside {
                if saved.is_none() {
                    state.set_note(
                        NOTE,
                        Some(format!(
                            "{} {} {} {}",
                            if enabled { "on" } else { "off" },
                            timeouts[0],
                            timeouts[1],
                            timeouts[2]
                        )),
                    );
                }
                if !(enabled && timeouts == [idle; 3]) {
                    let t = idle.to_string();
                    self.x(XSET, &["dpms".into(), t.clone(), t.clone(), t])?;
                    self.x(XSET, &["+dpms".into()])?;
                }
                return Ok(());
            }
            let saved = saved.unwrap_or_default();
            let words: Vec<&str> = saved.split_whitespace().collect();
            if let [was, s, u, o] = words.as_slice() {
                // Only while the X server still has NeoDesk's values
                if enabled && timeouts == [idle; 3] {
                    self.x(XSET, &["dpms".into(), (*s).into(), (*u).into(), (*o).into()])?;
                    if *was == "off" {
                        self.x(XSET, &["-dpms".into()])?;
                    }
                }
            }
            state.set_note(NOTE, None);
            Ok(())
        })();
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlight_values_go_both_ways() {
        assert_eq!(percent_of(937, 937), 100);
        assert_eq!(percent_of(468, 937), 50);
        assert_eq!(value_of(50, 937), 469);
        assert_eq!(value_of(1, 10), 1);
        assert_eq!(value_of(0, 937), 1, "never dark");
        for percent in [1u8, 25, 50, 70, 99] {
            assert_eq!(percent_of(value_of(percent, 937), 937), percent);
        }
        // Few steps: never more than asked for, and each step comes back
        assert_eq!(value_of(50, 7), 3);
        for step in 1..=7 {
            assert_eq!(value_of(percent_of(step, 7), 7), step);
        }
    }

    #[test]
    fn the_kernel_backlight_is_read_and_set() {
        let root = std::env::temp_dir().join(format!("nd-backlight-{}", std::process::id()));
        let panel = root.join("sys/class/backlight/intel_backlight");
        std::fs::create_dir_all(&panel).unwrap();
        std::fs::write(panel.join("brightness"), "900\n").unwrap();
        std::fs::write(panel.join("max_brightness"), "1000\n").unwrap();
        let mut linux = Linux::new(Session {
            wayland: true,
            ..Session::default()
        });
        linux.sys = root.clone();
        let (lights, external) = linux.lights().unwrap();
        assert_eq!(
            lights,
            vec![Light {
                id: "intel_backlight".into(),
                percent: 90
            }]
        );
        assert_eq!(external, 0);
        linux.set_light("intel_backlight", 60).unwrap();
        assert_eq!(
            std::fs::read_to_string(panel.join("brightness")).unwrap(),
            "600"
        );
        assert!(linux.set_light("../x", 60).is_err());
        // Wayland: only brightness
        assert_eq!(linux.cannot(Part::Brightness), None);
        assert_eq!(linux.cannot(Part::Count).as_deref(), Some(WAYLAND));
        std::fs::remove_dir_all(root).ok();
    }
}
