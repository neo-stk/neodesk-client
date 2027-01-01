//! What a permission switch from the connection manager may do to a
//! connection's subscriptions.
//!
//! The keyboard, clipboard and file switches of the accept window reach the
//! connection while it still waits for approval, and Android sends its input
//! and clipboard switches to every connection. A switch may record the new
//! value at any time, but it may start the clipboard and cursor services only
//! for an approved remote desktop session. A session that is approved later
//! subscribes from the recorded values (`try_sub_monitor_services`).
//!
//! Std only, so the tests run alone:
//! `rustc --edition 2021 --test src/server/permission_switch.rs`.

/// What the connection does with a permission switch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum SwitchEffect {
    /// The switch doesn't apply to this kind of session: change nothing.
    Ignore,
    /// Record the value and tell the peer, but start no service.
    Record,
    /// Record the value and update the services it controls.
    Apply,
}

/// `authorized`: the session was approved. `remote`: it is a remote desktop
/// session, not file transfer, port forwarding, camera or terminal.
pub(crate) fn switch_effect(name: &str, authorized: bool, remote: bool) -> SwitchEffect {
    match name {
        // Only a remote desktop session has keyboard and clipboard.
        "keyboard" | "clipboard" if !remote => SwitchEffect::Ignore,
        // These start the clipboard (and cursor) services.
        "keyboard" | "clipboard" | "file" => {
            if authorized && remote {
                SwitchEffect::Apply
            } else {
                SwitchEffect::Record
            }
        }
        _ => SwitchEffect::Apply,
    }
}

/// Whether a file clipboard message from the connection manager may go to
/// the peer.
pub(crate) fn may_send_clipboard_file(authorized: bool, remote: bool) -> bool {
    authorized && remote
}

/// A file clipboard message from the connection manager, when it may go to
/// the peer: the message passes through here, so no path forwards it
/// unchecked.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn clipboard_file_for_peer<T>(authorized: bool, remote: bool, clip: T) -> Option<T> {
    may_send_clipboard_file(authorized, remote).then_some(clip)
}

/// A service a permission switch controls.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Service {
    Clipboard,
    FileClipboard,
    Cursor,
}

/// Whether each service should run for the session as it is now.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Wanted {
    pub clipboard: bool,
    pub file_clipboard: bool,
    pub cursor: bool,
}

/// The services the switch `name` turns on or off, with whether each
/// should run: none unless the switch applies (an approved remote desktop
/// session).
pub(crate) fn switch_subscriptions(
    name: &str,
    effect: SwitchEffect,
    wanted: Wanted,
) -> Vec<(Service, bool)> {
    if effect != SwitchEffect::Apply {
        return Vec::new();
    }
    match name {
        "keyboard" => vec![
            (Service::Clipboard, wanted.clipboard),
            (Service::FileClipboard, wanted.file_clipboard),
            (Service::Cursor, wanted.cursor),
        ],
        "clipboard" => vec![(Service::Clipboard, wanted.clipboard)],
        "file" => vec![(Service::FileClipboard, wanted.file_clipboard)],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_session_records_without_subscribing() {
        for name in ["keyboard", "clipboard", "file"] {
            assert_eq!(switch_effect(name, false, true), SwitchEffect::Record, "{name}");
        }
    }

    #[test]
    fn approved_remote_session_subscribes() {
        for name in ["keyboard", "clipboard", "file"] {
            assert_eq!(switch_effect(name, true, true), SwitchEffect::Apply, "{name}");
        }
    }

    #[test]
    fn other_sessions_ignore_keyboard_and_clipboard() {
        for authorized in [false, true] {
            assert_eq!(switch_effect("keyboard", authorized, false), SwitchEffect::Ignore);
            assert_eq!(switch_effect("clipboard", authorized, false), SwitchEffect::Ignore);
        }
    }

    #[test]
    fn file_switch_on_other_sessions_starts_no_clipboard() {
        // File transfer sessions keep their file permission, but the switch
        // must not start the file clipboard for them.
        assert_eq!(switch_effect("file", true, false), SwitchEffect::Record);
        assert_eq!(switch_effect("file", false, false), SwitchEffect::Record);
    }

    #[test]
    fn other_switches_keep_their_behaviour() {
        for name in ["audio", "restart", "recording", "block_input", "privacy_mode"] {
            assert_eq!(switch_effect(name, false, true), SwitchEffect::Apply, "{name}");
            assert_eq!(switch_effect(name, true, false), SwitchEffect::Apply, "{name}");
        }
    }

    /// A pending session, or one that isn't a remote desktop session,
    /// starts none of the services; an approved one gets the ones its
    /// switch controls.
    #[test]
    fn only_an_approved_remote_session_starts_the_switches_services() {
        let all = Wanted { clipboard: true, file_clipboard: true, cursor: true };
        for name in ["keyboard", "clipboard", "file"] {
            for (authorized, remote) in [(false, true), (false, false), (true, false)] {
                let effect = switch_effect(name, authorized, remote);
                assert!(
                    switch_subscriptions(name, effect, all).is_empty(),
                    "{name} authorized={authorized} remote={remote}"
                );
            }
        }
        let effect = switch_effect("keyboard", true, true);
        assert_eq!(
            switch_subscriptions("keyboard", effect, all),
            [(Service::Clipboard, true), (Service::FileClipboard, true), (Service::Cursor, true)]
        );
        let effect = switch_effect("clipboard", true, true);
        assert_eq!(switch_subscriptions("clipboard", effect, all), [(Service::Clipboard, true)]);
        let effect = switch_effect("file", true, true);
        assert_eq!(switch_subscriptions("file", effect, all), [(Service::FileClipboard, true)]);
        let off = Wanted { clipboard: false, file_clipboard: false, cursor: false };
        assert_eq!(switch_subscriptions("clipboard", switch_effect("clipboard", true, true), off), [(Service::Clipboard, false)]);
    }

    #[test]
    fn a_file_clipboard_message_reaches_only_an_approved_remote_session() {
        assert_eq!(clipboard_file_for_peer(true, true, 7), Some(7));
        assert_eq!(clipboard_file_for_peer(false, true, 7), None);
        assert_eq!(clipboard_file_for_peer(true, false, 7), None);
    }

    #[test]
    fn clipboard_files_go_only_to_approved_remote_sessions() {
        assert!(may_send_clipboard_file(true, true));
        assert!(!may_send_clipboard_file(false, true));
        assert!(!may_send_clipboard_file(true, false));
        assert!(!may_send_clipboard_file(false, false));
    }
}
