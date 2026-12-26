//! The usage limits' **Allowed programs**. No system lets NeoDesk stop a
//! program before it starts without a kernel driver or a policy that can
//! lock people out (AppLocker, WDAC), so NeoDesk checks after the start: a
//! watcher ends a program that isn't on the list within seconds of its
//! start. It never ends the system's own programs, the desktop and its
//! shell, NeoDesk, processes of system accounts, or programs that were
//! running when the list last changed (they may hold unsaved work).
//!
//! Standard library only, so `rustc --test` runs this file on its own.

/// How often the watcher looks.
pub const INTERVAL_MS: u64 = 1500;

/// The list as the rule gives it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
    /// Program names, lower case, without `.exe` and `.app`
    names: Vec<String>,
    /// Full paths, lower case where the system ignores case
    paths: Vec<String>,
    case_insensitive: bool,
}

fn bare(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for suffix in [".exe", ".app"] {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return &name[..name.len() - suffix.len()];
        }
    }
    name
}

impl List {
    pub fn new(entries: &[String], case_insensitive: bool) -> Self {
        let mut list = Self {
            case_insensitive,
            ..Self::default()
        };
        for entry in entries {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let fold = |s: &str| {
                if case_insensitive {
                    s.to_lowercase()
                } else {
                    s.to_owned()
                }
            };
            if entry.contains('/') || entry.contains('\\') {
                list.paths.push(fold(&entry.replace(
                    '/',
                    if case_insensitive && entry.contains('\\') {
                        "\\"
                    } else {
                        "/"
                    },
                )));
            } else {
                list.names.push(fold(bare(entry)));
            }
        }
        list
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.paths.is_empty()
    }

    /// Whether a program of `path` whose names are `names` (its file, and
    /// on macOS its app) may run.
    pub fn allows(&self, path: &str, names: &[&str]) -> bool {
        let fold = |s: &str| {
            if self.case_insensitive {
                s.to_lowercase()
            } else {
                s.to_owned()
            }
        };
        let path = fold(path);
        self.paths.iter().any(|p| *p == path)
            || names
                .iter()
                .map(|name| fold(bare(name)))
                .any(|name| self.names.contains(&name))
    }
}

/// The file name of a path with either separator.
pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Windows: the processes NeoDesk never ends, by their image path. A path
/// it can't read (a protected process) counts as one.
pub fn windows_protected(path: &str, windows_dir: &str, own_dirs: &[&str]) -> bool {
    let lower = path.to_lowercase();
    let under = |dir: &str| {
        let dir = dir.trim_end_matches('\\').to_lowercase();
        !dir.is_empty() && lower.starts_with(&format!("{dir}\\"))
    };
    path.is_empty() || under(windows_dir) || own_dirs.iter().any(|dir| under(dir))
}

/// macOS: the app a process belongs to, as the outermost `.app` bundle of
/// its path, when it is no part of macOS. Helpers inside an app's bundle
/// count as the app. None for macOS's own programs and command line tools,
/// which NeoDesk leaves alone.
pub fn macos_app(path: &str) -> Option<&str> {
    for system in [
        "/System/",
        "/usr/",
        "/bin/",
        "/sbin/",
        "/Library/Apple/",
        "/private/",
    ] {
        if path.starts_with(system) {
            return None;
        }
    }
    let end = path.find(".app/")?;
    let bundle = &path[..end + ".app".len()];
    Some(file_name(bundle))
}

/// Linux: the unit a desktop started a program in, from the process's
/// line in /proc/<pid>/cgroup, when it is an app unit of the user's
/// systemd (`…/user@1000.service/app.slice/app-gnome-firefox-1234.scope`).
/// The desktop itself runs in session.slice and stays out.
pub fn linux_app_unit(cgroup: &str) -> Option<&str> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let rest = &path[path.find("/user@")?..];
    let rest = &rest[rest.find("/app.slice/")? + "/app.slice/".len()..];
    // A slice in between (app-org.gnome.Terminal.slice/…) is fine
    let unit = rest.split('/').find(|part| !part.ends_with(".slice"))?;
    (unit.starts_with("app-") && (unit.ends_with(".scope") || unit.ends_with(".service")))
        .then_some(unit)
}

/// The desktop file ID a launcher put into an app unit's name, unescaped:
/// `app-gnome-org.gnome.Calculator-1234.scope` and
/// `app-org.gnome.Calculator@ab12.service` both give
/// `org.gnome.Calculator`. Autostart entries are matched by this ID.
pub fn linux_unit_app_id(unit: &str) -> String {
    let name = unit
        .strip_suffix(".scope")
        .or_else(|| unit.strip_suffix(".service"))
        .unwrap_or(unit);
    let name = name.strip_prefix("app-").unwrap_or(name);
    let name = name.split('@').next().unwrap_or(name);
    // app-<launcher>-<id>-<random> or app-<id>-<random>
    let parts: Vec<_> = name.split('-').collect();
    let id = match parts.len() {
        0 | 1 => name.to_owned(),
        2 => parts[0].to_owned(),
        _ => parts[1..parts.len() - 1].join("-"),
    };
    unescape_unit(&id)
}

fn unescape_unit(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\\x") {
        out.push_str(&rest[..at]);
        let hex = rest.get(at + 2..at + 4).unwrap_or("");
        match u8::from_str_radix(hex, 16) {
            Ok(byte) if hex.len() == 2 => {
                out.push(byte as char);
                rest = &rest[at + 4..];
            }
            _ => {
                out.push_str("\\x");
                rest = &rest[at + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Linux: whether the watcher ends the process. `unit` is its app unit,
/// `parent_unit` its parent's: only the first process of a unit (the
/// program the desktop started) is checked, so what it starts itself is
/// left to it. Shells and autostart entries stay.
pub fn linux_ends(
    list: &List,
    exe: &str,
    unit: Option<&str>,
    parent_unit: Option<&str>,
    shells: &[String],
    autostart: &[String],
) -> bool {
    let Some(unit) = unit else {
        return false;
    };
    // The kernel's name of a program that was replaced while it runs
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    if parent_unit == Some(unit) || exe.is_empty() {
        return false;
    }
    let name = file_name(exe);
    if shells
        .iter()
        .any(|shell| shell == exe || file_name(shell) == name)
    {
        return false;
    }
    if autostart.contains(&linux_unit_app_id(unit)) {
        return false;
    }
    !list.allows(exe, &[name])
}

/// The report's reason, per system.
pub const WINDOWS_DETAIL: &str = "Checked after the start: unlisted programs are ended within seconds. Windows' own programs, NeoDesk and programs already running keep running";
pub const LINUX_DETAIL: &str = "Checked after the start: unlisted programs started from the desktop are ended within seconds. Terminal commands, the desktop, NeoDesk and programs already running keep running";
pub const MACOS_DETAIL: &str = "Checked after the start: unlisted apps are ended within seconds. macOS's own apps and tools, NeoDesk and apps already running keep running";

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str], ci: bool) -> List {
        List::new(
            &entries.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ci,
        )
    }

    #[test]
    fn programs_match_by_name_or_full_path() {
        let l = list(&["chrome.exe", "Notepad++", r"C:\Tools\run.exe", " "], true);
        assert!(l.allows(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            &["chrome.exe"]
        ));
        assert!(l.allows(r"C:\x\CHROME.EXE", &["CHROME.EXE"]));
        assert!(l.allows(r"C:\x\notepad++.exe", &["notepad++.exe"]));
        assert!(l.allows(r"c:\tools\RUN.exe", &["RUN.exe"]));
        assert!(!l.allows(r"C:\Other\run.exe", &["run.exe"]));
        assert!(!l.allows(r"C:\x\firefox.exe", &["firefox.exe"]));
        // Linux keeps case
        let l = list(&["firefox", "/opt/tool/bin/tool"], false);
        assert!(l.allows("/usr/lib/firefox/firefox", &["firefox"]));
        assert!(!l.allows("/usr/bin/Firefox", &["Firefox"]));
        assert!(l.allows("/opt/tool/bin/tool", &["tool"]));
        // macOS: the app's name
        let l = list(&["Google Chrome.app", "zoom.us"], true);
        assert!(l.allows(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            &["Google Chrome", "Google Chrome.app"]
        ));
        assert!(l.allows(
            "/Applications/zoom.us.app/Contents/MacOS/zoom.us",
            &["zoom.us", "zoom.us.app"]
        ));
        assert!(list(&[" ", ""], true).is_empty());
    }

    #[test]
    fn windows_never_ends_its_own_programs_or_neodesk() {
        let own = [r"C:\Program Files\NeoDesk Companion"];
        for (path, protected) in [
            (r"C:\Windows\explorer.exe", true),
            (r"c:\windows\System32\cmd.exe", true),
            (r"C:\Windows\SystemApps\StartMenuExperienceHost.exe", true),
            (
                r"C:\Program Files\NeoDesk Companion\NeoDesk Companion.exe",
                true,
            ),
            ("", true),
            (r"C:\Program Files\Mozilla Firefox\firefox.exe", false),
            (r"C:\WindowsApps\x.exe", false),
        ] {
            assert_eq!(
                windows_protected(path, r"C:\Windows", &own),
                protected,
                "{path}"
            );
        }
    }

    #[test]
    fn macos_checks_apps_but_not_the_systems() {
        assert_eq!(
            macos_app("/Applications/Firefox.app/Contents/MacOS/firefox"),
            Some("Firefox.app")
        );
        assert_eq!(
            macos_app("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"),
            Some("Google Chrome.app")
        );
        assert_eq!(
            macos_app("/Users/a/Applications/Tool.app/Contents/MacOS/Tool"),
            Some("Tool.app")
        );
        for path in [
            "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal",
            "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder",
            "/usr/bin/python3",
            "/opt/homebrew/bin/wget",
            "/private/var/folders/x/T/AppTranslocation/y/d/Tool.app/Contents/MacOS/Tool",
        ] {
            assert_eq!(macos_app(path), None, "{path}");
        }
    }

    #[test]
    fn linux_finds_the_apps_the_desktop_started() {
        let app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-firefox-4242.scope\n";
        assert_eq!(linux_app_unit(app), Some("app-gnome-firefox-4242.scope"));
        let nested = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.slice/vte-spawn-1.scope";
        assert_eq!(linux_app_unit(nested), None, "a shell in a terminal");
        let terminal = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.slice/gnome-terminal-server.service";
        assert_eq!(linux_app_unit(terminal), None);
        let service = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Calculator@ab12.service";
        assert_eq!(
            linux_app_unit(service),
            Some("app-org.gnome.Calculator@ab12.service")
        );
        for other in [
            "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@wayland.service",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/xdg-desktop-portal.service",
            "0::/user.slice/user-1000.slice/session-2.scope",
            "0::/system.slice/neodesk.service",
            "",
        ] {
            assert_eq!(linux_app_unit(other), None, "{other}");
        }
        assert_eq!(
            linux_unit_app_id("app-gnome-org.gnome.Calculator-1234.scope"),
            "org.gnome.Calculator"
        );
        assert_eq!(
            linux_unit_app_id("app-gnome-gnome\\x2dkeyring\\x2dpkcs11-1820.scope"),
            "gnome-keyring-pkcs11"
        );
        assert_eq!(
            linux_unit_app_id("app-org.gnome.Calculator@ab12.service"),
            "org.gnome.Calculator"
        );
        assert_eq!(linux_unit_app_id("app-firefox-77.scope"), "firefox");
    }

    #[test]
    fn linux_ends_only_the_first_unlisted_program_of_an_app_unit() {
        let l = list(&["firefox"], false);
        let shells = vec!["/bin/bash".to_owned(), "/usr/bin/zsh".to_owned()];
        let autostart = vec!["gnome-keyring-pkcs11".to_owned()];
        let unit = Some("app-gnome-gimp-1.scope");
        let ends = |exe, unit, parent| linux_ends(&l, exe, unit, parent, &shells, &autostart);
        assert!(ends("/usr/bin/gimp", unit, None));
        assert!(!ends(
            "/usr/lib/firefox/firefox",
            Some("app-gnome-firefox-2.scope"),
            None
        ));
        // Replaced by an update while it runs
        assert!(!ends(
            "/usr/lib/firefox/firefox (deleted)",
            Some("app-gnome-firefox-2.scope"),
            None
        ));
        assert!(ends("/usr/bin/gimp (deleted)", unit, None));
        // Started by the program itself: left to it
        assert!(!ends("/usr/bin/gimp-helper", unit, unit));
        assert!(!ends("/usr/bin/bash", unit, None), "a shell");
        assert!(!ends(
            "/usr/bin/gnome-keyring-daemon",
            Some("app-gnome-gnome\\x2dkeyring\\x2dpkcs11-1820.scope"),
            None
        ));
        assert!(!ends("/usr/bin/gimp", None, None), "not an app unit");
        assert!(!ends("", unit, None), "an exe that can't be read");
    }
}
