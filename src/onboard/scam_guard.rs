//! The scam warning of the full desktop client.
//!
//! Scammers call people, pretend to be their bank, Microsoft or the police,
//! and talk them into installing a remote desktop app and letting them in.
//! The app warns once before that can happen, and only where nobody else
//! answers for the caller:
//!
//! - A session the server vouches for never warns: a quick support caller
//!   the console confirmed, the supporter the one-time password went to,
//!   and a caller let in by unattended access ([`super::caller`],
//!   [`super::unattended`]).
//! - A managed device never warns: the installed Companion, and a full client
//!   enrolled in its server that reads the organization's device policy
//!   over HTTPS, once an administrator allowed that server
//!   ([`super::server_stands_for_callers`]). An organization's helpdesk
//!   sees no warning on its own devices.
//! - Quick support never warns: the person started it from their support's
//!   link or code, and only a confirmed caller or the one-time password gets
//!   in.
//!
//! Everywhere else the connection manager warns before the person allows
//! the first session asked for by click, and right as the first session
//! starts that came in with the one-time password (the password already let
//! it in, so the warning comes with Stop session at hand). A session with
//! the permanent password warns nowhere: nobody may sit at that computer,
//! so the warning comes when someone sets the permanent password. Each of
//! the two warnings shows until the person said they understood, once per
//! user of the install.
//!
//! Privacy mode and blocking the person's input are what scammers use to
//! hide what they do. A session may use them by default only where the
//! warning stays away: a session the server vouches for, or a managed
//! device. Everywhere else they stay off until someone chose them: the
//! organization's access rule, which sets the device's option, or the
//! device's owner in Settings ([`hiding_allowed`]).
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/scam_guard.rs`.

/// How a session asks to get in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    /// It waits for the person to click Allow.
    Request,
    /// It came in with the one-time password.
    OneTimePassword,
    /// Anything else: the permanent password, a recent session coming back,
    /// switching sides, unattended access.
    Other,
}

/// What the connection knows about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    /// A quick support session runs.
    pub quick_support: bool,
    /// The server vouched for the caller.
    pub vouched: bool,
    /// The device is managed by a server that stands for its callers
    /// ([`super::server_stands_for_callers`]).
    pub managed: bool,
    pub login: Login,
}

/// The two warnings, each shown until the person understood it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// An incoming session.
    Session(Session),
    /// The person is about to set a permanent password.
    PermanentPassword {
        managed: bool,
        quick_support: bool,
        /// A permanent password is set already: changing it warns no more.
        already_set: bool,
    },
}

/// The local option that says the person understood the session warning.
pub const SESSION_SEEN: &str = "nd-scam-warning-session";
/// The local option that says the person understood the password warning.
pub const PASSWORD_SEEN: &str = "nd-scam-warning-password";

/// Whether the trigger may warn at all, whatever the person saw before.
pub fn eligible(trigger: Trigger) -> bool {
    match trigger {
        Trigger::Session(s) => {
            !s.quick_support
                && !s.vouched
                && !s.managed
                && matches!(s.login, Login::Request | Login::OneTimePassword)
        }
        Trigger::PermanentPassword {
            managed,
            quick_support,
            already_set,
        } => !managed && !quick_support && !already_set,
    }
}

/// Whether the warning shows now: the trigger may warn and the person has
/// not said they understood it (`seen`).
pub fn due(trigger: Trigger, seen: bool) -> bool {
    eligible(trigger) && !seen
}

/// The local option that keeps whether the person understood the warning
/// of `trigger`.
pub fn seen_option(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Session(_) => SESSION_SEEN,
        Trigger::PermanentPassword { .. } => PASSWORD_SEEN,
    }
}

/// What the device's own settings say about privacy mode or blocking input
/// (the option `enable-privacy-mode` or `enable-block-input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Nobody chose: the option is empty.
    Unset,
    /// Turned on by the owner in Settings ("Y", or Full Access as the
    /// permission preset), or by the organization's access rule.
    On,
    /// Turned off ("N", or Screen Share as the permission preset), by the
    /// owner or the access rule.
    Off,
}

/// The choice in the option's `value` under the permission preset
/// `access_mode` ("full", "view", or anything else for each option on its
/// own). Any value but "" and "N" reads as on, as the option always did.
pub fn choice_of(access_mode: &str, value: &str) -> Choice {
    match access_mode {
        "full" => return Choice::On,
        "view" => return Choice::Off,
        _ => {}
    }
    match value {
        "" => Choice::Unset,
        "N" => Choice::Off,
        _ => Choice::On,
    }
}

/// Whether a session may use privacy mode or block the person's input, by
/// the device's choice: what someone chose holds, the access rule's off
/// included; unset allows it only for a session the server vouches for or
/// on a managed device. The server's own "off" for a session
/// (control_permissions) comes on top and always wins.
pub fn hiding_allowed(choice: Choice, vouched: bool, managed: bool) -> bool {
    match choice {
        Choice::On => true,
        Choice::Off => false,
        Choice::Unset => vouched || managed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(login: Login) -> Session {
        Session {
            quick_support: false,
            vouched: false,
            managed: false,
            login,
        }
    }

    fn password() -> Trigger {
        Trigger::PermanentPassword {
            managed: false,
            quick_support: false,
            already_set: false,
        }
    }

    #[test]
    fn the_first_session_nobody_vouches_for_warns_once() {
        for login in [Login::Request, Login::OneTimePassword] {
            let first = Trigger::Session(session(login));
            assert!(due(first, false), "{login:?}");
            assert!(!due(first, true), "{login:?} the second time");
        }
    }

    #[test]
    fn a_vouched_caller_and_quick_support_never_warn() {
        let vouched = Session {
            vouched: true,
            ..session(Login::Request)
        };
        assert!(!due(Trigger::Session(vouched), false));
        // A quick support caller the console confirmed
        let confirmed = Session {
            quick_support: true,
            vouched: true,
            ..session(Login::Request)
        };
        assert!(!due(Trigger::Session(confirmed), false));
        // Quick support with the one-time password the console handed out
        let qs_password = Session {
            quick_support: true,
            ..session(Login::OneTimePassword)
        };
        assert!(!due(Trigger::Session(qs_password), false));
    }

    #[test]
    fn a_managed_device_never_warns() {
        for login in [Login::Request, Login::OneTimePassword, Login::Other] {
            let managed = Session {
                managed: true,
                ..session(login)
            };
            assert!(!due(Trigger::Session(managed), false), "{login:?}");
        }
        let managed_password = Trigger::PermanentPassword {
            managed: true,
            quick_support: false,
            already_set: false,
        };
        assert!(!due(managed_password, false));
    }

    #[test]
    fn a_session_with_the_permanent_password_warns_when_the_password_is_set() {
        assert!(!due(Trigger::Session(session(Login::Other)), false));
        assert!(due(password(), false));
        assert!(!due(password(), true), "not again");
        let changing = Trigger::PermanentPassword {
            managed: false,
            quick_support: false,
            already_set: true,
        };
        assert!(!due(changing, false), "an install that has one keeps working");
    }

    #[test]
    fn each_warning_keeps_its_own_answer() {
        assert_eq!(seen_option(Trigger::Session(session(Login::Request))), SESSION_SEEN);
        assert_eq!(seen_option(password()), PASSWORD_SEEN);
        assert_ne!(SESSION_SEEN, PASSWORD_SEEN);
    }

    #[test]
    fn hiding_is_off_by_default_for_a_session_nobody_vouches_for() {
        let unset = choice_of("", "");
        assert_eq!(unset, Choice::Unset);
        assert!(!hiding_allowed(unset, false, false));
    }

    #[test]
    fn a_vouched_session_or_a_managed_device_keeps_hiding_by_default() {
        assert!(hiding_allowed(Choice::Unset, true, false));
        assert!(hiding_allowed(Choice::Unset, false, true));
        // The organization's access rule turned it on
        assert!(hiding_allowed(choice_of("", "Y"), true, true));
        assert!(hiding_allowed(choice_of("", "Y"), false, false));
    }

    #[test]
    fn the_owners_choice_holds_on_an_unmanaged_device() {
        assert!(hiding_allowed(choice_of("", "Y"), false, false));
        assert!(hiding_allowed(choice_of("full", ""), false, false), "Full Access");
        assert!(!hiding_allowed(choice_of("view", "Y"), true, true), "Screen Share");
    }

    #[test]
    fn off_wins_for_everyone() {
        let off = choice_of("", "N");
        assert_eq!(off, Choice::Off);
        for (vouched, managed) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(!hiding_allowed(off, vouched, managed), "{vouched} {managed}");
        }
        assert_eq!(choice_of("custom", "N"), Choice::Off);
    }
}
