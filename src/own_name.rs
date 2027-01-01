//! The client's own name where it titles something it shows itself. Texts
//! that mean stock RustDesk (its link scheme, its public servers, the
//! credit in About) keep RustDesk's name.

/// The title of the message box that shows what a command-line option such
/// as `--join` did.
pub fn output_box_caption() -> String {
    crate::get_app_name()
}

/// The issuer an authenticator app lists the two-factor entry under.
pub fn totp_issuer() -> String {
    format!("{} Connection", crate::get_app_name())
}
