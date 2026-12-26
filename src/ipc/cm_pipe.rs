//! The connection window's pipe (`_cm`) on Windows: its name, and which window
//! belongs to it. [`check`] runs on every connection to the window, as
//! ipc/unix_peer.rs does it on Linux and macOS.

use hbb_common::{anyhow::Error, tokio::time::error::Elapsed};
#[cfg(windows)]
use {
    super::{ipc_auth, ConnClient, ConnectionTmpl},
    crate::platform::windows as win,
    hbb_common::{anyhow::Context, bail, log, ResultType},
    std::{
        os::windows::io::AsRawHandle,
        sync::{Mutex, OnceLock},
    },
    windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId},
    },
};

/// The window's usual name.
pub(super) const COMMON_NAME: &str = "_cm";

/// The SID of the Administrators group: what an elevated process makes
/// belongs to it instead of the account.
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// A Windows session and an account in it, as its SID.
#[derive(Debug)]
struct Whose {
    session: u32,
    account: String,
}

/// Whether `maker` made the pipe of a window of `person`: in their session, as
/// their account or elevated.
fn is_window_of(person: &Whose, maker: &Whose) -> bool {
    maker.session == person.session
        && (maker.account == person.account || maker.account == ADMINISTRATORS)
}

/// Whether the window needs another name after `err`, from a try to reach it.
/// Not when nothing listens there, or when nobody is signed in.
fn is_taken(err: &Error) -> bool {
    match err.downcast_ref::<std::io::Error>() {
        Some(err) => err.kind() != std::io::ErrorKind::NotFound,
        None => err.is::<Elapsed>(),
    }
}

/// A new name for the window, which gets it at its start ([`window_args`]).
fn own_name() -> String {
    format!("{COMMON_NAME}_{}", uuid::Uuid::new_v4().simple())
}

/// The arguments that start a window which listens under `name`.
pub(crate) fn window_args(name: &str) -> Vec<&str> {
    if name == COMMON_NAME {
        vec!["--cm"]
    } else {
        vec!["--cm", name]
    }
}

/// The name a process with these arguments (the program first) uses: the one
/// its server process gave it ([`window_args`]), or the common one.
fn name_from_args(mut args: impl Iterator<Item = String>) -> String {
    let is_window = args.nth(1).as_deref() == Some("--cm");
    args.next()
        .filter(|name| {
            is_window
                && name
                    .strip_prefix(COMMON_NAME)
                    .and_then(|name| name.strip_prefix('_'))
                    .map_or(false, |id| {
                        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
                    })
        })
        .unwrap_or_else(|| COMMON_NAME.to_owned())
}

#[cfg(windows)]
fn current_name() -> &'static Mutex<String> {
    static NAME: OnceLock<Mutex<String>> = OnceLock::new();
    NAME.get_or_init(|| Mutex::new(name_from_args(std::env::args())))
}

/// The name this process reaches the window under, or, in the window itself,
/// listens under.
#[cfg(windows)]
pub(crate) fn name() -> String {
    current_name().lock().unwrap().clone()
}

/// The name to start a window under after `err`, from a try to reach it under
/// `tried`: the same one, or a new one ([`is_taken`]), which this process uses
/// from then on.
#[cfg(windows)]
pub(crate) fn name_after(tried: &str, err: &Error) -> String {
    let mut name = current_name().lock().unwrap();
    // Another session of this process may have changed it already
    if is_taken(err) && *name == tried {
        log::warn!("The connection window's pipe gets a new name: {err}");
        *name = own_name();
    }
    name.clone()
}

/// The person whose connection window this process talks to: the account it
/// runs as itself (a client that isn't installed, the main window), or for the
/// service's server process the one signed in to the session it serves, over
/// Remote Desktop beside the sign-in screen as well. The account is that of
/// the desktop the server process starts the window on.
#[cfg(windows)]
fn person() -> ResultType<Whose> {
    let Some(own) = win::get_current_process_session_id() else {
        bail!("this process has no session");
    };
    if !win::is_root() {
        return Ok(Whose {
            session: own,
            account: win::current_process_user_sid_string()?,
        });
    }
    let Some(session) = win::person_session_for(own) else {
        bail!("nobody is signed in to have a connection window");
    };
    let token = win::get_user_token(session, true);
    if token.is_null() {
        bail!("nobody is signed in to session {session}");
    }
    let token = HANDLE(token as _);
    let account = win::token_user_sid_string(token, "the signed-in person");
    unsafe {
        let _ = CloseHandle(token);
    }
    Ok(Whose {
        session,
        account: account?,
    })
}

/// The session and the account that made the pipe of the client handle `pipe`,
/// read from the pipe itself and not by a process ID.
#[cfg(windows)]
fn maker_of(pipe: HANDLE) -> ResultType<Whose> {
    let mut session = 0;
    unsafe { GetNamedPipeServerSessionId(pipe, &mut session) }
        .context("Failed to read the session of the connection window's pipe")?;
    let account = ipc_auth::with_pipe_owner(pipe, |owner| {
        win::sid_string(owner, "the connection window's pipe")
    })??;
    Ok(Whose { session, account })
}

/// Checks that `conn`, a connection to the window's pipe, leads to the window
/// of [`person`].
#[cfg(windows)]
pub(super) fn check(conn: &ConnectionTmpl<ConnClient>) -> ResultType<()> {
    check_for(&person()?, conn)
}

#[cfg(windows)]
fn check_for(person: &Whose, conn: &ConnectionTmpl<ConnClient>) -> ResultType<()> {
    let pipe = HANDLE(conn.inner.get_ref().as_raw_handle());
    let is_the_window = || -> ResultType<()> {
        let maker = maker_of(pipe)?;
        if !is_window_of(person, &maker) {
            bail!("the pipe is from {maker:?}, expected {person:?}");
        }
        let mut pid = 0;
        unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }?;
        ipc_auth::ensure_peer_executable_matches_current_by_pid(pid, COMMON_NAME)
    };
    // An I/O error, so that is_taken knows it from an unknown person
    is_the_window().map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Not the connection window's pipe: {err}"),
        )
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;
    use std::io;

    const ANA: &str = "S-1-5-21-1-2-3-1001";
    const BEN: &str = "S-1-5-21-1-2-3-1002";

    fn whose(session: u32, account: &str) -> Whose {
        Whose {
            session,
            account: account.to_owned(),
        }
    }

    #[test]
    fn the_window_is_the_persons_in_their_session() {
        let ana = whose(1, ANA);
        assert!(is_window_of(&ana, &whose(1, ANA)));
        // Elevated, or an administrator on a computer without UAC
        assert!(is_window_of(&ana, &whose(1, ADMINISTRATORS)));

        // Another account
        assert!(!is_window_of(&ana, &whose(2, BEN)));
        assert!(!is_window_of(&ana, &whose(1, BEN)));
        assert!(!is_window_of(&ana, &whose(0, "S-1-5-20")));
        // Another session
        assert!(!is_window_of(&ana, &whose(2, ADMINISTRATORS)));
        assert!(!is_window_of(&ana, &whose(2, ANA)));
        assert!(!is_window_of(&ana, &whose(1, "")));
    }

    #[tokio::test]
    async fn a_name_in_use_is_left_for_a_new_one() {
        let io_error = |kind| Error::from(io::Error::from(kind));
        assert!(!is_taken(&io_error(io::ErrorKind::NotFound)));
        assert!(!is_taken(&Error::msg("nobody is signed in")));
        assert!(is_taken(&io_error(io::ErrorKind::PermissionDenied)));
        // All its instances are busy
        let busy = hbb_common::timeout(1, std::future::pending::<()>()).await;
        assert!(is_taken(&busy.unwrap_err().into()));
    }

    #[test]
    fn a_window_listens_under_the_name_it_was_started_with() {
        let name_of = |args: &[&str]| {
            let program = std::iter::once(&"neodesk.exe").chain(args);
            name_from_args(program.map(|arg| arg.to_string()))
        };
        let own = own_name();
        assert_ne!(own, own_name());
        assert_eq!(name_of(&window_args(&own)), own);
        assert_eq!(name_of(&window_args(COMMON_NAME)), COMMON_NAME);
        // Not a window, or no name of this kind
        assert_eq!(name_of(&["--server", own.as_str()]), COMMON_NAME);
        assert_eq!(name_of(&["--cm", "_service"]), COMMON_NAME);
        assert_eq!(name_of(&["--cm", r"_cm_\..\query"]), COMMON_NAME);
        assert_eq!(name_of(&[]), COMMON_NAME);
    }

    #[cfg(windows)]
    mod pipes {
        use super::*;
        use parity_tokio_ipc::{dummy_endpoint, Endpoint, SecurityAttributes};
        use std::{
            io::{BufRead, BufReader},
            os::windows::process::CommandExt,
            process::{Command, Stdio},
        };

        #[tokio::test]
        async fn a_pipe_says_whose_it_is() {
            let session = win::get_current_process_session_id().unwrap();
            let account = win::current_process_user_sid_string().unwrap();
            // The owner is named, for an elevated run of the tests
            let sddl = format!("O:{account}D:(A;;GA;;;{account})");
            let path = dummy_endpoint();
            let mut endpoint = Endpoint::new(path.clone());
            endpoint.set_security_attributes(SecurityAttributes::from_sddl(&sddl).unwrap());
            let _listener = endpoint.incoming().unwrap();
            let conn = crate::ipc::connect_with_path(1000, &path).await.unwrap();

            check_for(&whose(session, &account), &conn).unwrap();
            for other in [whose(session, BEN), whose(session + 1, &account)] {
                assert!(is_taken(&check_for(&other, &conn).unwrap_err()));
            }
        }

        /// The window's name is in use.
        #[tokio::test]
        async fn a_name_in_use_gets_no_connection() {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let path = crate::ipc::ipc_path(COMMON_NAME);
            let name = path.strip_prefix(r"\\.\pipe\").unwrap();
            let mut other = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!(
                    "$p = New-Object IO.Pipes.NamedPipeServerStream('{name}'); 'ready'; Start-Sleep 30"
                ))
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(other.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let answer = crate::ipc::connect(1000, COMMON_NAME).await;
            other.kill().unwrap();
            other.wait().unwrap();
            assert_eq!(line.trim(), "ready");
            assert!(is_taken(&answer.err().expect("no connection")));
        }
    }
}
