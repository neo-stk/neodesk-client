//! The oldest key exchange version this app accepts from a peer, as the
//! NeoDesk server of the computer says (Settings, Joining, Oldest key
//! exchange; neodeskapp/neodesk api/kx_minimum.go).
//!
//! Version 0 is RustDesk's original scheme with one key for both directions
//! of a session, version 1 one key per direction (hbb_common tcp.rs). The
//! server hands the minimum only inside the signed, sealed answer to the
//! device's heartbeat (`min_kx_version`), so nobody between the two can lower
//! it, and the app keeps it as a service option that the window, another
//! process (`keep`) and the server's strategy options can't change. Without
//! a server answer it is 0 and nothing changes.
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
//! "not allowed" in both refusals keeps the controller from reconnecting by
//! itself (client.rs `check_if_retry`), in RustDesk and older apps too.

use hbb_common::{config::Config, log};
use serde_json::Value;
use std::collections::HashMap;

/// The service option that holds the minimum, a decimal number.
pub const OPTION: &str = "nd-min-kx-version";

/// The field of the sealed heartbeat answer.
pub const FIELD: &str = "min_kx_version";

/// The minimum in force: what the server said in its last sealed answer.
pub fn minimum() -> u32 {
    #[cfg(test)]
    if let Some(m) = TEST_MINIMUM.with(|m| m.get()) {
        return m;
    }
    minimum_of(&Config::get_option(OPTION))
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
/// setting sends none, which is 0.
pub fn note_sealed(value: Option<&Value>) {
    let next = sealed_minimum(value);
    let now = minimum();
    if next != now {
        Config::set_option(OPTION.to_owned(), next.to_string());
        log::info!("Oldest key exchange version the server accepts: {next} (was {now})");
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
    format!(
        "Your app is too old for this computer's server: it uses key exchange version {version}, and versions below {minimum} are not allowed. Update NeoDesk and connect again."
    )
}

/// Keeps the service's minimum in options another process hands the
/// service (the window's settings): only the server's sealed answer sets it.
pub fn keep(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    match current.get(OPTION) {
        Some(value) => {
            incoming.insert(OPTION.to_owned(), value.clone());
        }
        None => {
            incoming.remove(OPTION);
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
        // A minimum above what this app speaks refuses every peer
        assert!(refusal_under(
            hbb_common::tcp::KX_VERSION_LATEST,
            hbb_common::tcp::KX_VERSION_LATEST + 1
        )
        .is_some());
    }

    #[test]
    fn another_process_cannot_change_or_drop_the_minimum() {
        let current: HashMap<String, String> = [(OPTION.to_owned(), "1".to_owned())].into();
        let mut lowered: HashMap<String, String> = [
            (OPTION.to_owned(), "0".to_owned()),
            ("other".to_owned(), "x".to_owned()),
        ]
        .into();
        keep(&mut lowered, &current);
        assert_eq!(lowered.get(OPTION).map(String::as_str), Some("1"));
        assert_eq!(lowered.get("other").map(String::as_str), Some("x"));
        let mut dropped: HashMap<String, String> = HashMap::new();
        keep(&mut dropped, &current);
        assert_eq!(dropped.get(OPTION).map(String::as_str), Some("1"));
        let mut added: HashMap<String, String> = [(OPTION.to_owned(), "0".to_owned())].into();
        keep(&mut added, &HashMap::new());
        assert!(added.get(OPTION).is_none());
    }
}
