//! The file helper on Windows: created with the shell account's S4U token
//! (headless/windows.rs; SYSTEM's own token only when the device was joined
//! to take SYSTEM), on a duplex named pipe whose DACL lets only that
//! account and SYSTEM open it. The pipe's name goes on the helper's
//! command line; it carries nothing a guess could use, as only the account
//! may connect and the pipe takes one client.

use std::ffi::c_void;

use hbb_common::{
    anyhow::anyhow,
    log,
    tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer},
    ResultType,
};

use crate::ipc::ConnectionTmpl;
use crate::server::terminal_helper::{self, UserToken};

type Handle = isize;

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn DuplicateTokenEx(
        token: Handle,
        access: u32,
        attributes: *const c_void,
        level: u32,
        kind: u32,
        new_token: *mut Handle,
    ) -> i32;
}

/// TOKEN_ALL_ACCESS
const TOKEN_ALL_ACCESS: u32 = 0x000F_01FF;
/// SecurityImpersonation
const SECURITY_IMPERSONATION: u32 = 2;
/// TokenPrimary
const TOKEN_PRIMARY: u32 = 1;

/// This process's own token (SYSTEM) as a primary token, for a helper of
/// a device joined to run its shell as SYSTEM.
fn own_primary_token() -> ResultType<Handle> {
    let mut token: Handle = 0;
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token) } == 0 {
        return Err(anyhow!("no process token: {}", std::io::Error::last_os_error()));
    }
    let mut primary: Handle = 0;
    let ok = unsafe {
        DuplicateTokenEx(token, TOKEN_ALL_ACCESS, std::ptr::null(), SECURITY_IMPERSONATION, TOKEN_PRIMARY, &mut primary)
    };
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(anyhow!("no primary token: {}", std::io::Error::last_os_error()));
    }
    Ok(primary)
}

/// The running helper: ends with the session (the bridge drops it).
pub struct Helper {
    process: Handle,
    pub pid: u32,
}

impl Drop for Helper {
    fn drop(&mut self) {
        unsafe {
            TerminateProcess(self.process, 0);
            CloseHandle(self.process);
        }
    }
}

/// Starts the helper as `user` on a new pipe; the pipe's server end comes
/// back unconnected (wait for the helper with `connected().await`).
pub fn spawn(user: &str, conn_id: i32) -> ResultType<(Helper, NamedPipeServer)> {
    start(user, conn_id, |pipe| format!("{} {} {}", super::ARG, conn_id, pipe))
}

/// [`spawn`] with the helper's arguments from `args_of(pipe name)`.
fn start(user: &str, conn_id: i32, args_of: impl FnOnce(&str) -> String) -> ResultType<(Helper, NamedPipeServer)> {
    let token = match crate::headless::windows::terminal_token(user).map_err(|e| anyhow!(e))? {
        Some(token) => token,
        None => own_primary_token()?,
    };
    struct Token(Handle);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
    let token = Token(token);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(r"\\.\pipe\neodesk_files_{}_{}_{}", std::process::id(), conn_id, nonce);
    let handle = terminal_helper::create_duplex_named_pipe_server(&name, UserToken::new(token.0 as usize))
        .map_err(|e| anyhow!("no pipe for the file helper: {e}"))?;
    let server = unsafe { NamedPipeServer::from_raw_handle(handle.0 as _) }
        .map_err(|e| anyhow!("the file helper's pipe: {e}"))?;
    let info = terminal_helper::launch_with_token(UserToken::new(token.0 as usize), &args_of(&name))
    .map_err(|e| anyhow!("the file helper did not start as {user}: {e}"))?;
    log::info!("NeoDesk Headless: file helper {} runs as {user}", info.pid);
    Ok((Helper { process: info.handle.0 as Handle, pid: info.pid }, server))
}

/// Waits for the helper on its pipe and frames the connection.
pub async fn connected(server: NamedPipeServer) -> ResultType<ConnectionTmpl<NamedPipeServer>> {
    hbb_common::tokio::time::timeout(std::time::Duration::from_secs(10), server.connect())
        .await
        .map_err(|_| anyhow!("the file helper did not connect"))??;
    Ok(ConnectionTmpl::new(server))
}

/// `neodesk --file-helper <conn id> <pipe>`: the helper itself, already
/// running as the shell account. Ends with the connection.
pub fn run(args: &[String]) {
    let conn_id = super::conn_id_of(args);
    let Some(pipe) = args.get(1).cloned() else {
        log::error!("file helper: no pipe");
        return;
    };
    super::block_on(async move {
        let client = ClientOptions::new().open(&pipe)?;
        super::serve(ConnectionTmpl::new(client), conn_id).await
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{self, Data};
    use hbb_common::{message_proto::Message, protobuf::Message as _, tokio};
    use std::path::Path;

    /// The folder the probe works in, the same for the test and the helper
    /// it starts as the account.
    const PROBE: &str = r"C:\nd-file-helper-probe";
    /// The test that is the helper in the test binary started as the account.
    const HELPER_TEST: &str = "server::file_helper::windows::tests::probe_helper";
    /// TOKEN_QUERY
    const TOKEN_QUERY: u32 = 0x0008;

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    }

    fn icacls(args: &[&str]) {
        let out = std::process::Command::new("icacls").args(args).output().expect("icacls");
        assert!(out.status.success(), "icacls {args:?}: {}", String::from_utf8_lossy(&out.stdout));
    }

    fn own_account() -> String {
        let mut token: Handle = 0;
        assert_ne!(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }, 0);
        let name = crate::headless::windows::token_user_name(token).unwrap_or_default();
        unsafe { CloseHandle(token) };
        name
    }

    /// The helper's side of a_helper_has_the_rights_of_its_account_only: in
    /// the test binary that test starts with the account's token, it serves
    /// files on the pipe the test named, as `neodesk --file-helper` does.
    /// Anywhere else (no probe, or SYSTEM's own run) it does nothing.
    #[test]
    fn probe_helper() {
        if crate::headless::windows::is_system_name(&own_account()) {
            return;
        }
        let Ok(pipe) = std::fs::read_to_string(Path::new(PROBE).join("pipe.txt")) else {
            return;
        };
        run(&["7".to_owned(), pipe.trim().to_owned()]);
    }

    async fn ask(conn: &mut ConnectionTmpl<NamedPipeServer>, fs: ipc::FS) -> Message {
        conn.send(&Data::FS(fs)).await.expect("send");
        loop {
            let next = tokio::time::timeout(std::time::Duration::from_secs(10), conn.next())
                .await
                .expect("the helper answers");
            match next.expect("read") {
                Some(Data::RawMessage(bytes)) => {
                    let mut msg = Message::new();
                    msg.merge_from_bytes(&bytes).expect("a message");
                    return msg;
                }
                Some(_) => {}
                None => panic!("the helper ended"),
            }
        }
    }

    /// The helper runs as the account and has its rights only: as SYSTEM,
    /// start it as NEODESK_TEST_S4U_USER (a local account that is no
    /// administrator) on its pipe, and check that it lists a folder the
    /// account may read and creates a folder where the account may write,
    /// but can't list or write into a folder only SYSTEM and the
    /// administrators may open. The client's CI runs it as SYSTEM; elsewhere
    /// it says so and passes.
    #[test]
    fn a_helper_has_the_rights_of_its_account_only() {
        let Ok(user) = std::env::var("NEODESK_TEST_S4U_USER") else {
            eprintln!("skipped: set NEODESK_TEST_S4U_USER and run as SYSTEM");
            return;
        };
        let probe = Path::new(PROBE);
        let secret = probe.join("secret");
        let _ = std::fs::remove_dir_all(probe);
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(probe.join("open.txt"), "hello").unwrap();
        std::fs::write(secret.join("secret.txt"), "secret").unwrap();
        icacls(&[PROBE, "/grant", &format!("{user}:(OI)(CI)M")]);
        icacls(&[
            &secret.to_string_lossy(),
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
        ]);

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (helper, server) = start(&user, 7, |pipe| {
                std::fs::write(probe.join("pipe.txt"), pipe).unwrap();
                format!("{HELPER_TEST} --exact --test-threads 1")
            })
            .expect("the helper starts as the account");

            let mut token: Handle = 0;
            assert_ne!(unsafe { OpenProcessToken(helper.process, TOKEN_QUERY, &mut token) }, 0);
            let account = crate::headless::windows::token_user_name(token).expect("the helper's account");
            unsafe { CloseHandle(token) };
            assert!(account.to_lowercase().ends_with(&format!("\\{}", user.to_lowercase())), "{account}");

            let mut conn = connected(server).await.expect("the helper connects");
            let open = ask(&mut conn, ipc::FS::ReadDir { dir: PROBE.to_owned(), include_hidden: false, or_home: false }).await;
            let names: Vec<_> = open.file_response().dir().entries.iter().map(|e| e.name.clone()).collect();
            assert!(names.contains(&"open.txt".to_owned()), "{names:?} {open:?}");

            let made = probe.join("made");
            let done = ask(&mut conn, ipc::FS::CreateDir { path: made.to_string_lossy().into_owned(), id: 2 }).await;
            assert!(made.is_dir(), "{done:?}");

            let refused = ask(
                &mut conn,
                ipc::FS::ReadDir { dir: secret.to_string_lossy().into_owned(), include_hidden: false, or_home: false },
            )
            .await;
            assert!(!refused.file_response().error().error.is_empty(), "{refused:?}");

            let inside = secret.join("new");
            let refused = ask(&mut conn, ipc::FS::CreateDir { path: inside.to_string_lossy().into_owned(), id: 3 }).await;
            assert_eq!(refused.file_response().error().id, 3, "{refused:?}");
            assert!(!inside.exists());
            drop(conn);
            drop(helper);
        });
        let _ = std::fs::remove_dir_all(probe);
    }

    /// The service starts the server process in the console's session, and
    /// the helpers start from there: the test above once more, run the way
    /// the service runs the server.
    #[test]
    fn a_helper_starts_from_the_console_session() {
        if std::env::var_os("NEODESK_TEST_S4U_USER").is_none() {
            eprintln!("skipped: set NEODESK_TEST_S4U_USER and run as SYSTEM");
            return;
        }
        let session = crate::platform::windows::get_current_session_id(false);
        assert!(session != 0 && session != u32::MAX, "the console has no session: {session}");
        let exe = std::env::current_exe().unwrap();
        let test = "server::file_helper::windows::tests::a_helper_has_the_rights_of_its_account_only";
        let cmd = format!("\"{}\" {test} --exact --test-threads 1", exe.display());
        let process = crate::platform::windows::launch_privileged_process(session, &cmd).unwrap() as Handle;
        assert_ne!(process, 0, "the test did not start in session {session}");
        let mut code = 0u32;
        let ended = unsafe {
            let ended = WaitForSingleObject(process, 60_000) == 0;
            GetExitCodeProcess(process, &mut code);
            CloseHandle(process);
            ended
        };
        assert!(ended && code == 0, "in session {session}: ended {ended}, exit code {code:#x}");
    }
}
