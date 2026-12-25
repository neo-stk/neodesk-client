//! Whether the session at the screen is locked, and whether anybody has one at
//! all, from `ioreg -n Root -d1`. It
//! lists every session of the Mac, also those somebody switched away from, which
//! are locked too.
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

/// Whether an account besides the login window has a session. The login window
/// has an entry too: nobody finished signing in there, and it names no account
/// of a person.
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
        let of_the_system = name.is_empty() || name.starts_with('_') || matches!(name, "loginwindow" | "root");
        done || !of_the_system
    })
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
