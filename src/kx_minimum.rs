//! The oldest key exchange version this app accepts from a peer, as the
//! NeoDesk server of the computer says (Settings, Joining, Oldest key
//! exchange; neodeskapp/neodesk api/kx_minimum.go).
//!
//! Version 0 is RustDesk's original scheme with one key for both directions
//! of a session, version 1 one key per direction (hbb_common tcp.rs),
//! version 2 the quantum-safe exchange of NeoDesk's own apps (kx2.rs). The
//! server hands the minimum only inside the signed, sealed answer to the
//! device's heartbeat (`min_kx_version`), so nobody between the two can lower
//! it, and the app keeps it as a service option that the window, another
//! process (`keep`) and the server's strategy options can't change. Without
//! a server answer it is 0 and nothing changes.
//!
//! It belongs to the server that said it: [`SERVER_OPTION`] keeps that
//! server's public key, and the minimum counts while the settings name that
//! key. A move to another server starts at 0 until that one says something;
//! a new address of the same server changes nothing.
//!
//! Both roles check it once the peer's signed identity is read:
//!
//! - as controller (client.rs `secure_connection`), the version the device
//!   offers in its signed identity, before any key goes out;
//! - as the controlled side (server.rs `identity_handshake`), the version the
//!   controller picked, and it tells the controller why it ends. A
//!   connection without any encryption counts as version 0 there (server.rs
//!   `create_tcp_connection`).
//!
//! From version 1 on nothing goes unencrypted either: no direct access by IP
//! address or name (client.rs `Client::start`), and no tunnel in raw mode, whose
//! bytes leave the encrypted channel after the login (tunnel_frames.rs).
//!
//! "not allowed" in both refusals keeps the controller from reconnecting by
//! itself (client.rs `check_if_retry`), in RustDesk and older apps too.

use hbb_common::{
    config::{keys::OPTION_KEY, Config},
    kx2, log,
};
use serde_json::Value;
use std::collections::HashMap;

/// The service option that holds the minimum, a decimal number.
pub const OPTION: &str = "nd-min-kx-version";

/// The service option that holds the public key of the server whose sealed
/// answer the device keeps: this minimum, and the settings that server
/// manages (hbbs_http/sync.rs `hand_back_after_move`). Empty for values from
/// before the key was kept, which count as the configured server's
/// ([`mark_unmarked`]).
pub const SERVER_OPTION: &str = "nd-sealed-server";

/// The field of the sealed heartbeat answer.
pub const FIELD: &str = "min_kx_version";

/// Whether what a sealed answer left in `options` is of another server than
/// the settings name.
pub fn from_former_server(options: &HashMap<String, String>) -> bool {
    let get = |key: &str| options.get(key).map_or("", |v| v.trim());
    !get(SERVER_OPTION).is_empty() && get(SERVER_OPTION) != get(OPTION_KEY)
}

/// The minimum in force: what the configured server said in its last sealed
/// answer.
pub fn minimum() -> u32 {
    #[cfg(test)]
    if let Some(m) = TEST_MINIMUM.with(|m| m.get()) {
        return m;
    }
    minimum_in(&options_now())
}

/// The options the rule reads, as the settings have them now.
fn options_now() -> HashMap<String, String> {
    [OPTION, SERVER_OPTION, OPTION_KEY]
        .into_iter()
        .map(|key| (key.to_owned(), Config::get_option(key)))
        .collect()
}

fn minimum_in(options: &HashMap<String, String>) -> u32 {
    if from_former_server(options) {
        return 0;
    }
    options.get(OPTION).map_or(0, |stored| minimum_of(stored))
}

#[cfg(test)]
thread_local! {
    static TEST_MINIMUM: std::cell::Cell<Option<u32>> = std::cell::Cell::new(None);
}

/// Sets the minimum for this thread's tests (a current-thread runtime runs
/// both sides of a handshake test on it) until the guard drops, without
/// touching the config other tests read.
#[cfg(test)]
pub fn test_minimum(m: u32) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_MINIMUM.with(|c| c.set(None));
        }
    }
    TEST_MINIMUM.with(|c| c.set(Some(m)));
    Reset
}

fn minimum_of(stored: &str) -> u32 {
    stored.trim().parse().unwrap_or(0)
}

/// Takes the minimum from a sealed heartbeat answer. Call it only for an
/// answer whose envelope opened and verified: a server from before the
/// setting sends none, which is 0. `server_key` is the server key the
/// settings had when the heartbeat went out: an answer that arrives after a
/// move is still the former server's.
pub fn note_sealed(value: Option<&Value>, server_key: &str) {
    let next = sealed_minimum(value);
    let was = minimum();
    for (key, value) in sealed_options(next, server_key) {
        Config::set_option(key.to_owned(), value);
    }
    let now = minimum();
    if now != was {
        log::info!("Oldest key exchange version the server accepts: {now} (was {was})");
    }
}

/// The options to keep after a sealed answer; none without a server key,
/// which no sealed answer can come from.
fn sealed_options(minimum: u32, server_key: &str) -> Vec<(&'static str, String)> {
    let server_key = server_key.trim();
    if server_key.is_empty() {
        return Vec::new();
    }
    let minimum = if minimum == 0 { String::new() } else { minimum.to_string() };
    vec![(SERVER_OPTION, server_key.to_owned()), (OPTION, minimum)]
}

/// At the start of the service: what a version from before
/// [`SERVER_OPTION`] kept becomes the configured server's.
pub fn mark_unmarked() {
    if Config::get_option(SERVER_OPTION).is_empty() {
        Config::set_option(SERVER_OPTION.to_owned(), Config::get_option(OPTION_KEY).trim().to_owned());
    }
}

fn sealed_minimum(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .map(|v| v.min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

/// Why a session is refused when the peer's key exchange version (what the
/// device offered, or what the controller picked) is below `minimum`, or
/// None.
pub fn refusal_under(version: u32, minimum: u32) -> Option<String> {
    (version < minimum).then(|| {
        if minimum >= kx2::VERSION {
            return format!(
                "The other computer needs a current NeoDesk app for this server: it uses key exchange version {version}, and versions below {minimum} are not allowed. RustDesk can't be used with this server."
            );
        }
        format!(
            "The other computer's app is too old for this server: it uses key exchange version {version}, and versions below {minimum} are not allowed. Update NeoDesk on it and connect again."
        )
    })
}

/// [`refusal_under`] with the minimum in force.
pub fn refusal(version: u32) -> Option<String> {
    refusal_under(version, minimum())
}

/// What the controlled computer tells a controller it refuses for the
/// minimum (the close reason its window shows): the controller's own app is
/// the old one.
pub fn controller_told(version: u32, minimum: u32) -> String {
    // No RustDesk app gets there by an update
    if minimum >= kx2::VERSION {
        return format!(
            "This computer's server needs a current NeoDesk app: yours uses key exchange version {version}, and versions below {minimum} are not allowed. RustDesk can't be used with it."
        );
    }
    format!(
        "Your app is too old for this computer's server: it uses key exchange version {version}, and versions below {minimum} are not allowed. Update NeoDesk and connect again."
    )
}

/// Why the device ended an unencrypted connection, as the close reason the
/// controller shows (NeoDesk Desktop and RustDesk alike). "not allowed"
/// keeps the controller from reconnecting by itself (check_if_retry).
pub const UNENCRYPTED_REFUSED_REASON: &str =
    "Unencrypted connections are not allowed on this computer, and this one could not be encrypted.";

/// The same on the controller's side, for a device that has no encryption to
/// offer: direct access by IP address or name never has any.
pub const UNENCRYPTED_NOT_STARTED: &str =
    "Your server requires encryption, so unencrypted connections are not allowed. Direct access by IP address or name has none: connect with the computer's ID.";

/// What the caller of a tunnel hears whose app can't keep it encrypted
/// (tunnel_frames.rs, raw mode).
pub const RAW_TUNNEL_REFUSED: &str =
    "Tunnels without encryption are not allowed on this computer, and your app has no others. Use a current NeoDesk app.";

/// The same at the caller, when the device's app can't.
pub const RAW_TUNNEL_NOT_STARTED: &str =
    "Your server requires encryption, so tunnels without it are not allowed, and the app on the other computer has no others. Install a current NeoDesk app on it.";

/// Whether the server's minimum promises encryption: every version above 0
/// does, and what runs without any is refused in both roles.
pub fn requires_encryption() -> bool {
    minimum() > 0
}

/// Keeps the service's minimum and its server in options another process
/// hands the service (the window's settings): only the server's sealed answer
/// sets them.
pub fn keep(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    for key in [OPTION, SERVER_OPTION] {
        match current.get(key) {
            Some(value) => {
                incoming.insert(key.to_owned(), value.clone());
            }
            None => {
                incoming.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_sealed_field_is_the_minimum_and_none_is_zero() {
        assert_eq!(sealed_minimum(Some(&json!(1))), 1);
        assert_eq!(sealed_minimum(Some(&json!(0))), 0);
        assert_eq!(sealed_minimum(None), 0);
        // Not a whole number: the server sent nothing it means
        assert_eq!(sealed_minimum(Some(&json!("1"))), 0);
        assert_eq!(sealed_minimum(Some(&json!(-1))), 0);
        assert_eq!(minimum_of(" 1 "), 1);
        assert_eq!(minimum_of(""), 0);
        assert_eq!(minimum_of("x"), 0);
    }

    #[test]
    fn a_peer_below_the_minimum_is_refused_and_minimum_zero_refuses_nobody() {
        assert!(refusal_under(0, 1)
            .unwrap()
            .contains("key exchange version 0"));
        assert!(refusal_under(1, 1).is_none());
        assert!(refusal_under(0, 0).is_none());
        assert!(refusal_under(1, 0).is_none());
        // At minimum 1 an update helps, at 2 a RustDesk app has to go. "not
        // allowed" keeps an old app from trying again
        for text in [refusal_under(0, 1).unwrap(), controller_told(0, 1)] {
            assert!(text.contains("Update NeoDesk") && text.contains("not allowed"), "{text}");
        }
        for text in [refusal_under(1, 2).unwrap(), controller_told(1, 2)] {
            assert!(!text.contains("Update") && text.contains("RustDesk can't be used"), "{text}");
            assert!(text.contains("current NeoDesk app") && text.contains("not allowed"), "{text}");
        }
        // A minimum above what this app speaks refuses every peer
        assert!(refusal_under(
            hbb_common::tcp::KX_VERSION_LATEST,
            hbb_common::tcp::KX_VERSION_LATEST + 1
        )
        .is_some());
    }

    /// The way without encryption is refused at every minimum above 0, and no
    /// app tries again by itself after one of the texts.
    #[test]
    fn a_minimum_above_0_requires_encryption() {
        for (minimum, required) in [(0, false), (1, true), (2, true)] {
            let _min = test_minimum(minimum);
            assert_eq!(requires_encryption(), required);
        }
        for text in [
            UNENCRYPTED_REFUSED_REASON,
            UNENCRYPTED_NOT_STARTED,
            RAW_TUNNEL_REFUSED,
            RAW_TUNNEL_NOT_STARTED,
        ] {
            assert!(!crate::client::check_if_retry("error", "Connection Error", text, false), "{text}");
        }
    }

    #[test]
    fn the_minimum_counts_only_for_the_server_that_said_it() {
        fn put(options: &mut HashMap<String, String>, changes: Vec<(&'static str, String)>) {
            options.extend(changes.into_iter().map(|(k, v)| (k.to_owned(), v)));
        }
        let mut options = HashMap::new();
        // A value from before the server was kept counts, whatever the key
        put(&mut options, vec![(OPTION, "1".to_owned()), (OPTION_KEY, "A".to_owned())]);
        assert_eq!(minimum_in(&options), 1);
        put(&mut options, sealed_options(1, "A"));
        assert_eq!(minimum_in(&options), 1);
        // The same server at another address
        put(&mut options, vec![("custom-rendezvous-server", "new.example.com".to_owned())]);
        assert_eq!(minimum_in(&options), 1);
        // Another server, or none with a key: nothing until it says something
        for key in ["B", ""] {
            put(&mut options, vec![(OPTION_KEY, key.to_owned())]);
            assert_eq!(minimum_in(&options), 0, "{key:?}");
            // The former server's answer that was still on its way
            put(&mut options, sealed_options(1, "A"));
            assert_eq!(minimum_in(&options), 0, "{key:?}");
        }
        put(&mut options, vec![(OPTION_KEY, "B".to_owned())]);
        put(&mut options, sealed_options(2, "B"));
        assert_eq!(minimum_in(&options), 2);
        // Without a key nothing sealed came, so nothing is kept
        assert!(sealed_options(1, " ").is_empty());
    }

    #[test]
    fn another_process_cannot_change_or_drop_the_minimum() {
        let current: HashMap<String, String> = [
            (OPTION.to_owned(), "1".to_owned()),
            (SERVER_OPTION.to_owned(), "A".to_owned()),
        ]
        .into();
        let mut lowered: HashMap<String, String> = [
            (OPTION.to_owned(), "0".to_owned()),
            (SERVER_OPTION.to_owned(), "B".to_owned()),
            ("other".to_owned(), "x".to_owned()),
        ]
        .into();
        keep(&mut lowered, &current);
        assert_eq!(lowered.get(OPTION).map(String::as_str), Some("1"));
        assert_eq!(lowered.get(SERVER_OPTION).map(String::as_str), Some("A"));
        assert_eq!(lowered.get("other").map(String::as_str), Some("x"));
        let mut dropped: HashMap<String, String> = HashMap::new();
        keep(&mut dropped, &current);
        assert_eq!(dropped.get(OPTION).map(String::as_str), Some("1"));
        let mut added: HashMap<String, String> = [(OPTION.to_owned(), "0".to_owned())].into();
        keep(&mut added, &HashMap::new());
        assert!(added.get(OPTION).is_none());
    }
}
