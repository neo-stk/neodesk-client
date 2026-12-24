//! A computer with NeoDesk Headless: nobody signs in there, its files are
//! read as the account the server or `--shell-user` names.

use hbb_common::{get_version_number, message_proto::PeerInfo};

/// platform_additions key of a computer that runs NeoDesk Headless
pub const CAPABILITY_KEY: &str = "nd_headless";

/// Whether the files can't be opened before somebody signs in there.
pub fn files_need_sign_in(pi: &PeerInfo) -> bool {
    pi.username.is_empty() && !is_headless(pi)
}

fn is_headless(pi: &PeerInfo) -> bool {
    let additions: serde_json::Value =
        serde_json::from_str(&pi.platform_additions).unwrap_or_default();
    if let Some(headless) = additions[CAPABILITY_KEY].as_bool() {
        return headless;
    }
    // Up to 1.7.0 it doesn't say so. On Linux it is the one NeoDesk (1.6.0 or
    // later, common.rs PROTOCOL_VERSION) that says nothing about files in the
    // clipboard. On Windows an older one looks like NeoDesk Desktop
    pi.platform == crate::common::PLATFORM_LINUX
        && get_version_number(&pi.version) >= get_version_number("1.6.0")
        && additions["support_view_camera"] == true
        && additions["has_file_clipboard"].is_null()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_computer_with_a_desktop_needs_somebody_signed_in() {
        let needs = |username: &str, platform: &str, version: &str, additions: &str| {
            files_need_sign_in(&PeerInfo {
                username: username.to_owned(),
                platform: platform.to_owned(),
                version: version.to_owned(),
                platform_additions: additions.to_owned(),
                ..Default::default()
            })
        };
        let headless = r#"{"nd_headless":true,"has_file_clipboard":true,"support_view_camera":true}"#;
        assert!(!needs("", "Windows", "1.7.1", headless));
        assert!(!needs("", "Linux", "1.7.1", r#"{"nd_headless":true}"#));
        // Headless 1.6.0 to 1.7.0 on Linux
        assert!(!needs("", "Linux", "1.7.0", r#"{"support_view_camera":true,"nd_os_login":true}"#));

        // Computers with a desktop
        let desktop = r#"{"support_view_camera":true,"has_file_clipboard":false}"#;
        for platform in ["Linux", "Windows"] {
            assert!(needs("", platform, "1.7.0", desktop));
            assert!(!needs("anna", platform, "1.7.0", desktop));
        }
        assert!(needs("", "Mac OS", "1.7.0", r#"{"has_file_clipboard":true}"#));
        // RustDesk, and an answer without additions
        assert!(needs("", "Linux", "1.4.5", r#"{"support_view_camera":true}"#));
        assert!(needs("", "Linux", "1.7.0", ""));
    }
}
