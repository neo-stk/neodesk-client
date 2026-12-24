//! The socket pair between a connection and its file helper on Linux and
//! macOS: the helper has its end as standard input.

use std::{
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::net::UnixStream as StdUnixStream,
    },
    process::{Child, Command, Stdio},
};

use hbb_common::{tokio::net::UnixStream, ResultType};

use crate::ipc::ConnectionTmpl;

/// Starts `cmd` with one end as its standard input; the other end, framed as
/// an IPC connection, comes back.
pub fn start(mut cmd: Command) -> ResultType<(Child, ConnectionTmpl<UnixStream>)> {
    let (ours, theirs) = StdUnixStream::pair()?;
    let child = cmd
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    ours.set_nonblocking(true)?;
    Ok((child, ConnectionTmpl::new(UnixStream::from_std(ours)?)))
}

/// `neodesk --file-helper <conn id>`: the helper itself, on the socket it
/// got as standard input. Ends with the connection.
pub fn run(args: &[String]) {
    let conn_id = super::conn_id_of(args);
    super::block_on(async move {
        // Standard input is our end of the socket pair
        let std_stream = unsafe { StdUnixStream::from_raw_fd(0) };
        std_stream.set_nonblocking(true)?;
        let stream = ConnectionTmpl::new(UnixStream::from_std(std_stream)?);
        super::serve(stream, conn_id).await
    });
}
