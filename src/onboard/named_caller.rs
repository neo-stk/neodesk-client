//! Two kinds of caller name the server gives, kept apart (#673).
//!
//! - A vouched caller ([`super::Helper`]): the server confirmed the caller
//!   before it got in (quick support A271, unattended access A279), and
//!   the app acts on that. The caller may be let in by click or without
//!   Allow, the scam warning stays away, and privacy mode and blocking
//!   input keep their defaults ([`super::scam_guard`]).
//! - A named caller ([`NamedCaller`]): the server says who it is without
//!   letting it in. The caller got in with the device password (#673), or
//!   waits for the person's Allow (#1184)
//!   (`POST /api/nd/session/caller`, [`super::password_caller`], or a
//!   refusal of the unattended check, [`super::unattended`]). The
//!   connection window shows that name instead of "Someone unknown", and
//!   nothing else changes: for everything that asks whether the server
//!   vouched, a named caller counts as nobody vouched.
//!
//! The connection keeps the two in different fields of different types, and
//! [`shown`] is the one place that turns either into what the window
//! shows. A name the caller gives itself is no third kind: on a computer an
//! organization's server manages it isn't shown at all.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/named_caller.rs`.

/// How the named caller connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The browser viewer of the web console.
    Console,
    /// NeoDesk Desktop signed in to NeoDesk.
    Desktop,
}

impl Via {
    /// The server's `via`; anything but "desktop" is the web console, as
    /// for a vouched caller.
    pub fn of(via: &str) -> Self {
        if via == "desktop" {
            Via::Desktop
        } else {
            Via::Console
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            Via::Console => "console",
            Via::Desktop => "desktop",
        }
    }
}

/// A caller the server named without letting it in: one with the device
/// password, or one that waits for Allow. Never a vouched caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedCaller {
    pub name: String,
    /// The console account's picture as a data URL, when it has one.
    pub avatar: Option<String>,
    pub via: Via,
}

/// What the connection window gets about a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub name: String,
    pub avatar: String,
    /// The server vouched for the caller.
    pub vouched: bool,
    /// How a named caller connected ("console" or "desktop"); empty for any
    /// other caller.
    pub named_via: String,
}

/// What the window shows: the vouched caller's name and picture when the
/// server vouched (`vouched`), else a named caller's, else the caller's
/// own, and on a `managed` computer no name: there the person expects a name
/// to come from the server. Only `vouched` makes the result vouched.
pub fn shown(
    vouched: Option<(String, String)>,
    named: Option<&NamedCaller>,
    own_name: String,
    own_avatar: String,
    managed: bool,
) -> Shown {
    if let Some((name, avatar)) = vouched {
        return Shown {
            name,
            avatar,
            vouched: true,
            named_via: String::new(),
        };
    }
    match named.filter(|n| !n.name.trim().is_empty()) {
        Some(named) => Shown {
            name: named.name.clone(),
            avatar: named.avatar.clone().unwrap_or_default(),
            vouched: false,
            named_via: named.via.wire().to_owned(),
        },
        None if managed => Shown {
            name: String::new(),
            avatar: String::new(),
            vouched: false,
            named_via: String::new(),
        },
        None => Shown {
            name: own_name,
            avatar: own_avatar,
            vouched: false,
            named_via: String::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn olga(via: Via) -> NamedCaller {
        NamedCaller {
            name: "Olga Operator".to_owned(),
            avatar: Some("data:image/png;base64,iVBORw0K".to_owned()),
            via,
        }
    }

    #[test]
    fn a_named_caller_is_shown_by_name_and_never_counts_as_vouched() {
        let shown = shown(
            None,
            Some(&olga(Via::Console)),
            "neodesk-web".to_owned(),
            String::new(),
            true,
        );
        assert_eq!(shown.name, "Olga Operator");
        assert_eq!(shown.avatar, "data:image/png;base64,iVBORw0K");
        assert_eq!(shown.named_via, "console");
        assert!(!shown.vouched, "a name the server gave after a password login is not a vouch");
    }

    #[test]
    fn a_managed_computer_never_shows_the_name_a_caller_gives_itself() {
        let shown = shown(None, None, "IT Support".to_owned(), "own.png".to_owned(), true);
        assert_eq!((shown.name.as_str(), shown.avatar.as_str(), shown.vouched), ("", "", false));
    }

    #[test]
    fn a_vouched_caller_wins_over_a_named_one() {
        let shown = shown(
            Some(("Mara Jensen".to_owned(), String::new())),
            Some(&olga(Via::Desktop)),
            "x".to_owned(),
            String::new(),
            true,
        );
        assert_eq!(
            shown,
            Shown {
                name: "Mara Jensen".to_owned(),
                avatar: String::new(),
                vouched: true,
                named_via: String::new(),
            }
        );
    }

    #[test]
    fn without_a_name_the_window_says_what_it_says_today() {
        let own = |named: Option<&NamedCaller>| {
            shown(None, named, "Laptop".to_owned(), "own.png".to_owned(), false)
        };
        let today = Shown {
            name: "Laptop".to_owned(),
            avatar: "own.png".to_owned(),
            vouched: false,
            named_via: String::new(),
        };
        assert_eq!(own(None), today);
        let blank = NamedCaller {
            name: " ".to_owned(),
            ..olga(Via::Console)
        };
        assert_eq!(own(Some(&blank)), today);
        assert_eq!(shown(None, Some(&olga(Via::Desktop)), String::new(), String::new(), false).named_via, "desktop");
    }

    #[test]
    fn via_is_the_web_console_unless_it_says_desktop() {
        assert_eq!(Via::of("desktop"), Via::Desktop);
        assert_eq!(Via::of("console"), Via::Console);
        assert_eq!(Via::of(""), Via::Console);
    }
}
