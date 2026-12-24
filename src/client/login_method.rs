//! How a session gets in: with a password as usual, or with **Request
//! approval**, where the person at the other computer is asked and no
//! password goes out, also not a saved one.
//!
//! The way to pass it on from the menus comes from RustDesk
//! (rustdesk/rustdesk#16784).

use super::{send_login, Interface, LoginConfigHandler};
use hbb_common::{rendezvous_proto::ConnType, Stream};
use std::sync::{Arc, RwLock};

const REQUEST_APPROVAL: &str = "request-approval";

/// What the app says when the other computer only takes a password. A NeoDesk
/// computer answers so (server/connection.rs); one with RustDesk or an older
/// NeoDesk says nothing, there the session waits like any unanswered one.
pub(super) const PASSWORD_ONLY: &str = "nd-approval-password-only";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LoginMethod {
    #[default]
    Automatic,
    RequestApproval,
}

impl LoginConfigHandler {
    pub(crate) fn set_login_method(&mut self, method: &str) -> bool {
        self.login_method = match method {
            REQUEST_APPROVAL => LoginMethod::RequestApproval,
            _ => return false,
        };
        true
    }

    /// Whether this session sends no password and leaves a saved one alone.
    pub(crate) fn skips_saved_password(&self) -> bool {
        self.login_method != LoginMethod::Automatic
    }

    pub(crate) fn get_login_method(&self) -> &'static str {
        match self.login_method {
            LoginMethod::Automatic => "",
            LoginMethod::RequestApproval => REQUEST_APPROVAL,
        }
    }
}

/// Asks the person at the other computer. A terminal as administrator asks
/// here for the account first, the request goes with it.
pub(super) async fn ask_for_approval(
    lc: Arc<RwLock<LoginConfigHandler>>,
    interface: &impl Interface,
    peer: &mut Stream,
) {
    let as_admin = {
        let mut lc = lc.write().unwrap();
        // One connection of a tunnel asks, the others wait (port_forward.rs)
        lc.asked_for_password = true;
        lc.conn_type == ConnType::TERMINAL && lc.is_terminal_admin
    };
    if as_admin {
        interface.msgbox("terminal-admin-login-request-approval", "", "", "");
        return;
    }
    interface.msgbox(
        "wait-remote-accept-nook",
        "Prompt",
        "Please wait for the remote side to accept your session request...",
        "",
    );
    send_login(lc, String::new(), String::new(), Vec::new(), peer).await;
}

#[cfg(test)]
mod tests {
    use super::super::{password_changed_tests::Boxes, *};
    use super::*;
    use hbb_common::{tcp::FramedStream, tokio::net::{TcpListener, TcpStream}};

    async fn connection() -> (Stream, Stream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (here, there) = hbb_common::tokio::join!(TcpStream::connect(addr), listener.accept());
        (
            Stream::Tcp(FramedStream::from(here.unwrap(), addr)),
            Stream::Tcp(FramedStream::from(there.unwrap().0, addr)),
        )
    }

    /// A session with every password there can be: a saved one, the one of
    /// the last login and a shared one.
    fn session(conn_type: ConnType, method: &str) -> Boxes {
        let ui = Boxes::default();
        {
            let mut lc = ui.lc.write().unwrap();
            lc.id = format!("request-approval-{}", Uuid::new_v4());
            lc.conn_type = conn_type;
            lc.config.password = vec![1; 32];
            lc.password = vec![2; 32];
            lc.shared_password = Some("shared".to_owned());
            assert_eq!(lc.set_login_method(method), !method.is_empty());
        }
        ui
    }

    async fn login(ui: &Boxes) -> LoginRequest {
        let (mut here, mut there) = connection().await;
        let hash = Hash { salt: "salt".into(), challenge: "challenge".into(), ..Default::default() };
        assert!(handle_hash(ui.lc.clone(), "typed", hash, ui, &mut here).await);
        let bytes = there.next_timeout(3000).await.unwrap().unwrap();
        Message::parse_from_bytes(&bytes).unwrap().login_request().clone()
    }

    #[tokio::test]
    async fn only_request_approval_sends_no_password() {
        for conn_type in [
            ConnType::DEFAULT_CONN,
            ConnType::FILE_TRANSFER,
            ConnType::VIEW_CAMERA,
            ConnType::TERMINAL,
            ConnType::PORT_FORWARD,
        ] {
            let ui = session(conn_type, "");
            assert!(!login(&ui).await.password.is_empty(), "{conn_type:?}");

            let ui = session(conn_type, REQUEST_APPROVAL);
            assert!(login(&ui).await.password.is_empty(), "{conn_type:?}");
            let shown = ui.shown.lock().unwrap();
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].0, "wait-remote-accept-nook");
        }
    }

    #[test]
    fn a_saved_password_stays_as_it_is() {
        for (method, kept) in [("", false), (REQUEST_APPROVAL, true)] {
            let ui = session(ConnType::DEFAULT_CONN, method);
            let mut lc = ui.lc.write().unwrap();
            lc.config.store(&lc.id);
            lc.password.clear();
            lc.remember = false;
            lc.handle_peer_info(&PeerInfo::default());
            let saved = PeerConfig::load(&lc.id).password;
            PeerConfig::remove(&lc.id);
            assert_eq!(saved == vec![1; 32], kept, "{method:?}");
        }
    }

    #[test]
    fn a_computer_that_only_takes_a_password_ends_the_request() {
        let ui = session(ConnType::DEFAULT_CONN, REQUEST_APPROVAL);
        assert!(!ui.handle_login_error(LOGIN_MSG_PASSWORD_EMPTY));
        assert_eq!(ui.shown.lock().unwrap()[0].2, PASSWORD_ONLY);

        // Without the request the prompt opens, but not a second time
        let ui = session(ConnType::DEFAULT_CONN, "");
        assert!(ui.handle_login_error(LOGIN_MSG_PASSWORD_EMPTY));
        assert_eq!(ui.shown.lock().unwrap()[0].0, "input-password");
        ui.lc.write().unwrap().asked_for_password = true;
        assert!(ui.handle_login_error(LOGIN_MSG_PASSWORD_EMPTY));
        assert_eq!(ui.shown.lock().unwrap().len(), 1);
    }
}
