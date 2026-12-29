//! The monitor rule on macOS. The root service has no connection to the
//! window server, so the screens are read and changed by this app started
//! in the signed-in person's session (`launchctl asuser`, as
//! `--resource-screens`), with CoreGraphics changes for the session only.
//! The power schedule needs no session: pmset puts the screens to sleep
//! and IOKit says how long nobody used the computer.
//!
//! macOS has no public way to switch a screen off or to set a screen's
//! brightness, so those parts are unsupported.

use std::process::Command;

use serde_json::{json, Value};

use super::{
    plan::{Light, Plan, Screen, Size},
    Part, Screens, State,
};

pub const NO_COUNT: &str = "macOS has no public way for NeoDesk to switch a screen off";
pub const NO_BRIGHTNESS: &str =
    "macOS has no public way for NeoDesk to set a screen's brightness";
pub const NOBODY: &str = "Nobody is signed in, so NeoDesk can't reach the screens";
pub const ARG: &str = "--resource-screens";

#[derive(Default)]
pub struct Mac;

/// The signed-in person's user id, None at the login window.
fn console_uid() -> Option<String> {
    let uid = crate::platform::macos::get_active_userid();
    (!uid.is_empty() && uid != "0").then_some(uid)
}

fn in_session(args: &[&str]) -> Result<String, String> {
    let uid = console_uid().ok_or_else(|| NOBODY.to_owned())?;
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    // In the person's session and as the person: started as root there,
    // the app ends before it gets to the screens (neodeskapp/neodesk#837)
    let out = Command::new("/bin/launchctl")
        .arg("asuser")
        .arg(&uid)
        .args(["/usr/bin/sudo", "-n", "-u"])
        .arg(format!("#{uid}"))
        .arg("--")
        .arg(exe)
        .arg(ARG)
        .args(args)
        .output()
        .map_err(|err| format!("launchctl: {err}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{} {}", text.trim(), err.trim()).trim().to_owned());
    }
    Ok(text)
}

/// The screens as the helper lists them.
pub fn read_screens(text: &str) -> Result<Vec<Screen>, String> {
    let list: Value = serde_json::from_str(text.trim()).map_err(|err| format!("{err}: {text}"))?;
    let size = |v: &Value| -> Option<Size> {
        Some((v.get(0)?.as_u64()? as u32, v.get(1)?.as_u64()? as u32))
    };
    Ok(list
        .as_array()
        .ok_or_else(|| format!("not a list: {text}"))?
        .iter()
        .filter_map(|s| {
            Some(Screen {
                id: s.get("id")?.as_str()?.to_owned(),
                primary: s.get("primary")?.as_bool()?,
                on: true,
                size: size(s.get("size")?)?,
                sizes: s
                    .get("sizes")?
                    .as_array()?
                    .iter()
                    .filter_map(size)
                    .collect(),
            })
        })
        .collect())
}

/// HIDIdleTime of `ioreg -c IOHIDSystem -d 4`, in nanoseconds, as seconds.
pub fn idle_of(ioreg: &str) -> Option<u64> {
    ioreg.lines().find_map(|line| {
        let (_, value) = line.split_once("\"HIDIdleTime\" = ")?;
        Some(value.trim().parse::<u64>().ok()? / 1_000_000_000)
    })
}

/// Seconds since the last input on this computer.
pub fn idle_seconds() -> Result<u64, String> {
    let out = Command::new("/usr/sbin/ioreg")
        .args(["-c", "IOHIDSystem", "-d", "4"])
        .output()
        .map_err(|err| format!("ioreg: {err}"))?;
    idle_of(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| "ioreg shows no HIDIdleTime".to_owned())
}

impl Screens for Mac {
    fn cannot(&mut self, part: Part) -> Option<String> {
        match part {
            Part::Count => Some(NO_COUNT.to_owned()),
            Part::Brightness => Some(NO_BRIGHTNESS.to_owned()),
            Part::Resolution => console_uid().is_none().then(|| NOBODY.to_owned()),
            Part::Power => None,
        }
    }

    fn screens(&mut self) -> Result<Vec<Screen>, String> {
        read_screens(&in_session(&["list"])?)
    }

    fn apply(&mut self, plan: &Plan, _state: &mut State) -> Result<(), String> {
        for (id, (w, h)) in &plan.resize {
            in_session(&["set", id, &w.to_string(), &h.to_string()])?;
        }
        Ok(())
    }

    fn lights(&mut self) -> Result<(Vec<Light>, usize), String> {
        Ok((vec![], 0))
    }

    fn set_light(&mut self, _id: &str, _percent: u8) -> Result<(), String> {
        Err(NO_BRIGHTNESS.to_owned())
    }

    fn idle_seconds(&mut self) -> Result<u64, String> {
        idle_seconds()
    }

    fn switch_off(&mut self) -> Result<(), String> {
        let out = Command::new("/usr/bin/pmset")
            .arg("displaysleepnow")
            .output()
            .map_err(|err| format!("pmset: {err}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "pmset displaysleepnow: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// `--resource-screens list` and `--resource-screens set ID W H`, run in
/// the signed-in session: prints the screens as JSON, or changes one
/// screen's resolution for this session. The exit code says whether it
/// worked.
pub fn helper(args: &[String]) -> i32 {
    use core_graphics::display::{CGConfigureOption, CGDisplay, CGDisplayMode};
    // core-graphics' all_display_modes takes the modes from the array without
    // retaining them, so each was released twice and the helper crashed
    // (neodeskapp/neodesk#837): each mode is retained here
    let modes = |id: u32| -> Vec<CGDisplayMode> {
        use core_foundation::{
            array::CFArray,
            base::{CFRetain, TCFType},
        };
        use foreign_types::ForeignType;
        unsafe {
            let array = core_graphics::display::CGDisplayCopyAllDisplayModes(id, std::ptr::null());
            if array.is_null() {
                return vec![];
            }
            let array: CFArray = CFArray::wrap_under_create_rule(array);
            array
                .iter()
                .map(|item| {
                    let mode = *item as *mut core_graphics::sys::CGDisplayMode;
                    CFRetain(mode as *const _);
                    CGDisplayMode::from_ptr(mode)
                })
                .collect()
        }
    };
    let pixels = |mode: &CGDisplayMode| (mode.pixel_width() as u32, mode.pixel_height() as u32);
    match args.first().map(String::as_str) {
        Some("list") => {
            let main = CGDisplay::main().id;
            let ids = match CGDisplay::active_displays() {
                Ok(ids) => ids,
                Err(err) => {
                    eprintln!("CGGetActiveDisplayList {err}");
                    return 1;
                }
            };
            let list: Vec<Value> = ids
                .into_iter()
                .filter_map(|id| {
                    let display = CGDisplay::new(id);
                    // Right after a change of mode a screen can have none to
                    // read for a while: its size in pixels then
                    let current = match display.display_mode() {
                        Some(mode) => pixels(&mode),
                        None => (display.pixels_wide() as u32, display.pixels_high() as u32),
                    };
                    if current.0 == 0 || current.1 == 0 {
                        return None;
                    }
                    let mut sizes: Vec<Size> = Vec::new();
                    for mode in modes(id) {
                        let size = pixels(&mode);
                        if !sizes.contains(&size) {
                            sizes.push(size);
                        }
                    }
                    Some(json!({
                        "id": id.to_string(),
                        "primary": id == main,
                        "size": [current.0, current.1],
                        "sizes": sizes.iter().map(|(w, h)| json!([w, h])).collect::<Vec<_>>(),
                    }))
                })
                .collect();
            println!("{}", Value::Array(list));
            0
        }
        Some("set") => {
            let parse = |i: usize| args.get(i).and_then(|v| v.parse::<u32>().ok());
            let (Some(id), Some(w), Some(h)) = (parse(1), parse(2), parse(3)) else {
                eprintln!("set ID WIDTH HEIGHT");
                return 2;
            };
            let display = CGDisplay::new(id);
            let rate = display.display_mode().map(|m| m.refresh_rate()).unwrap_or(0.0);
            let candidates: Vec<CGDisplayMode> =
                modes(id).into_iter().filter(|m| pixels(m) == (w, h)).collect();
            // The same refresh rate where there is one, else the first
            let Some(mode) = candidates
                .iter()
                .find(|m| (m.refresh_rate() - rate).abs() < 0.5)
                .or_else(|| candidates.first())
            else {
                eprintln!("display {id} has no mode {w}x{h}");
                return 1;
            };
            let result = display.begin_configuration().and_then(|config| {
                display
                    .configure_display_with_display_mode(&config, mode)
                    .and_then(|_| {
                        display.complete_configuration(&config, CGConfigureOption::ConfigureForSession)
                    })
            });
            match result {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("CGCompleteDisplayConfiguration {err}");
                    1
                }
            }
        }
        _ => {
            eprintln!("{ARG} list | set ID WIDTH HEIGHT");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helpers_list_and_the_idle_time_are_read() {
        let screens = read_screens(
            "[{\"id\":\"1\",\"primary\":true,\"size\":[2880,1800],\"sizes\":[[2880,1800],[1920,1200]]}]\n",
        )
        .unwrap();
        assert_eq!(screens.len(), 1);
        assert_eq!(screens[0].size, (2880, 1800));
        assert_eq!(screens[0].sizes, vec![(2880, 1800), (1920, 1200)]);
        assert!(read_screens("CGGetActiveDisplayList 1001").is_err());
        let ioreg = "    | |   \"HIDIdleTime\" = 75123456789\n";
        assert_eq!(idle_of(ioreg), Some(75));
        assert_eq!(idle_of("nothing"), None);
    }
}
