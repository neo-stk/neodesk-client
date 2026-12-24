//! Who may talk on the main IPC socket and the root service's sockets on
//! Linux and macOS.
//!
//! The main socket of an installed client hands out the one-time password
//! and takes settings, so its listener admits root, and a process of its own
//! account only when that process runs the same program. In turn root talks
//! to a person's main socket, and the person's server process talks to the
//! root service's sockets, only after checking who answers there.
//!
//! The other sockets of an account (`_cm`, `_pa`, `_url`, `_whiteboard`,
//! [`is_account_channel`]) follow the main socket's rule on both ends. Any
//! program of the account can still end or debug this one, so the check
//! keeps the account's other programs from using a socket by mistake and is
//! no protection from a hostile one (#1147).
//!
//! On Linux the person's server process hides which program it runs: it
//! can't be inspected or dumped (`ipc::protect_session_host`), and then the
//! account's other processes may not read its `/proc/<pid>/exe` either. The
//! session window has to admit it all the same, or the service takes the
//! missing window for the end of the session and stops the server. So on
//! these sockets, and only there, a process of the account that hides its
//! program counts as this app: one that uses a socket by mistake doesn't
//! hide.
//!
//! The listener checks a peer's program when it accepts the connection,
//! which needs the peer still running. A process that sends one message and
//! exits could be gone by then, so a client of an installed main socket
//! first waits for one answer: after it, the listener has admitted it.
//!
//! Std only, so the tests run alone:
//! `rustc --edition 2021 --test src/ipc/unix_peer.rs`.

/// Whether the main IPC listener, running as `server_uid`, admits a peer.
/// `same_program` is asked only when the answer depends on it.
pub(crate) fn main_listener_admits(
    peer_uid: Option<u32>,
    server_uid: u32,
    installed: bool,
    same_program: impl FnOnce() -> bool,
) -> bool {
    match peer_uid {
        Some(0) => true,
        Some(uid) if uid == server_uid => !installed || same_program(),
        _ => false,
    }
}

/// What can be told about the program a peer runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PeerProgram {
    Same,
    /// Another one, or it can't be told.
    Other,
    /// The system doesn't let this account see it (Linux: "permission
    /// denied" for `/proc/<pid>/exe`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Hidden,
}

/// Whether a peer of the same account counts as this app on the socket
/// `postfix`. A hidden program does on the account's other sockets, never
/// on the main one or the root service's.
pub(crate) fn counts_as_this_app(program: PeerProgram, postfix: &str) -> bool {
    match program {
        PeerProgram::Same => true,
        PeerProgram::Other => false,
        PeerProgram::Hidden => is_account_channel(postfix),
    }
}

/// Whether `postfix` is a socket between processes of one account that run
/// the same program, other than the main one.
pub(crate) fn is_account_channel(postfix: &str) -> bool {
    matches!(postfix, "_cm" | "_pa" | "_url" | "_whiteboard")
}

/// Whether a process running as `euid` talks to the listener it reached on
/// an account's socket: the same account, and for an `installed` client the
/// same program.
pub(crate) fn talks_to_account_listener(
    peer_uid: Option<u32>,
    euid: u32,
    installed: bool,
    same_program: impl FnOnce() -> bool,
) -> bool {
    peer_uid == Some(euid) && (!installed || same_program())
}

/// Whether a client of the main socket waits for the listener to admit it
/// before it sends anything: a process of an installed client that is not
/// root (root is admitted by its account alone).
pub(crate) fn waits_for_admission(euid: u32, installed: bool) -> bool {
    euid != 0 && installed
}

/// Whether the process answering on one of the root service's sockets
/// (`_service`, `_service_audit`, `_uinput_*`) may be talked to.
pub(crate) fn is_root_service(peer_uid: Option<u32>) -> bool {
    peer_uid == Some(0)
}

/// Whether root may talk to the process answering on the main socket of the
/// account `uid`: that account's server process, running the same program.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_user_main_server(
    peer_uid: Option<u32>,
    uid: u32,
    same_program: impl FnOnce() -> bool,
) -> bool {
    peer_uid == Some(uid) && same_program()
}

/// The path a running program was started from, when a package update
/// replaced its file since: Linux names it `<path> (deleted)`. The file now
/// at that path is the update of the same installed program.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn replaced_program_path(exe: &str) -> Option<&str> {
    exe.strip_suffix(" (deleted)").filter(|path| path.starts_with('/'))
}

/// Whether a replaced program's path may stand for the running program:
/// only root can write the file and every folder above it (`(owner,
/// mode)` of each, the file first). An installed package's path is like
/// that; a copy in a folder of the person's is not.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn only_root_writes(chain: &[(u32, u32)]) -> bool {
    const GROUP_OR_OTHERS_WRITE: u32 = 0o022;
    !chain.is_empty()
        && chain
            .iter()
            .all(|(owner, mode)| *owner == 0 && mode & GROUP_OR_OTHERS_WRITE == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERSON: u32 = 1000;
    const OTHER: u32 = 1001;

    #[test]
    fn root_is_always_admitted() {
        assert!(main_listener_admits(Some(0), PERSON, true, || false));
        assert!(main_listener_admits(Some(0), 0, true, || false));
    }

    #[test]
    fn same_account_needs_the_same_program_when_installed() {
        assert!(main_listener_admits(Some(PERSON), PERSON, true, || true));
        assert!(!main_listener_admits(Some(PERSON), PERSON, true, || false));
    }

    #[test]
    fn a_portable_client_admits_its_own_account() {
        assert!(main_listener_admits(Some(PERSON), PERSON, false, || false));
    }

    #[test]
    fn a_client_talks_only_to_its_own_accounts_program() {
        assert!(talks_to_account_listener(Some(PERSON), PERSON, true, || true));
        assert!(!talks_to_account_listener(Some(PERSON), PERSON, true, || false));
        assert!(talks_to_account_listener(Some(PERSON), PERSON, false, || false));
        assert!(!talks_to_account_listener(Some(OTHER), PERSON, false, || true));
        assert!(!talks_to_account_listener(None, PERSON, false, || true));
        for own in ["_cm", "_pa", "_url", "_whiteboard"] {
            assert!(is_account_channel(own), "{own}");
        }
        // The main socket and the root service's have their own checks
        for other in ["", "_service", "_uinput_keyboard"] {
            assert!(!is_account_channel(other), "{other}");
        }
    }

    #[test]
    fn a_hidden_program_counts_only_on_an_accounts_other_sockets() {
        for own in ["_cm", "_pa", "_url", "_whiteboard"] {
            assert!(counts_as_this_app(PeerProgram::Hidden, own), "{own}");
            assert!(counts_as_this_app(PeerProgram::Same, own), "{own}");
            assert!(!counts_as_this_app(PeerProgram::Other, own), "{own}");
        }
        for strict in ["", "_service", "_service_audit", "_uinput_keyboard"] {
            assert!(!counts_as_this_app(PeerProgram::Hidden, strict), "{strict}");
            assert!(counts_as_this_app(PeerProgram::Same, strict), "{strict}");
            assert!(!counts_as_this_app(PeerProgram::Other, strict), "{strict}");
        }
    }

    #[test]
    fn other_accounts_and_unknown_peers_are_refused() {
        assert!(!main_listener_admits(Some(OTHER), PERSON, true, || true));
        assert!(!main_listener_admits(Some(OTHER), PERSON, false, || true));
        assert!(!main_listener_admits(None, PERSON, false, || true));
        // A root listener (the login screen's server) admits only root.
        assert!(!main_listener_admits(Some(PERSON), 0, true, || true));
    }

    #[test]
    fn the_program_is_not_asked_when_the_account_decides() {
        let mut asked = false;
        main_listener_admits(Some(OTHER), PERSON, true, || {
            asked = true;
            true
        });
        assert!(!asked);
    }

    #[test]
    fn installed_clients_that_are_not_root_wait() {
        assert!(waits_for_admission(PERSON, true));
        assert!(!waits_for_admission(0, true));
        assert!(!waits_for_admission(PERSON, false));
    }

    #[test]
    fn only_root_answers_for_the_service() {
        assert!(is_root_service(Some(0)));
        assert!(!is_root_service(Some(PERSON)));
        assert!(!is_root_service(None));
    }

    #[test]
    fn root_talks_only_to_the_accounts_own_server() {
        assert!(is_user_main_server(Some(PERSON), PERSON, || true));
        assert!(!is_user_main_server(Some(PERSON), PERSON, || false));
        assert!(!is_user_main_server(Some(OTHER), PERSON, || true));
        assert!(!is_user_main_server(None, PERSON, || true));
        assert!(is_user_main_server(Some(0), 0, || true));
    }

    #[test]
    fn only_a_path_only_root_writes_stands_for_a_replaced_program() {
        assert!(only_root_writes(&[(0, 0o100755), (0, 0o40755), (0, 0o40755)]));
        // The person's own file or folder
        assert!(!only_root_writes(&[(1000, 0o100755), (0, 0o40755)]));
        assert!(!only_root_writes(&[(0, 0o100755), (1000, 0o40755)]));
        // Writable by a group or by everyone, as /tmp is
        assert!(!only_root_writes(&[(0, 0o100775), (0, 0o40755)]));
        assert!(!only_root_writes(&[(0, 0o100755), (0, 0o41777)]));
        assert!(!only_root_writes(&[]));
    }

    #[test]
    fn a_replaced_program_is_known_by_its_path() {
        assert_eq!(
            replaced_program_path("/usr/share/neodesk/neodesk (deleted)"),
            Some("/usr/share/neodesk/neodesk")
        );
        assert_eq!(replaced_program_path("/usr/share/neodesk/neodesk"), None);
        assert_eq!(replaced_program_path("neodesk (deleted)"), None);
    }
}
