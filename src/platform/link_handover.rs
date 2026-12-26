//! NeoDesk Desktop and the NeoDesk Companion on one computer
//! (neodeskapp/neodesk#812, the owner's call of 4 Dec 2026): Desktop opens
//! neodesk:// links and hands the Companion's on to it, starting only the
//! installed Companion with that one link. Which links are the
//! Companion's, which ones may go on, and on a Mac which bundles are the
//! installed apps. Windows reads the registry for it (windows/app_links.rs),
//! macOS the apps' launchd plists (macos.rs `hand_link_on`).
//!
//! Both Mac apps carry the bundle ID sk.neode.neodesk, so macOS can't be
//! told to open the links with Desktop: with both installed it picked the
//! Companion on the test runners. So on a Mac each app hands the other's
//! links on, and a link ends up in the app it is for whichever one macOS
//! started.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/link_handover.rs`.

/// The longest link Desktop hands to the Companion.
pub const HANDOVER_MAX: usize = 2048;

/// Whether `link` is one of the Companion's neodesk:// links: a support
/// invite (`support/<host>/<code>`), a join (`join/<host>/<code>`), or a
/// page of its window (`help`, `tickets/<id>`). Desktop's own links
/// (connections, settings, chat) and anything else are not.
pub fn companion_link(link: &str) -> bool {
    const SCHEME: &str = "neodesk://";
    // A cut inside a character is None, not a panic
    if !link.get(..SCHEME.len()).map_or(false, |start| start.eq_ignore_ascii_case(SCHEME)) {
        return false;
    }
    let rest = &link[SCHEME.len()..];
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(authority.as_str(), "support" | "join" | "help" | "tickets")
}

/// Whether Desktop may start the Companion with `link` as its one
/// argument: one of the Companion's links, short, and with nothing a
/// command line could read as more than that one argument (no quotes, no
/// control characters, no spaces).
pub fn may_hand_over(link: &str) -> bool {
    companion_link(link)
        && link.len() <= HANDOVER_MAX
        && !link
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"' || c == '\\')
}

/// Whether the program at `own` starts the Companion at `companion` with
/// `link` (Windows): only a link that may go on ([`may_hand_over`]), never to
/// itself, and never when the link was handed to this process already
/// (`handed`). So a link goes from one app to the other once at most.
#[cfg(any(windows, test))]
pub fn hands_to_companion(link: &str, handed: bool, own: Option<&str>, companion: &str) -> bool {
    let plain = |exe: &str| {
        let exe = exe.trim().replace('/', "\\").to_lowercase();
        exe.strip_prefix(r"\\?\").map(str::to_owned).unwrap_or(exe)
    };
    !handed
        && may_hand_over(link)
        && own.map_or(false, |own| plain(own) != plain(companion))
}

/// Whether the Companion may start Desktop with `link` as its one
/// argument: a neodesk:// link that isn't the Companion's (connections,
/// settings, chat), with the same limits as [`may_hand_over`].
pub fn may_hand_to_desktop(link: &str) -> bool {
    const SCHEME: &str = "neodesk://";
    link.len() > SCHEME.len()
        && link.get(..SCHEME.len()).map_or(false, |start| start.eq_ignore_ascii_case(SCHEME))
        && !companion_link(link)
        && link.len() <= HANDOVER_MAX
        && !link
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"' || c == '\\')
}

/// The Mac's installed Desktop, given the bundle Desktop's launchd daemon
/// plist starts (`daemon`, None without one) and `generic`, Desktop's
/// bundle when it is in /Applications. The Companion's own bundle
/// `companion` is never it: before neodesk#812 the Companion's jobs had
/// Desktop's names.
pub fn mac_desktop_bundle<'a>(
    daemon: Option<&'a str>,
    generic: Option<&'a str>,
    companion: &str,
) -> Option<&'a str> {
    [daemon, generic]
        .into_iter()
        .flatten()
        .find(|bundle| mac_bundle_ok(bundle) && *bundle != companion)
}

/// The Mac's installed Companion, given the bundles its launchd daemon
/// plists start: `own` from its own daemon plist, `shared` from the plist
/// it shared with Desktop before (neodesk#812), and `generic`, the generic
/// Companion's bundle when it is in /Applications. Desktop's own bundle
/// `desktop` is never it. Only a bundle right below /Applications counts:
/// only administrators install there, and the plists are root's.
pub fn mac_companion_bundle<'a>(
    own: Option<&'a str>,
    shared: Option<&'a str>,
    generic: Option<&'a str>,
    desktop: &str,
) -> Option<&'a str> {
    [own, shared, generic]
        .into_iter()
        .flatten()
        .find(|bundle| mac_bundle_ok(bundle) && *bundle != desktop)
}

/// `/Applications/<name>.app`, nothing deeper and no tricks in the name.
pub fn mac_bundle_ok(bundle: &str) -> bool {
    let Some(name) = bundle.strip_prefix("/Applications/") else {
        return false;
    };
    name.len() > ".app".len()
        && name.ends_with(".app")
        && !name.contains('/')
        && !name.starts_with('.')
        && !name.chars().any(char::is_control)
}

/// The program of a Mac bundle as the Companion's build names it: the
/// bundle's name, in Contents/MacOS.
pub fn mac_bundle_program(bundle: &str) -> Option<String> {
    let name = bundle.rsplit('/').next()?.strip_suffix(".app")?;
    Some(format!("{bundle}/Contents/MacOS/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn support_invites_joins_and_the_companions_pages_are_the_companions() {
        for link in [
            "neodesk://support/desk.example.com/ABCDEF23",
            "NEODESK://Support/desk.example.com:8443/ABCDEF23?http=1",
            "neodesk://join/desk.example.com/ABCDEF23",
            "neodesk://join/[fd00::5]:8443/ABCDEF23/",
            "neodesk://help",
            "neodesk://tickets/24",
        ] {
            assert!(companion_link(link), "{link}");
            assert!(may_hand_over(link), "{link}");
        }
        for link in [
            "neodesk://connect/123456789",
            "neodesk://connection/new/123456789",
            "neodesk://settings",
            "neodesk://settings/about",
            "neodesk://chat",
            "neodesk://",
            "neodesk:support/x/y",
            "rustdesk://support/desk.example.com/ABCDEF23",
            "https://desk.example.com/s/ABCDEF23",
            "neodesk://supporter/x",
            "123456789é",
            "",
        ] {
            assert!(!companion_link(link), "{link}");
            assert!(!may_hand_over(link), "{link}");
        }
    }

    /// A link must not make Desktop start the Companion with more than that
    /// one argument.
    /// On a Mac the Companion hands Desktop's links on: everything of
    /// neodesk:// that isn't its own, never its own and never anything else
    #[test]
    fn the_companion_hands_desktops_links_to_desktop() {
        for link in [
            "neodesk://connect/123456789",
            "neodesk://connection/new/123456789",
            "neodesk://settings",
            "NEODESK://chat",
        ] {
            assert!(may_hand_to_desktop(link), "{link}");
        }
        for link in [
            "neodesk://support/desk.example.com/ABCDEF23",
            "neodesk://join/desk.example.com/ABCDEF23",
            "neodesk://help",
            "neodesk://tickets/24",
            "neodesk://",
            "rustdesk://connect/123456789",
            "https://desk.example.com",
            "neodesk://settings --uninstall",
            "neodesk://settings\"",
            "",
        ] {
            assert!(!may_hand_to_desktop(link), "{link:?}");
        }
        assert!(!may_hand_to_desktop(&format!("neodesk://connect/{}", "1".repeat(HANDOVER_MAX))));
    }

    #[test]
    fn a_link_that_could_carry_more_arguments_is_not_handed_over() {
        for link in [
            "neodesk://support/x/ABCDEF23\" --uninstall",
            "neodesk://support/x/ABCDEF23 --uninstall",
            "neodesk://support/x/ABCDEF23\t--uninstall",
            "neodesk://support/x/ABCDEF23\n",
            "neodesk://support/x/ABCDEF23\\\"",
        ] {
            assert!(companion_link(link));
            assert!(!may_hand_over(link), "{link:?}");
        }
        let long = format!("neodesk://support/{}/ABCDEF23", "a".repeat(HANDOVER_MAX));
        assert!(!may_hand_over(&long));
    }

    #[test]
    fn a_link_goes_to_the_companion_once_and_never_to_itself() {
        let desktop = r"C:\Program Files\NeoDesk Desktop\neodesk.exe";
        let companion = r"C:\Program Files\NeoDesk Companion\neodesk.exe";
        let link = "neodesk://support/desk.example.com/ABCDEF23";
        assert!(hands_to_companion(link, false, Some(desktop), companion));
        // The Companion itself, as Windows may spell its path
        for own in [
            companion,
            r"c:\program files\neodesk companion\NEODESK.EXE",
            r"\\?\C:\Program Files\NeoDesk Companion\neodesk.exe",
            "C:/Program Files/NeoDesk Companion/neodesk.exe",
        ] {
            assert!(!hands_to_companion(link, false, Some(own), companion), "{own}");
        }
        // Handed on already, or this program's path isn't known
        assert!(!hands_to_companion(link, true, Some(desktop), companion));
        assert!(!hands_to_companion(link, false, None, companion));
        // Desktop's own link
        assert!(!hands_to_companion("neodesk://settings", false, Some(desktop), companion));
    }

    /// On a Mac the Companion is the bundle its own daemon plist starts,
    /// else the one the shared plist starts, else the generic one; never
    /// Desktop's own bundle and never one outside /Applications.
    #[test]
    fn the_macs_companion_is_the_bundle_its_daemon_starts() {
        const DESKTOP: &str = "/Applications/NeoDesk Desktop.app";
        const GENERIC: &str = "/Applications/NeoDesk Companion.app";
        let branded = "/Applications/Fernhill Support.app";
        assert_eq!(mac_companion_bundle(Some(branded), None, Some(GENERIC), DESKTOP), Some(branded));
        assert_eq!(mac_companion_bundle(None, Some(branded), Some(GENERIC), DESKTOP), Some(branded));
        // The shared plist starts Desktop: Desktop isn't the Companion
        assert_eq!(mac_companion_bundle(None, Some(DESKTOP), Some(GENERIC), DESKTOP), Some(GENERIC));
        assert_eq!(mac_companion_bundle(None, Some(DESKTOP), None, DESKTOP), None);
        for bad in [
            "/Users/ann/Applications/NeoDesk Companion.app",
            "/Applications/Tools/NeoDesk Companion.app",
            "/Applications/../tmp/x.app",
            "/Applications/.app",
            "/Applications/.hidden.app",
            "/Applications/NeoDesk Companion",
            "/tmp/NeoDesk Companion.app",
        ] {
            assert!(!mac_bundle_ok(bad), "{bad}");
            assert_eq!(mac_companion_bundle(Some(bad), None, None, DESKTOP), None, "{bad}");
        }
        // Desktop: the bundle its daemon starts unless that's the Companion
        const COMPANION: &str = "/Applications/NeoDesk Companion.app";
        assert_eq!(mac_desktop_bundle(Some(DESKTOP), Some(DESKTOP), COMPANION), Some(DESKTOP));
        assert_eq!(mac_desktop_bundle(Some(COMPANION), Some(DESKTOP), COMPANION), Some(DESKTOP));
        assert_eq!(mac_desktop_bundle(Some(COMPANION), None, COMPANION), None);
        assert_eq!(mac_desktop_bundle(Some("/tmp/NeoDesk Desktop.app"), None, COMPANION), None);
        assert_eq!(
            mac_bundle_program(branded).as_deref(),
            Some("/Applications/Fernhill Support.app/Contents/MacOS/Fernhill Support")
        );
    }
}
