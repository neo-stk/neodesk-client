//! NeoDesk Headless: file sessions in a helper process that runs as the
//! device's shell account (A283).
//!
//! The service runs as root (SYSTEM on Windows), so a file session handled
//! in it would read and write with every right whatever account the shell
//! runs as. Instead the connection starts `neodesk --file-helper <conn id>`
//! as the shell account from the start: on Linux its supplementary groups,
//! gid and uid are set in the child before it runs (file_helper/unix.rs),
//! on Windows it is created with the account's S4U token
//! (file_helper/windows.rs). No path is ever opened, checked or followed
//! with the service's rights. The helper does what the connection manager
//! does for a desktop session's files ([`crate::ui_cm_interface`]'s file
//! handler: listings, reads, writes, removes, renames), and talks to the
//! connection over a socket pair (Linux) or a named pipe only that account
//! may open (Windows), in the manager's own IPC framing. A helper that
//! can't start as the account refuses the session; nothing falls back to
//! the service's account.

use std::time::Duration;

use hbb_common::{
    bail, fs, log,
    tokio::{
        self,
        io::{AsyncRead, AsyncWrite},
        sync::mpsc,
    },
    ResultType,
};

use crate::ipc::{self, ConnectionTmpl, Data};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod socket;
#[cfg(target_os = "macos")]
pub use socket::start;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use socket::run;
#[cfg(target_os = "linux")]
mod unix;
#[cfg(target_os = "linux")]
pub use unix::spawn;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{connected, run, spawn, Helper};

/// The argument that runs the helper.
pub const ARG: &str = "--file-helper";

/// Passes the connection's file messages to the helper and the helper's
/// answers back, as `start_ipc` does with the connection manager. Other
/// messages for the manager are dropped: there is none.
pub async fn bridge<T>(
    mut stream: ConnectionTmpl<T>,
    mut rx_to_cm: mpsc::UnboundedReceiver<Data>,
    tx_from_cm: mpsc::UnboundedSender<Data>,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            res = stream.next() => match res? {
                Some(Data::FileBlockFromCM { id, file_num, data: _, compressed, conn_id }) => {
                    let data = stream.next_raw().await?;
                    tx_from_cm.send(Data::FileBlockFromCM { id, file_num, data: data.into(), compressed, conn_id })?;
                }
                Some(data) if is_file_answer(&data) => tx_from_cm.send(data)?,
                // The connection takes what comes here as the connection
                // manager's word, which lets callers in and out. The helper
                // runs as the session's account and only has files to tell of
                Some(_) => log::warn!("The file helper said something that is no answer about files"),
                None => bail!("the file helper ended"),
            },
            res = rx_to_cm.recv() => match res {
                Some(Data::FS(ipc::FS::WriteBlock { id, file_num, data, compressed })) => {
                    stream.send(&Data::FS(ipc::FS::WriteBlock { id, file_num, data: bytes::Bytes::new(), compressed })).await?;
                    stream.send_raw(data).await?;
                }
                Some(data @ Data::FS(_)) => stream.send(&data).await?,
                Some(_) => {}
                None => return Ok(()),
            },
        }
    }
}

/// Whether the helper may say that to the connection: what its file handler
/// answers with, and messages to the caller only when they are about files.
fn is_file_answer(data: &Data) -> bool {
    use hbb_common::{
        message_proto::{file_action, message, Message},
        protobuf::Message as _,
    };
    match data {
        Data::ReadJobInitResult { .. }
        | Data::FileReadDone { .. }
        | Data::FileReadError { .. }
        | Data::FileReadSkipped { .. }
        | Data::FileDigestFromCM { .. }
        | Data::AllFilesResult { .. }
        | Data::DeviceAuditWriteJob { .. } => true,
        Data::RawMessage(bytes) => match Message::parse_from_bytes(bytes).ok().and_then(|msg| msg.union) {
            Some(message::Union::FileResponse(_)) => true,
            Some(message::Union::FileAction(action)) => {
                matches!(action.union, Some(file_action::Union::SendConfirm(_)))
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn the_helper_only_tells_of_files() {
    use hbb_common::{
        message_proto::{ChatMessage, FileTransferSendConfirmRequest, Message, Misc},
        protobuf::Message as _,
    };
    let raw = |msg: Message| Data::RawMessage(msg.write_to_bytes().unwrap());
    assert!(is_file_answer(&raw(fs::new_error(1, "no", 0))));
    assert!(is_file_answer(&raw(fs::new_done(1, 0))));
    assert!(is_file_answer(&raw(fs::new_send_confirm(FileTransferSendConfirmRequest::default()))));
    assert!(is_file_answer(&Data::FileReadDone { id: 1, file_num: 0, conn_id: 1 }));
    let mut misc = Misc::new();
    misc.set_chat_message(ChatMessage { text: "hello".to_owned(), ..Default::default() });
    let mut chat = Message::new();
    chat.set_misc(misc);
    assert!(!is_file_answer(&raw(chat)) && !is_file_answer(&Data::RawMessage(vec![0xff; 4])));
    let word = |name: &str| Data::SwitchPermission { name: name.to_owned(), enabled: true };
    assert!(!is_file_answer(&Data::Authorize) && !is_file_answer(&Data::Close) && !is_file_answer(&word("file")));
    assert!(!is_file_answer(&Data::VoiceCallResponse(true)));
}

/// The helper itself on its end of the connection: runs the connection
/// manager's file handler until the connection ends.
async fn serve<T>(mut stream: ConnectionTmpl<T>, conn_id: i32) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Data>();
    let mut write_jobs: Vec<fs::TransferJob> = Vec::new();
    let mut read_jobs: Vec<fs::TransferJob> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    loop {
        tokio::select! {
            res = stream.next() => match res? {
                Some(Data::FS(mut fs)) => {
                    if let ipc::FS::WriteBlock { id, file_num, data: _, compressed } = fs {
                        let data = stream.next_raw().await?;
                        fs = ipc::FS::WriteBlock { id, file_num, data: data.into(), compressed };
                    }
                    crate::ui_cm_interface::handle_fs(fs, &mut write_jobs, &mut read_jobs, &tx, None, conn_id).await;
                }
                Some(_) => {}
                None => return Ok(()),
            },
            Some(data) = rx.recv() => {
                if let Data::FileBlockFromCM { id, file_num, data, compressed, conn_id } = data {
                    stream.send(&Data::FileBlockFromCM { id, file_num, data: bytes::Bytes::new(), compressed, conn_id }).await?;
                    stream.send_raw(data).await?;
                } else {
                    stream.send(&data).await?;
                }
            }
            _ = tick.tick(), if !read_jobs.is_empty() => {
                crate::ui_cm_interface::handle_read_jobs_tick(&mut read_jobs, &tx, conn_id).await;
            }
        }
    }
}

/// The connection id of `--file-helper <conn id> ...`; 0 when missing.
fn conn_id_of(args: &[String]) -> i32 {
    args.first().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0)
}

/// Runs `future` on a runtime of its own, as the helper's main.
fn block_on<F: std::future::Future<Output = ResultType<()>>>(future: F) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            log::error!("file helper: no runtime: {e}");
            return;
        }
    };
    if let Err(e) = rt.block_on(future) {
        log::info!("file helper ends: {e}");
    }
}
