//! The monitor rule on Windows, run by the installed service's host
//! process in the signed-in session:
//!
//! - Screens go off through SetDisplayConfig without saving to the
//!   display database, so Windows keeps the person's own layout; NeoDesk
//!   brings them back by applying that database again.
//! - Resolutions change with ChangeDisplaySettingsEx without writing them
//!   to the registry: they last for the session.
//! - Brightness through WMI (WmiMonitorBrightness), which built-in screens
//!   offer; screens without it are reported.
//! - The power schedule sends the screens' power message after a minute
//!   without input in the session.

use std::{
    mem,
    os::windows::process::CommandExt,
    process::Command,
    ptr,
    time::{Duration, Instant},
};

use winapi::{
    shared::{
        minwindef::{DWORD, FALSE},
        ntdef::LUID,
    },
    um::{
        wingdi::{
            DEVMODEW, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DM_PELSHEIGHT,
            DM_PELSWIDTH, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES, SDC_APPLY,
            SDC_USE_DATABASE_CURRENT, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
        },
        winuser::{
            ChangeDisplaySettingsExW, EnumDisplaySettingsW, GetLastInputInfo,
            SendMessageTimeoutW, DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS, HWND_BROADCAST,
            LASTINPUTINFO, SC_MONITORPOWER, SMTO_ABORTIFHUNG, WM_SYSCOMMAND,
        },
    },
};

use super::{
    plan::{Light, Plan, Screen, Size},
    Part, Screens, State,
};

#[link(name = "user32")]
extern "system" {
    fn GetDisplayConfigBufferSizes(flags: u32, paths: *mut u32, modes: *mut u32) -> i32;
    fn QueryDisplayConfig(
        flags: u32,
        path_count: *mut u32,
        paths: *mut DISPLAYCONFIG_PATH_INFO,
        mode_count: *mut u32,
        modes: *mut DISPLAYCONFIG_MODE_INFO,
        topology: *mut u32,
    ) -> i32;
    fn SetDisplayConfig(
        path_count: u32,
        paths: *mut DISPLAYCONFIG_PATH_INFO,
        mode_count: u32,
        modes: *mut DISPLAYCONFIG_MODE_INFO,
        flags: u32,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(packet: *mut DISPLAYCONFIG_DEVICE_INFO_HEADER) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetTickCount() -> DWORD;
}

const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How long a reading of the brightness is good for: WMI goes through
/// PowerShell, which is too slow for every check
const LIGHTS_FOR: Duration = Duration::from_secs(60);

struct Config {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

fn query(flags: u32) -> Result<Config, String> {
    for _ in 0..5 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if rc != 0 {
            return Err(format!("GetDisplayConfigBufferSizes {rc}"));
        }
        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
            vec![unsafe { mem::zeroed() }; path_count as usize];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
            vec![unsafe { mem::zeroed() }; mode_count as usize];
        let rc = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        // The layout changed between the two calls
        if rc == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if rc != 0 {
            return Err(format!("QueryDisplayConfig {rc}"));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok(Config { paths, modes });
    }
    Err("QueryDisplayConfig: the screens kept changing".to_owned())
}

fn wide(text: &[u16]) -> String {
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// The monitor's device path: the same for as long as it is plugged into
/// the same port, whether on or off.
fn target_id(adapter: LUID, id: u32) -> String {
    let mut name: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { mem::zeroed() };
    name.header._type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    name.header.size = mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
    name.header.adapterId = adapter;
    name.header.id = id;
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    let path = wide(&name.monitorDevicePath);
    if rc == 0 && !path.is_empty() {
        path
    } else {
        format!("{:x}:{:x}:{id}", adapter.HighPart, adapter.LowPart)
    }
}

/// The GDI name of a source, \\.\DISPLAY1
fn source_name(adapter: LUID, id: u32) -> Option<Vec<u16>> {
    let mut name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { mem::zeroed() };
    name.header._type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
    name.header.adapterId = adapter;
    name.header.id = id;
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    let end = name
        .viewGdiDeviceName
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(name.viewGdiDeviceName.len());
    let mut out = name.viewGdiDeviceName[..end].to_vec();
    out.push(0);
    Some(out)
}

fn devmode() -> DEVMODEW {
    let mut dm: DEVMODEW = unsafe { mem::zeroed() };
    dm.dmSize = mem::size_of::<DEVMODEW>() as u16;
    dm
}

fn current_mode(gdi: &[u16]) -> Option<DEVMODEW> {
    let mut dm = devmode();
    (unsafe { EnumDisplaySettingsW(gdi.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) } != FALSE)
        .then_some(dm)
}

fn modes(gdi: &[u16]) -> Vec<Size> {
    let mut out = Vec::new();
    for index in 0.. {
        let mut dm = devmode();
        if unsafe { EnumDisplaySettingsW(gdi.as_ptr(), index, &mut dm) } == FALSE {
            break;
        }
        let size = (dm.dmPelsWidth, dm.dmPelsHeight);
        if !out.contains(&size) {
            out.push(size);
        }
    }
    out
}

fn powershell(script: &str) -> Result<String, String> {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("PowerShell: {err}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Brightness readings of `Get-CimInstance WmiMonitorBrightness`: one line
/// per screen, its instance name and percent split by a tab.
pub fn read_lights(text: &str) -> Vec<Light> {
    text.lines()
        .filter_map(|line| {
            let (id, percent) = line.trim_end().rsplit_once('\t')?;
            Some(Light {
                id: id.trim().to_owned(),
                percent: percent.trim().parse().ok().filter(|p| *p <= 100)?,
            })
        })
        .filter(|light| !light.id.is_empty())
        .collect()
}

#[derive(Default)]
pub struct Windows {
    /// GDI names of the screens that are on, by screen id
    gdi: Vec<(String, Vec<u16>)>,
    lights: Option<(Instant, Vec<Light>)>,
}

impl Windows {
    fn gdi_of(&self, id: &str) -> Option<&[u16]> {
        self.gdi
            .iter()
            .find(|(screen, _)| screen == id)
            .map(|(_, gdi)| gdi.as_slice())
    }
}

/// Seconds since the last input in this process's session.
pub fn idle_seconds() -> Result<u64, String> {
    let mut info = LASTINPUTINFO {
        cbSize: mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) } == FALSE {
        return Err(format!("GetLastInputInfo: {}", std::io::Error::last_os_error()));
    }
    let now = unsafe { GetTickCount() };
    Ok(u64::from(now.wrapping_sub(info.dwTime)) / 1000)
}

impl Screens for Windows {
    fn cannot(&mut self, _part: Part) -> Option<String> {
        None
    }

    fn screens(&mut self) -> Result<Vec<Screen>, String> {
        let active = query(QDC_ONLY_ACTIVE_PATHS)?;
        let mut out: Vec<Screen> = Vec::new();
        self.gdi.clear();
        for path in &active.paths {
            if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0 {
                continue;
            }
            let id = target_id(path.targetInfo.adapterId, path.targetInfo.id);
            if out.iter().any(|s| s.id == id) {
                continue;
            }
            let Some(gdi) = source_name(path.sourceInfo.adapterId, path.sourceInfo.id) else {
                continue;
            };
            let Some(dm) = current_mode(&gdi) else {
                continue;
            };
            let position = unsafe { dm.u1.s2().dmPosition };
            out.push(Screen {
                id: id.clone(),
                primary: position.x == 0 && position.y == 0,
                on: true,
                size: (dm.dmPelsWidth, dm.dmPelsHeight),
                sizes: modes(&gdi),
            });
            self.gdi.push((id, gdi));
        }
        // Screens that are plugged in and off
        let all = query(QDC_ALL_PATHS)?;
        for path in &all.paths {
            if path.targetInfo.targetAvailable == 0 {
                continue;
            }
            let id = target_id(path.targetInfo.adapterId, path.targetInfo.id);
            if !out.iter().any(|s| s.id == id) {
                out.push(Screen {
                    id,
                    ..Screen::default()
                });
            }
        }
        Ok(out)
    }

    fn apply(&mut self, plan: &Plan, _state: &mut State) -> Result<(), String> {
        if !plan.switch_on.is_empty() {
            // The layout Windows keeps for these screens, which NeoDesk
            // never saves its own changes to
            let rc = unsafe {
                SetDisplayConfig(
                    0,
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    SDC_APPLY | SDC_USE_DATABASE_CURRENT,
                )
            };
            if rc != 0 {
                return Err(format!("SetDisplayConfig (saved layout) {rc}"));
            }
            self.screens()?;
        }
        if !plan.switch_off.is_empty() {
            let mut config = query(QDC_ONLY_ACTIVE_PATHS)?;
            let mut off = 0;
            for path in config.paths.iter_mut() {
                let id = target_id(path.targetInfo.adapterId, path.targetInfo.id);
                if plan.switch_off.contains(&id) {
                    path.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
                    off += 1;
                }
            }
            // Never every screen
            if off > 0 && off < config.paths.len() {
                let rc = unsafe {
                    SetDisplayConfig(
                        config.paths.len() as u32,
                        config.paths.as_mut_ptr(),
                        config.modes.len() as u32,
                        config.modes.as_mut_ptr(),
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if rc != 0 {
                    return Err(format!("SetDisplayConfig {rc}"));
                }
            }
            self.screens()?;
        }
        for (id, (w, h)) in &plan.resize {
            let gdi = self
                .gdi_of(id)
                .map(<[u16]>::to_vec)
                .ok_or_else(|| format!("{id} is gone"))?;
            let mut dm = current_mode(&gdi).ok_or_else(|| format!("{id}: no current mode"))?;
            // A screen on its side takes the size on its side
            let portrait = dm.dmPelsHeight > dm.dmPelsWidth;
            let (w, h) = if portrait == (h > w) { (*w, *h) } else { (*h, *w) };
            dm.dmPelsWidth = w;
            dm.dmPelsHeight = h;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            // No CDS_UPDATEREGISTRY: for this session only
            let rc = unsafe {
                ChangeDisplaySettingsExW(gdi.as_ptr(), &mut dm, ptr::null_mut(), 0, ptr::null_mut())
            };
            if rc != DISP_CHANGE_SUCCESSFUL {
                return Err(format!("ChangeDisplaySettingsEx {w}x{h}: {rc}"));
            }
        }
        Ok(())
    }

    fn lights(&mut self) -> Result<(Vec<Light>, usize), String> {
        let lights = match &self.lights {
            Some((at, lights)) if at.elapsed() < LIGHTS_FOR => lights.clone(),
            _ => {
                // Screens without WMI brightness (most external ones, and
                // virtual machines) answer with an error: none to set
                let lights = powershell(
                    "Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightness -ErrorAction Stop | \
                     ForEach-Object { $_.InstanceName + [char]9 + $_.CurrentBrightness }",
                )
                .map(|text| read_lights(&text))
                .unwrap_or_default();
                self.lights = Some((Instant::now(), lights.clone()));
                lights
            }
        };
        let on = if self.gdi.is_empty() {
            self.screens().map(|s| s.iter().filter(|s| s.on).count()).unwrap_or(0)
        } else {
            self.gdi.len()
        };
        Ok((lights.clone(), on.saturating_sub(lights.len())))
    }

    fn set_light(&mut self, id: &str, percent: u8) -> Result<(), String> {
        let quoted = crate::fleet::quote::ps_quote(id);
        powershell(&format!(
            "$m = Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightnessMethods -ErrorAction Stop | \
             Where-Object {{ $_.InstanceName -eq {quoted} }}; \
             if (-not $m) {{ throw 'no such screen' }}; \
             Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{{Timeout=[uint32]0; Brightness=[byte]{percent}}} -ErrorAction Stop | Out-Null"
        ))?;
        if let Some((_, lights)) = self.lights.as_mut() {
            for light in lights.iter_mut().filter(|l| l.id == id) {
                light.percent = percent;
            }
        }
        Ok(())
    }

    fn idle_seconds(&mut self) -> Result<u64, String> {
        idle_seconds()
    }

    fn switch_off(&mut self) -> Result<(), String> {
        crate::platform::windows::try_change_desktop();
        let mut result = 0;
        // 2: off. Input switches them on again.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SYSCOMMAND,
                SC_MONITORPOWER,
                2,
                SMTO_ABORTIFHUNG,
                2000,
                &mut result,
            )
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wmi_readings_are_read() {
        let text = "DISPLAY\\BOE0867\\4&1a2b&0&UID8388688_0\t90\r\nbad line\nDISPLAY\\X\\1\t101\n";
        assert_eq!(
            read_lights(text),
            vec![Light {
                id: "DISPLAY\\BOE0867\\4&1a2b&0&UID8388688_0".into(),
                percent: 90
            }]
        );
    }
}
