//! Whether the session at the screen is locked, whether anybody has one at all,
//! and which ones there are, from `ioreg -n Root -d1`. It lists every session of
//! the Mac, also those somebody switched away from, which are locked too.
//!
//! Std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/console_lock.rs`.

pub fn is_locked(ioreg: &str) -> bool {
    let yes = |text: &str, key: &str| ["Yes", "true"].iter().any(|value| text.contains(&format!("\"{key}\"={value}")));
    let on_console: Vec<&str> =
        ioreg.split('{').filter(|session| yes(session, "kCGSSessionOnConsoleKey")).collect();
    match on_console.as_slice() {
        // A macOS that doesn't say which one is at the screen
        [] => yes(ioreg, "CGSSessionScreenIsLocked"),
        sessions => sessions.iter().any(|session| yes(session, "CGSSessionScreenIsLocked")),
    }
}

/// The user ID of the login window's entry while nobody is signed in: the
/// window server's own account.
pub const WINDOW_SERVER: u32 = 88;

/// Whether an account besides the login window has a session. The login window
/// has an entry too: nobody finished signing in there, and it names no account
/// of a person. macOS 15 calls it "unknown", which a person's account could be
/// called as well, so there the user ID decides.
pub fn names_an_account(ioreg: &str) -> bool {
    let Some((_, users)) = ioreg.split_once("\"IOConsoleUsers\"") else { return false };
    let users = users.lines().next().unwrap_or(users);
    users.split('{').skip(1).any(|session| {
        let value = |key: &str| {
            let (_, rest) = session.split_once(&format!("\"{key}\"="))?;
            Some(rest.split([',', '}']).next().unwrap_or("").trim_matches('"'))
        };
        let done = matches!(value("kCGSessionLoginDoneKey"), Some("Yes" | "true"));
        let name = value("kCGSSessionUserNameKey").unwrap_or("");
        let of_the_system = name.is_empty()
            || name.starts_with('_')
            || matches!(name, "loginwindow" | "root")
            || value("kCGSSessionUserIDKey").and_then(|id| id.parse().ok()) == Some(WINDOW_SERVER);
        done || !of_the_system
    })
}

/// The audit session and the user ID of every session in the list, the login
/// window's too. None when there is no list, or an entry doesn't say.
pub fn audit_sessions(ioreg: &str) -> Option<Vec<(i32, u32)>> {
    let (_, users) = ioreg.split_once("\"IOConsoleUsers\"")?;
    let users = users.lines().next().unwrap_or(users);
    let number = |session: &str, key: &str| {
        let (_, rest) = session.split_once(&format!("\"{key}\"="))?;
        rest.split([',', '}']).next()?.trim().parse::<i64>().ok()
    };
    users
        .split('{')
        .skip(1)
        .map(|session| {
            let audit = number(session, "kCGSSessionAuditIDKey")?.try_into().ok()?;
            Some((audit, number(session, "kCGSSessionUserIDKey")?.try_into().ok()?))
        })
        .collect()
}

/// Whether launchctl's answer about an account's session at the screen says
/// that there is none. It has no such domain for an account that runs nothing.
/// For one that is there over SSH alone it "does not support" the question,
/// which counts only when `ioreg` has its list and names nobody in it.
pub fn says_no_session(launchctl: &str, ioreg: &str) -> bool {
    launchctl.contains("Could not find domain")
        || launchctl.contains("Domain does not support specified action")
            && ioreg.contains("\"IOConsoleUsers\"")
            && !names_an_account(ioreg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_session_at_the_screen_counts() {
        let session = |name: &str, console: &str, locked: &str| {
            format!("{{\"kCGSSessionUserNameKey\"=\"{name}\",\"kCGSSessionOnConsoleKey\"={console}{locked},\"kCGSSessionIDKey\"=257}}")
        };
        let list = |sessions: &[String]| format!("+-o Root\n    {{\n      \"IOConsoleUsers\" = ({})\n    }}\n", sessions.join(","));
        let locked = ",\"CGSSessionScreenIsLocked\"=Yes";
        assert!(is_locked(&list(&[session("ana", "Yes", locked)])));
        assert!(!is_locked(&list(&[session("ana", "Yes", "")])));
        // Ben switched to Ana, whose session is open
        assert!(!is_locked(&list(&[session("ben", "No", locked), session("ana", "Yes", "")])));
        assert!(is_locked(&list(&[session("ben", "No", ""), session("ana", "Yes", locked)])));
        assert!(is_locked("\"CGSSessionScreenIsLocked\"=true"));
        assert!(!is_locked(""));
    }

    /// As macOS 15.8 prints them.
    #[test]
    fn sessions_and_answers_as_a_mac_prints_them() {
        let ioreg = "+-o Root  <class IORegistryEntry, id 0x100000100, retain 8>\n    {\n      \"IOConsoleLocked\" = No\n      \"IOConsoleUsers\" = ({\"kCGSSessionOnConsoleKey\"=Yes,\"kSCSecuritySessionID\"=100002,\"kCGSSessionSystemSafeBoot\"=No,\"kCGSessionLoginDoneKey\"=Yes,\"kCGSSessionIDKey\"=257,\"kCGSSessionUserNameKey\"=\"ana\",\"kCGSSessionGroupIDKey\"=20,\"kCGSessionLongUserNameKey\"=\"Ana\",\"kCGSSessionAuditIDKey\"=100002,\"kCGSSessionLoginwindowSafeLogin\"=No,\"kCGSSessionUserIDKey\"=501})\n    }\n";
        assert_eq!(audit_sessions(ioreg), Some(vec![(100_002, 501)]));
        assert_eq!(audit_sessions("\"IOConsoleUsers\" = ()\n"), Some(vec![]));
        assert_eq!(audit_sessions("\"IOConsoleUsers\" = ({\"kCGSSessionUserIDKey\"=501})\n"), None);
        assert_eq!(audit_sessions("+-o Root\n"), None);

        let nobody = "\"IOConsoleUsers\" = ()\n";
        let over_ssh = "Could not print domain: 125: Domain does not support specified action";
        assert!(says_no_session("Bad request.\nCould not find domain for user gui: 502", nobody));
        assert!(says_no_session(over_ssh, nobody));
        assert!(!says_no_session(over_ssh, ioreg) && !says_no_session(over_ssh, "+-o Root\n"));
        assert!(!says_no_session("", nobody) && !says_no_session("Operation not permitted", nobody));

        // At the login window, with nobody signed in
        let window = "      \"IOConsoleLocked\" = Yes\n      \"IOConsoleUsers\" = ({\"kCGSSessionOnConsoleKey\"=Yes,\"CGSSessionUniqueSessionUUID\"=\"152742F2-AF3D-4C38-8705-5A440542E444\",\"kSCSecuritySessionID\"=100080,\"kCGSessionLongUserNameKey\"=\"Unknown User\",\"kCGSSessionSecureInputPID\"=10018,\"kCGSessionLoginDoneKey\"=No,\"kCGSSessionUserIDKey\"=88,\"kCGSSessionAuditIDKey\"=100080,\"kCGSSessionIDKey\"=257,\"kCGSSessionGroupIDKey\"=88,\"kCGSSessionUserNameKey\"=\"unknown\"})\n";
        assert!(!names_an_account(window) && says_no_session(over_ssh, window));
        assert_eq!(audit_sessions(window), Some(vec![(100_080, 88)]));
        // A person whose account has that name, and one who signs in just now
        assert!(names_an_account(&window.replace("UserIDKey\"=88", "UserIDKey\"=501")));
        assert!(names_an_account(&window.replace("LoginDoneKey\"=No", "LoginDoneKey\"=Yes")));
        // Somebody in the background, behind the login window
        let behind = "{\"kCGSSessionUserNameKey\"=\"ana\",\"kCGSSessionOnConsoleKey\"=No,\"kCGSessionLoginDoneKey\"=Yes,\"kCGSSessionUserIDKey\"=501}";
        assert!(names_an_account(&window.replace("= ({", &format!("= ({behind},{{"))));
    }

    #[test]
    fn a_session_anywhere_names_its_account() {
        let list = |users: &str| format!("+-o Root\n    {{\n      \"IOConsoleUsers\" = ({users})\n      \"Other\" = {{\"kCGSSessionUserNameKey\"=\"no\"}}\n    }}\n");
        let login = "{\"kCGSSessionUserNameKey\"=\"loginwindow\",\"kCGSSessionOnConsoleKey\"=Yes,\"kCGSessionLoginDoneKey\"=No}";
        let behind = "{\"kCGSSessionUserNameKey\"=\"ana\",\"kCGSSessionOnConsoleKey\"=No,\"kCGSessionLoginDoneKey\"=Yes}";
        let starting = "{\"kCGSSessionUserNameKey\"=\"ana\",\"kCGSessionLoginDoneKey\"=No}";
        let nameless = "{\"kCGSSessionUserIDKey\"=501,\"kCGSessionLoginDoneKey\"=Yes}";
        assert!(!names_an_account(&list("")) && !names_an_account(&list(login)));
        assert!(!names_an_account("+-o Root\n"));
        for users in [behind, starting, nameless] {
            assert!(names_an_account(&list(users)), "{users}");
            assert!(names_an_account(&list(&format!("{login},{users}"))), "{users}");
        }
    }
}
