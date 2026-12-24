//! Auto login: who types the saved OS password when a remote session starts.
//!
//! A device that can check for its sign-in or lock screen gets the password
//! in a message (`os_login`) and types it itself, only while it is there.
//! Keys typed from here go to whatever has the focus, so they are left for
//! devices that can't.

use hbb_common::{get_version_number, message_proto::PeerInfo};

/// platform_additions key of a device that handles `os_login`
pub const CAPABILITY_KEY: &str = "nd_os_login";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedBy {
    /// The device is at an open desktop
    Nobody,
    Device,
    Caller,
}

pub fn typed_by(pi: &PeerInfo) -> TypedBy {
    let additions: serde_json::Value =
        serde_json::from_str(&pi.platform_additions).unwrap_or_default();
    // Where the console was at login (server/nd_signin.rs)
    if matches!(
        additions["logon_state"].as_str(),
        Some("desktop") | Some("logon_ui")
    ) {
        return TypedBy::Nobody;
    }
    if additions[CAPABILITY_KEY] == true || rustdesk_device_types(pi) {
        TypedBy::Device
    } else {
        TypedBy::Caller
    }
}

/// RustDesk handles `os_login` without announcing it: on Windows and macOS
/// from 1.5.1, on Linux from 1.5.6. NeoDesk names 1.6.0 or later
/// (common.rs PROTOCOL_VERSION).
fn rustdesk_device_types(pi: &PeerInfo) -> bool {
    let first = match pi.platform.as_str() {
        crate::common::PLATFORM_WINDOWS | crate::common::PLATFORM_MACOS => "1.5.1",
        crate::common::PLATFORM_LINUX => "1.5.6",
        _ => return false,
    };
    let version = get_version_number(&pi.version);
    version >= get_version_number(first) && version < get_version_number("1.6.0")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(platform: &str, version: &str, additions: &str) -> TypedBy {
        typed_by(&PeerInfo {
            platform: platform.to_owned(),
            version: version.to_owned(),
            platform_additions: additions.to_owned(),
            ..Default::default()
        })
    }

    #[test]
    fn nothing_is_typed_into_an_open_desktop() {
        for state in ["desktop", "logon_ui"] {
            for more in ["", r#","nd_os_login":true"#] {
                let additions = format!(r#"{{"logon_state":"{state}"{more}}}"#);
                assert_eq!(device("Windows", "1.6.1", &additions), TypedBy::Nobody);
            }
        }
    }

    #[test]
    fn a_device_that_checks_its_screen_types_the_password_itself() {
        let new = r#"{"logon_state":"locked","nd_os_login":true}"#;
        assert_eq!(device("Linux", "1.6.2", new), TypedBy::Device);
        assert_eq!(device("Windows", "1.5.1", ""), TypedBy::Device);
        assert_eq!(device("Mac OS", "1.5.5", "{}"), TypedBy::Device);
        assert_eq!(device("Linux", "1.5.6", ""), TypedBy::Device);
    }

    #[test]
    fn a_device_that_would_drop_the_message_gets_keys() {
        let old = r#"{"logon_state":"locked"}"#;
        assert_eq!(device("Windows", crate::common::PROTOCOL_VERSION, old), TypedBy::Caller);
        assert_eq!(device("Windows", "1.6.0", ""), TypedBy::Caller);
        assert_eq!(device("Windows", "1.5.0", ""), TypedBy::Caller);
        assert_eq!(device("Linux", "1.5.5", ""), TypedBy::Caller);
    }
}
