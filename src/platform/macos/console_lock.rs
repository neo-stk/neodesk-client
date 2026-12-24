//! Whether the session at the screen is locked, from `ioreg -n Root -d1`. It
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
}
