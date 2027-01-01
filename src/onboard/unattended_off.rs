//! NeoDesk Desktop's permanent password under the server's decision about
//! unattended access (neodeskapp/neodesk#1017).
//!
//! The NeoDesk server says in the sealed answer to the device's heartbeat
//! whether anyone may get in without the person at the computer:
//! `unattended_access` is "on", "off" or "none" (neodesk-server
//! policy/unattended DeviceAccess: the organization's connection mode
//! first, "ask always" is off, then the device's access rule). When it is
//! off, NeoDesk Desktop takes no permanent password on any path: a direct
//! or relayed login, the logon screen fallback, a preset password, a
//! password set from the command line, and a login whose second factor was
//! still pending when the decision arrived. The one-time password and the
//! person's Allow keep working, and where the approve mode offered only a
//! password, the person's Allow takes the permanent password's place.
//!
//! - Source: only a sealed answer whose envelope opened and verified; an
//!   unsealed answer and a stock RustDesk server never change it.
//! - Kept: in the service's option [`OPTION`], which the window and other
//!   processes can't change (onboard keep_service_options), so the
//!   decision holds across restarts and while the device can't reach its
//!   server. Someone who cuts the device off keeps the password closed.
//! - A sealed answer without the field (a server from before it) keeps
//!   what the device had; a device that never had a decision behaves as
//!   before.
//! - A field or stored value that doesn't read counts as off.
//! - The config sync of a user's session can't write it (ipc.rs
//!   keep_service_owned); an administrator of the device clears it with
//!   `--clear-unattended-access`, for a device that left NeoDesk.
//! - When it is off, what a caller typed is checked against the one-time
//!   password only: the permanent password is never compared, so no answer
//!   tells a right one from a wrong one.
//! - NeoDesk Headless takes no decision ([`permanent_refused_for`]).
//! - A sealed answer that leaves the decision off ends the sessions that
//!   are open by the permanent password ([`sessions_to_end`], #1040): the
//!   caller hears [`ENDED_TEXT`], the device audit file says a rule ended
//!   them. Sessions let in by the one-time password or by the person's
//!   Allow stay.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/unattended_off.rs`.

/// The service option that keeps the last sealed decision: "off", "on" or
/// "" (none).
pub const OPTION: &str = "nd-unattended-access";

/// What `--password` adds when the server's decision refuses the
/// permanent password.
pub const CLI_NOTE: &str = "Note: the IT of this computer switched unattended access off in NeoDesk, so the permanent password lets nobody in until it is switched on again. On a computer that no longer uses a NeoDesk server, an administrator clears that with --clear-unattended-access.";

/// What the caller of a session the permanent password let in hears when
/// the server's decision ends it (a language key, readable as it is for a
/// caller whose app doesn't know it).
pub const ENDED_TEXT: &str = "Session ended: unattended access to this computer is not allowed any more.";

/// The reason such a session closes with, in the log and for the device
/// audit file's end reason.
pub const CLOSE_REASON: &str = "unattended access off";

/// The field of the sealed heartbeat answer.
pub const FIELD: &str = "unattended_access";

/// The field as the sealed answer had it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field<'a> {
    /// The answer has no such field (a server from before it).
    Missing,
    /// A text.
    Text(&'a str),
    /// Anything else (a number, a list, null).
    Other,
}

/// The option value to keep after a sealed answer with `field`, or None to
/// keep what the device has.
pub fn stored_after(field: Field) -> Option<&'static str> {
    match field {
        Field::Missing => None,
        Field::Text(text) => Some(match text.trim() {
            "on" => "on",
            "none" => "",
            _ => "off",
        }),
        Field::Other => Some("off"),
    }
}

/// Whether the kept decision refuses the permanent password: anything but
/// "on" and none.
pub fn permanent_refused(stored: &str) -> bool {
    !matches!(stored.trim(), "" | "on")
}

/// [`permanent_refused`] for this build: NeoDesk Headless (`headless`)
/// never refuses, as nobody is at it to allow a session and its device
/// password has the shell's own rules (A282, W108).
pub fn permanent_refused_for(stored: &str, headless: bool) -> bool {
    !headless && permanent_refused(stored)
}

/// Whether a login may try the permanent password: the client's own
/// settings take it (`permanent_enabled`) or the logon screen fallback does
/// (`logon_fallback`), and the server's decision doesn't refuse it.
pub fn permanent_allowed(refused: bool, permanent_enabled: bool, logon_fallback: bool) -> bool {
    !refused && (permanent_enabled || logon_fallback)
}

/// Whether some password can let a caller in: the one-time password when
/// it is on and set, the permanent one when it is on, set and not refused.
pub fn has_valid_password(
    refused: bool,
    temporary_usable: bool,
    permanent_enabled: bool,
    permanent_set: bool,
) -> bool {
    temporary_usable || !refused && permanent_enabled && permanent_set
}

/// Whether a login that got as far as authorization by the permanent
/// password is refused there: the decision may have arrived while it
/// waited for its second factor.
pub fn refused_at_authorization(by_permanent_password: bool, refused: bool) -> bool {
    by_permanent_password && refused
}

/// The sessions to end when a sealed answer leaves the kept decision
/// `stored`: every open one the permanent password let in (`sessions` is
/// each session's ID and whether the permanent password let it in), when
/// the decision refuses it. None on NeoDesk Headless.
pub fn sessions_to_end(stored: &str, headless: bool, sessions: &[(i32, bool)]) -> Vec<i32> {
    if !permanent_refused_for(stored, headless) {
        return Vec::new();
    }
    let mut ids: Vec<i32> = sessions.iter().filter(|(_, by_permanent)| *by_permanent).map(|(id, _)| *id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_on_and_none_leave_the_permanent_password_open() {
        assert_eq!(stored_after(Field::Text("off")), Some("off"));
        assert_eq!(stored_after(Field::Text(" on ")), Some("on"));
        assert_eq!(stored_after(Field::Text("none")), Some(""));
        assert_eq!(stored_after(Field::Text("maybe")), Some("off"), "an unknown word");
        assert_eq!(stored_after(Field::Text("")), Some("off"));
        assert_eq!(stored_after(Field::Other), Some("off"), "not a text");
        assert_eq!(stored_after(Field::Missing), None, "an older server keeps what was");
        for kept in ["off", "OFF", "x", " off "] {
            assert!(permanent_refused(kept), "{kept:?}");
        }
        for kept in ["", "on", " on ", "  "] {
            assert!(!permanent_refused(kept), "{kept:?}");
        }
        for word in ["off", "on", "none", "?"] {
            let stored = stored_after(Field::Text(word)).unwrap();
            assert_eq!(permanent_refused(stored), word != "on" && word != "none", "{word}");
        }
    }

    /// W108: a Headless shell login by its device password still works in
    /// an "Ask always" organization.
    #[test]
    fn headless_never_refuses_its_device_password() {
        assert!(!permanent_refused_for("off", true));
        assert!(permanent_refused_for("off", false));
        assert!(!permanent_refused_for("", false));
        assert!(permanent_allowed(permanent_refused_for("off", true), true, false));
    }

    #[test]
    fn a_refusal_closes_the_permanent_password_and_the_logon_screen_fallback() {
        assert!(permanent_allowed(false, true, false));
        assert!(permanent_allowed(false, false, true), "the logon screen fallback as before");
        assert!(!permanent_allowed(false, false, false));
        assert!(!permanent_allowed(true, true, false));
        assert!(!permanent_allowed(true, false, true), "the logon screen fallback");
        assert!(!permanent_allowed(true, true, true));
    }

    #[test]
    fn under_a_refusal_only_the_one_time_password_counts() {
        assert!(has_valid_password(false, false, true, true));
        assert!(!has_valid_password(true, false, true, true), "only a permanent password");
        assert!(has_valid_password(true, true, true, true), "the one-time password");
        assert!(has_valid_password(true, true, false, false));
        assert!(!has_valid_password(false, false, true, false), "none set");
        assert!(!has_valid_password(false, false, false, true), "permanent off");
    }

    #[test]
    fn a_pending_second_factor_does_not_carry_a_refused_permanent_password_in() {
        assert!(refused_at_authorization(true, true));
        assert!(!refused_at_authorization(true, false));
        assert!(!refused_at_authorization(false, true), "the one-time password or Allow");
        assert!(!refused_at_authorization(false, false));
    }

    /// neodeskapp/neodesk#1040: "off" ends the sessions the permanent
    /// password let in and leaves the attended ones.
    #[test]
    fn off_ends_only_the_sessions_the_permanent_password_let_in() {
        let open = [(4, true), (7, false), (9, true), (4, true)];
        assert_eq!(sessions_to_end("off", false, &open), vec![4, 9]);
        assert_eq!(sessions_to_end("x", false, &open), vec![4, 9], "a value that doesn't read is off");
        assert_eq!(sessions_to_end("on", false, &open), Vec::<i32>::new());
        assert_eq!(sessions_to_end("", false, &open), Vec::<i32>::new(), "no decision");
        assert_eq!(sessions_to_end("off", true, &open), Vec::<i32>::new(), "NeoDesk Headless");
        assert_eq!(sessions_to_end("off", false, &[(3, false)]), Vec::<i32>::new(), "only attended ones");
        // A stock RustDesk or older NeoDesk caller shows a close reason as a
        // connection error and retries it unless it says "not allowed" or
        // "manually" (client.rs check_if_retry, the same in RustDesk)
        assert!(ENDED_TEXT.to_lowercase().contains("not allowed"), "{ENDED_TEXT}");
    }
}
