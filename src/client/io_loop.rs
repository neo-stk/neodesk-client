#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard, ClipboardSide};
#[cfg(not(any(target_os = "ios")))]
use crate::{audio_service, clipboard::CLIPBOARD_INTERVAL, ConnInner, CLIENT_SERVER};
use crate::{
    client::{
        self, new_voice_call_request,
        skipped_files::{self, SkippedFiles},
        transfer_resume::{self, Resumes},
        Client, Data, Interface, MediaData, MediaSender, QualityStatus, MILLI1, SEC30,
    },
    common::get_default_sound_input,
    ui_session_interface::{InvokeUiSession, Session},
};

// Empirical no-data window before exposing the restart reconnect state to the UI.
// Restart msgbox text is kept as a legacy UI fallback; Flutter handles the type as a control event.
const RESTART_REMOTE_DEVICE_NO_DATA_TIMEOUT: Duration = Duration::from_secs(5);
const KCP_CLOSE_REASON_FLUSH_DELAY: Duration = Duration::from_millis(30);
/// Over UDP nothing tells that the peer is gone: its computer restarted, the
/// app ended or the line broke. After this long without an answer the session
/// connects again.
const KCP_PEER_SILENCE_LIMIT: Duration = Duration::from_secs(8);
/// How long the last message to such a peer may take. It may still arrive when
/// only one direction broke.
const KCP_CLOSE_REASON_GONE_DEADLINE: Duration = Duration::from_millis(500);
#[cfg(feature = "unix-file-copy-paste")]
use crate::{clipboard::try_empty_clipboard_files, clipboard_file::unix_file_clip};
#[cfg(any(
    target_os = "windows",
    all(target_os = "macos", feature = "unix-file-copy-paste")
))]
use clipboard::ContextSend;
use crossbeam_queue::ArrayQueue;
#[cfg(not(target_os = "ios"))]
use hbb_common::tokio::sync::mpsc::error::TryRecvError;
use hbb_common::{
    allow_err,
    config::{self, LocalConfig, PeerConfig, TransferSerde},
    fs::{
        self, can_enable_overwrite_detection, get_job, get_string, new_send_confirm,
        DigestCheckResult, RemoveJobMeta,
    },
    get_time, log,
    message_proto::{permission_info::Permission, *},
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    timeout,
    tokio::{
        self,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    Stream,
};
#[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
use hbb_common::{tokio::sync::Mutex as TokioMutex, ResultType};
use scrap::CodecFormat;
use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    num::NonZeroI64,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    },
};

pub struct Remote<T: InvokeUiSession> {
    handler: Session<T>,
    audio_sender: MediaSender,
    receiver: mpsc::UnboundedReceiver<Data>,
    sender: mpsc::UnboundedSender<Data>,
    // Stop sending local audio to remote client.
    stop_voice_call_sender: Option<std::sync::mpsc::Sender<()>>,
    voice_call_request_timestamp: Option<NonZeroI64>,
    read_jobs: Vec<fs::TransferJob>,
    write_jobs: Vec<fs::TransferJob>,
    // Data protection (#1464): the (job id, file index) of files a download into
    // this computer is blocked from writing by this computer's own rules — the
    // remote may be someone else's and enforce nothing. Their blocks are skipped
    // and dropped, so nothing of them is written here.
    dlp_blocked_write: HashSet<(i32, i32)>,
    remove_jobs: HashMap<i32, RemoveJob>,
    skipped_files: SkippedFiles,
    resumes: Resumes,
    /// The device goes on past a file of an upload that is left out
    device_goes_on: bool,
    timer: crate::RustDeskInterval,
    last_update_jobs_status: (Instant, HashMap<i32, u64>),
    is_connected: bool,
    first_frame: bool,
    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    client_conn_id: i32, // used for file clipboard
    data_count: Arc<AtomicUsize>,
    video_format: CodecFormat,
    elevation_requested: bool,
    peer_info: ParsedPeerInfo,
    video_threads: HashMap<usize, VideoThread>,
    chroma: Arc<RwLock<Option<Chroma>>>,
    record_attempt: Option<uuid::Uuid>,
    failed_recordings: Vec<usize>,
    sent_close_reason: bool,
}

#[derive(Default)]
struct ParsedPeerInfo {
    platform: String,
    is_installed: bool,
    idd_impl: String,
    support_view_camera: bool,
    support_terminal: bool,
}

impl ParsedPeerInfo {
    fn is_support_virtual_display(&self) -> bool {
        self.is_installed
            && self.platform == "Windows"
            && (self.idd_impl == "rustdesk_idd" || self.idd_impl == "amyuni_idd")
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub fn new(
        handler: Session<T>,
        receiver: mpsc::UnboundedReceiver<Data>,
        sender: mpsc::UnboundedSender<Data>,
    ) -> Self {
        Self {
            handler,
            audio_sender: crate::client::start_audio_thread(),
            receiver,
            sender,
            read_jobs: Vec::new(),
            write_jobs: Vec::new(),
            dlp_blocked_write: HashSet::new(),
            remove_jobs: Default::default(),
            skipped_files: Default::default(),
            resumes: Default::default(),
            device_goes_on: false,
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            last_update_jobs_status: (Instant::now(), Default::default()),
            is_connected: false,
            first_frame: false,
            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
            client_conn_id: 0,
            data_count: Arc::new(AtomicUsize::new(0)),
            video_format: CodecFormat::Unknown,
            stop_voice_call_sender: None,
            voice_call_request_timestamp: None,
            elevation_requested: false,
            peer_info: Default::default(),
            video_threads: Default::default(),
            chroma: Default::default(),
            record_attempt: None,
            failed_recordings: Vec::new(),
            sent_close_reason: false,
        }
    }

    pub async fn io_loop(&mut self, key: &str, token: &str, round: u32) {
        // A reconnect reuses the session, and desktop hosts announce keyboard permission only
        // when it is off: a revoke from the previous connection must not outlive it.
        *self.handler.server_keyboard_enabled.write().unwrap() = true;
        #[cfg(target_os = "windows")]
        let _file_clip_context_holder = {
            // `is_port_forward()` will not reach here, but we still check it for clarity.
            if self.handler.is_default() {
                // It is ok to call this function multiple times.
                ContextSend::enable(true);
                Some(crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(|| {
                        // No need to call `enable(false)` for sciter version, because each client of sciter version is a new process.
                        // It's better to check if the peers are windows(support file copy&paste), but it's not necessary.
                        #[cfg(feature = "flutter")]
                        if !crate::flutter::sessions::has_sessions_running(ConnType::DEFAULT_CONN) {
                            ContextSend::enable(false);
                        };
                    }),
                })
            } else {
                None
            }
        };

        let mut received = false;
        let conn_type = if self.handler.is_file_transfer() {
            ConnType::FILE_TRANSFER
        } else if self.handler.is_view_camera() {
            ConnType::VIEW_CAMERA
        } else if self.handler.is_terminal() {
            ConnType::TERMINAL
        } else {
            ConnType::default()
        };

        match Client::start(
            &self.handler.get_id(),
            key,
            token,
            conn_type,
            self.handler.clone(),
        )
        .await
        {
            Ok(((mut peer, direct, pk, kcp, stream_type), (feedback, rendezvous_server))) => {
                self.handler
                    .connection_round_state
                    .lock()
                    .unwrap()
                    .set_connected();
                let is_secured = peer.is_secured();
                self.handler
                    .set_connection_type(is_secured, direct, stream_type); // flutter -> connection_ready
                // Also for direct IP access, which is never encrypted: the operator decides
                // knowing it (neodeskapp/neodesk#786)
                if !is_secured
                    && !client::confirm_insecure_connection(&self.handler, &mut self.receiver).await
                {
                    self.send_close_reason(&mut peer, "").await;
                    if kcp.is_some() {
                        tokio::time::sleep(KCP_CLOSE_REASON_FLUSH_DELAY).await;
                    }
                    self.handle_disconnected(round);
                    return;
                }
                self.handler.update_direct(Some(direct));
                if conn_type == ConnType::DEFAULT_CONN || conn_type == ConnType::VIEW_CAMERA {
                    self.handler
                        .set_fingerprint(crate::common::pk_to_fingerprint(
                            pk.identity.clone().unwrap_or_default(),
                        ));
                }
                // Keep this session's handshake and the device's identity key, so
                // the login request can prove a trusted device (trusted_device.rs)
                self.handler.lc.write().unwrap().nd_peer_keys = pk;

                // just build for now
                #[cfg(not(any(target_os = "windows", feature = "unix-file-copy-paste")))]
                let (_tx_holder, mut rx_clip_client) = mpsc::unbounded_channel::<i32>();

                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let (_tx_holder, rx) = mpsc::unbounded_channel();
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client_holder = (Arc::new(TokioMutex::new(rx)), None);
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                {
                    if self.handler.is_default() {
                        (self.client_conn_id, rx_clip_client_holder.0) =
                            clipboard::get_rx_cliprdr_client(&self.handler.get_id());
                        log::debug!("get cliprdr client for conn_id {}", self.client_conn_id);
                        let client_conn_id = self.client_conn_id;
                        rx_clip_client_holder.1 = Some(crate::SimpleCallOnReturn {
                            b: true,
                            f: Box::new(move || {
                                clipboard::remove_channel_by_conn_id(client_conn_id);
                            }),
                        });
                    };
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client = rx_clip_client_holder.0.lock().await;

                let mut status_timer =
                    crate::rustdesk_interval(time::interval(Duration::new(1, 0)));
                let mut fps_instant = Instant::now();

                let _keep_it = client::hc_connection(feedback, rendezvous_server, token).await;
                let mut last_recv_time = Instant::now();
                let mut peer_gone = false;

                loop {
                    tokio::select! {
                        res = peer.next() => {
                            if let Some(res) = res {
                                match res {
                                    Err(err) => {
                                        self.handler.on_establish_connection_error(err.to_string());
                                        break;
                                    }
                                    Ok(ref bytes) => {
                                        last_recv_time = Instant::now();
                                        if !received {
                                            received = true;
                                            self.handler.update_received(true);
                                        }
                                        self.data_count.fetch_add(bytes.len(), Ordering::Relaxed);
                                        if !self.handle_msg_from_peer(bytes, &mut peer).await {
                                            break
                                        }
                                    }
                                }
                            } else {
                                if self.handler.is_restarting_remote_device() {
                                    log::info!("Restart remote device");
                                    self.handler.msgbox("restarting", "Restarting remote device", "Connection in progress. Please wait.", "");
                                } else {
                                    log::info!("Reset by the peer");
                                    self.handler.msgbox("error", "Connection Error", "Reset by the peer", "");
                                }
                                break;
                            }
                        }
                        d = self.receiver.recv() => {
                            if let Some(d) = d {
                                if !self.handle_msg_from_ui(d, &mut peer).await {
                                    break;
                                }
                            }
                        }
                        _msg = rx_clip_client.recv() => {
                            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                            self.handle_local_clipboard_msg(&mut peer, _msg).await;
                        }
                        _ = self.timer.tick() => {
                            if last_recv_time.elapsed() >= SEC30 {
                                self.handler.msgbox("error", "Connection Error", "Timeout", "");
                                break;
                            }
                            if !self.read_jobs.is_empty() {
                                if let Err(err) = self.tick_read_jobs(&mut peer).await {
                                    self.handler.msgbox("error", "Connection Error", &err.to_string(), "");
                                    break;
                                }
                            } else {
                                self.timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                            }
                        }
                        _ = status_timer.tick() => {
                            if self.handler.is_restarting_remote_device()
                                && last_recv_time.elapsed() >= RESTART_REMOTE_DEVICE_NO_DATA_TIMEOUT
                            {
                                self.handler.msgbox("restarting-show", "Restarting remote device", "Connection in progress. Please wait.", "");
                                break;
                            }
                            peer_gone = kcp
                                .as_ref()
                                .and_then(|kcp| kcp.silent_for())
                                .is_some_and(|silent| silent >= KCP_PEER_SILENCE_LIMIT);
                            if peer_gone {
                                log::info!("The peer stopped answering, connecting again");
                                self.handler.msgbox("restarting-show", "Connecting...", "Connection in progress. Please wait.", "");
                                break;
                            }
                            let elapsed = fps_instant.elapsed().as_millis();
                            if elapsed < 1000 {
                                continue;
                            }
                            fps_instant = Instant::now();
                            let bytes = self.data_count.swap(0, Ordering::Relaxed) as u64;
                            let speed_bps = bytes * 8 * 1000 / elapsed as u64;

                            let fps = self.video_threads.iter().map(|(k, v)| {
                                // Correcting the inaccuracy of status_timer
                                (k.clone(), (*v.frame_count.read().unwrap() as i32) * 1000 / elapsed as i32)
                            }).collect::<HashMap<usize, i32>>();
                            self.video_threads.iter().for_each(|(_, v)| {
                                *v.frame_count.write().unwrap() = 0;
                            });
                            self.fps_control(direct, fps.clone());
                            let chroma = self.chroma.read().unwrap().clone();
                            let chroma = match chroma {
                                Some(Chroma::I444) => "4:4:4",
                                Some(Chroma::I420) => "4:2:0",
                                None => "-",
                            };
                            let chroma = Some(chroma.to_string());
                            let codec_format = if self.video_format == CodecFormat::Unknown {
                                None
                            } else {
                                Some(self.video_format.clone())
                            };
                            self.handler.update_quality_status(QualityStatus {
                                speed_bps: Some(speed_bps),
                                fps,
                                chroma,
                                codec_format,
                                ..Default::default()
                            });
                        }
                    }
                }
                log::debug!("Exit io_loop of id={}", self.handler.get_id());
                // Stop client audio server.
                if let Some(s) = self.stop_voice_call_sender.take() {
                    s.send(()).ok();
                }
                if kcp.is_some() {
                    if peer_gone {
                        peer.set_send_timeout(KCP_CLOSE_REASON_GONE_DEADLINE.as_millis() as u64);
                    }
                    // Send the close reason if it hasn't been sent yet, as KCP cannot detect the socket close event.
                    self.send_close_reason(&mut peer, "kcp").await;
                    // KCP does not send messages immediately, so wait to ensure the last message is sent.
                    // 1ms works in my test, but 30ms is more reliable.
                    tokio::time::sleep(KCP_CLOSE_REASON_FLUSH_DELAY).await;
                }
            }
            Err(err) => {
                self.handler.on_establish_connection_error(err.to_string());
            }
        }
        self.handle_disconnected(round);
    }

    fn handle_disconnected(&self, round: u32) {
        // set_disconnected_ok is used to check if new connection round is started.
        let _set_disconnected_ok = self
            .handler
            .connection_round_state
            .lock()
            .unwrap()
            .set_disconnected(round);

        #[cfg(not(target_os = "ios"))]
        if self.handler.is_default() && _set_disconnected_ok {
            Client::try_stop_clipboard();
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if self.handler.is_default() && _set_disconnected_ok {
            // Linux client cleanup runs synchronously in try_stop_clipboard() before FUSE is
            // unmounted. Keep this async path for other file-clipboard platforms.
            crate::clipboard::try_empty_clipboard_files(ClipboardSide::Client, self.client_conn_id);
        }
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_local_clipboard_msg(
        &self,
        peer: &mut Stream,
        msg: Option<clipboard::ClipboardFile>,
    ) {
        match msg {
            Some(clip) => match clip {
                clipboard::ClipboardFile::NotifyCallback {
                    r#type,
                    title,
                    text,
                } => {
                    let text = crate::clipboard_notice::localized(&text);
                    self.handler.msgbox(&r#type, &title, &text, "");
                }
                _ => {
                    let is_stopping_allowed = clip.is_stopping_allowed();
                    let server_file_transfer_enabled =
                        *self.handler.server_file_transfer_enabled.read().unwrap();
                    let file_transfer_enabled =
                        self.handler.lc.read().unwrap().enable_file_copy_paste.v;
                    let view_only = self.handler.lc.read().unwrap().view_only.v;
                    let stop = is_stopping_allowed
                        && (view_only
                            || !self.is_connected
                            || !(server_file_transfer_enabled && file_transfer_enabled));
                    log::debug!(
                        "Process clipboard message from system, view_only: {}, stop: {}, is_stopping_allowed: {}, server_file_transfer_enabled: {}, file_transfer_enabled: {}",
                        view_only, stop, is_stopping_allowed, server_file_transfer_enabled, file_transfer_enabled
                    );
                    if stop {
                        #[cfg(target_os = "windows")]
                        {
                            ContextSend::set_is_stopped();
                        }
                    } else {
                        #[cfg(target_os = "windows")]
                        if let Err(e) = ContextSend::make_sure_enabled() {
                            log::error!("failed to restart clipboard context: {}", e);
                            // to-do: Show msgbox with "Don't show again" option
                        };
                        log::debug!("Send system clipboard message to remote");
                        #[cfg(target_os = "windows")]
                        let clip = crate::clipboard_file::clear_file_size_flags_for_old_peer(
                            clip,
                            self.handler.lc.read().unwrap().version,
                        );
                        let msg = crate::clipboard_file::clip_2_msg(clip);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            },
            None => {
                // unreachable!()
            }
        }
    }

    fn handle_job_status(&mut self, id: i32, file_num: i32, err: Option<String>) {
        if let Some(job) = self.remove_jobs.get_mut(&id) {
            if job.no_confirm {
                let file_num = (file_num + 1) as usize;
                if file_num < job.files.len() {
                    let path = format!("{}{}{}", job.path, job.sep, job.files[file_num].name);
                    self.sender
                        .send(Data::RemoveFile((id, path, file_num as i32, job.is_remote)))
                        .ok();
                    let elapsed = job.last_update_job_status.elapsed().as_millis() as i32;
                    if elapsed >= 1000 {
                        job.last_update_job_status = Instant::now();
                    } else {
                        return;
                    }
                } else {
                    self.remove_jobs.remove(&id);
                }
            }
        }
        if let Some(err) = err {
            self.handler.job_error(id, err, file_num);
        } else {
            self.handler.job_done(id, file_num);
        }
    }

    fn stop_voice_call(&mut self) {
        let voice_call_sender = std::mem::replace(&mut self.stop_voice_call_sender, None);
        if let Some(stopper) = voice_call_sender {
            let _ = stopper.send(());
        }
    }

    // Start a voice call recorder, records audio and send to remote
    fn start_voice_call(&mut self) -> Option<std::sync::mpsc::Sender<()>> {
        if self.handler.is_file_transfer()
            || self.handler.is_port_forward()
            || self.handler.is_terminal()
        {
            return None;
        }
        // iOS does not have this server.
        #[cfg(not(any(target_os = "ios")))]
        {
            // NOTE:
            // The client server and --server both use the same sound input device.
            // It's better to distinguish the server side and client side.
            // But it' not necessary for now, because it's not a common case.
            // And it is immediately known when the input device is changed.
            crate::audio_service::set_voice_call_input_device(get_default_sound_input(), false);
            // Create a channel to receive error or closed message
            let (tx, rx) = std::sync::mpsc::channel();
            let (tx_audio_data, mut rx_audio_data) =
                hbb_common::tokio::sync::mpsc::unbounded_channel();
            // Create a stand-alone inner, add subscribe to audio service
            let conn_id = CLIENT_SERVER.write().unwrap().get_new_id();
            let client_conn_inner = ConnInner::new(conn_id.clone(), Some(tx_audio_data), None);
            // now we subscribe
            CLIENT_SERVER.write().unwrap().subscribe(
                audio_service::NAME,
                client_conn_inner.clone(),
                true,
            );
            let tx_audio = self.sender.clone();
            std::thread::spawn(move || {
                loop {
                    // check if client is closed
                    match rx.try_recv() {
                        Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            log::debug!("Exit voice call audio service of client");
                            // unsubscribe
                            CLIENT_SERVER.write().unwrap().subscribe(
                                audio_service::NAME,
                                client_conn_inner,
                                false,
                            );
                            crate::audio_service::set_voice_call_input_device(None, true);
                            break;
                        }
                        _ => {}
                    }
                    match rx_audio_data.try_recv() {
                        Ok((_instant, msg)) => match &msg.union {
                            Some(message::Union::AudioFrame(frame)) => {
                                let mut msg = Message::new();
                                msg.set_audio_frame(frame.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            Some(message::Union::Misc(misc)) => {
                                let mut msg = Message::new();
                                msg.set_misc(misc.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            _ => {}
                        },
                        Err(err) => {
                            if err == TryRecvError::Empty {
                                // ignore
                            } else {
                                log::debug!("Failed to record local audio channel: {}", err);
                            }
                        }
                    }
                }
            });
            return Some(tx);
        }
        #[cfg(target_os = "ios")]
        {
            None
        }
    }

    async fn send_close_reason(&mut self, peer: &mut Stream, reason: &str) {
        if self.sent_close_reason {
            return;
        }
        let mut misc = Misc::new();
        misc.set_close_reason(reason.to_owned());
        let mut msg = Message::new();
        msg.set_misc(misc);
        allow_err!(peer.send(&msg).await);
        self.sent_close_reason = true;
    }

    async fn handle_msg_from_ui(&mut self, data: Data, peer: &mut Stream) -> bool {
        match data {
            Data::Close => {
                self.send_close_reason(peer, "").await;
                return false;
            }
            Data::Login((os_username, os_password, password, remember)) => {
                self.handler
                    .handle_login_from_ui(os_username, os_password, password, remember, peer)
                    .await;
            }
            #[cfg(all(target_os = "windows", not(feature = "flutter")))]
            Data::ToggleClipboardFile => {
                self.check_clipboard_file_context();
            }
            Data::Message(msg) => {
                // The Flutter clipboard broadcast is process-wide, so a clipboard can reach this
                // round's queue before the round has logged in; it is dropped here, on the round
                // itself.
                #[cfg(feature = "flutter")]
                if !self.is_connected
                    && matches!(
                        msg.union.as_ref(),
                        Some(message::Union::Clipboard(_))
                            | Some(message::Union::MultiClipboards(_))
                    )
                {
                    return true;
                }
                match &msg.union {
                    Some(message::Union::Misc(misc)) => match misc.union {
                        Some(misc::Union::RefreshVideo(_)) => {
                            self.video_threads.iter().for_each(|(_, v)| {
                                *v.discard_queue.write().unwrap() = true;
                            });
                        }
                        Some(misc::Union::RefreshVideoDisplay(display)) => {
                            if let Some(v) = self.video_threads.get_mut(&(display as usize)) {
                                *v.discard_queue.write().unwrap() = true;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
                allow_err!(peer.send(&msg).await);
            }
            Data::SendFiles((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                log::info!("send files, is remote {}", is_remote);
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                if is_remote {
                    log::debug!("New job {}, write to {} from remote {}", id, to, path);
                    let to = match r#type {
                        fs::JobType::Generic => fs::DataSource::FilePath(PathBuf::from(&to)),
                        fs::JobType::Printer => {
                            fs::DataSource::MemoryCursor(std::io::Cursor::new(Vec::new()))
                        }
                    };
                    self.write_jobs.push(fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        to,
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ));
                    let send = fs::new_send(id, r#type, path, file_num, include_hidden);
                    let send = skipped_files::ask(send, self.device_goes_on);
                    allow_err!(peer.send(&send).await);
                } else {
                    match fs::TransferJob::new_read(
                        id,
                        r#type,
                        to.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&path)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(mut job) => {
                            // Data protection (#1464): this computer calls out, so its
                            // own rules judge each real file it is about to send
                            // (outgoing). A blocked file is left out so the rest still
                            // go; if every file is blocked the job never starts. The
                            // person is told, and a nameless event is queued and handed
                            // to the service. Only generic files are judged — a printer
                            // job carries no file to judge by ending.
                            if matches!(r#type, fs::JobType::Generic) {
                                crate::hbbs_http::data_protection::load_kept();
                                let mut dlp_allowed: Vec<FileEntry> = Vec::new();
                                let mut dlp_blocked = 0usize;
                                let mut tally =
                                    crate::hbbs_http::data_protection::Tally::default();
                                for f in job.files() {
                                    // Judge the real file read here (local path joined with the
                                    // entry name), not the bare entry name — a single file's name
                                    // is in `path`, a folder entry's is relative (#1464).
                                    let judged = crate::dataprotection::final_path(&path, &f.name);
                                    match crate::dataprotection::gate_hit(
                                        crate::dataprotection::GateSite::OutgoingCall,
                                        &judged,
                                        crate::dataprotection::Direction::Outgoing,
                                    ) {
                                        Some(hit)
                                            if matches!(
                                                hit.action,
                                                crate::dataprotection::decision::Action::Block
                                            ) =>
                                        {
                                            dlp_blocked += 1;
                                            self.skipped_files.keep_back(id, &f.name);
                                            tally.add(hit, &judged);
                                        }
                                        Some(hit) => {
                                            // Logged, not blocked: the file still goes.
                                            dlp_allowed.push(f.clone());
                                            tally.add(hit, &judged);
                                        }
                                        None => dlp_allowed.push(f.clone()),
                                    }
                                }
                                // One event for the whole transfer (#1464).
                                tally.report("outgoing");
                                if !tally.is_empty() {
                                    tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                                }
                                // Every file blocked (a single file, or a whole folder):
                                // the job never starts. An empty folder blocked nothing,
                                // so it is not treated as blocked and goes on.
                                if crate::dataprotection::blocks_the_whole_job(
                                    dlp_allowed.len() + dlp_blocked,
                                    dlp_blocked,
                                ) {
                                    self.skipped_files.forget(id);
                                    self.handle_job_status(
                                        id,
                                        -1,
                                        Some(crate::dataprotection::BLOCKED_MESSAGE.to_string()),
                                    );
                                    return true;
                                }
                                if dlp_blocked > 0 {
                                    let _ = job.set_files(dlp_allowed);
                                }
                            }
                            log::debug!(
                                "New job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            #[cfg(not(windows))]
                            let files = job.files().clone();
                            #[cfg(windows)]
                            let mut files = job.files().clone();
                            #[cfg(windows)]
                            if self.handler.peer_platform() != "Windows" {
                                // peer is not windows, need transform \ to /
                                fs::transform_windows_path(&mut files);
                            }
                            let total_size = job.total_size();
                            self.read_jobs.push(job);
                            self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                            allow_err!(
                                peer.send(&fs::new_receive(id, to, file_num, files, total_size))
                                    .await
                            );
                        }
                    }
                }
            }
            Data::RestoreJobs(saved) => self.resumes.load(&saved),
            Data::AddJob((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                if is_remote {
                    log::debug!(
                        "new write waiting job {}, write to {} from remote {}",
                        id,
                        to,
                        path
                    );
                    let mut job = fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&to)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    );
                    self.resumes.restore(&mut job);
                    job.is_last_job = true;
                    self.write_jobs.push(job);
                } else {
                    match fs::TransferJob::new_read(
                        id,
                        r#type,
                        to.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&path)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(mut job) => {
                            if !self.resumes.restore(&mut job) {
                                self.handle_job_status(
                                    id,
                                    -1,
                                    Some(transfer_resume::changed_folder()),
                                );
                                return true;
                            }
                            log::debug!(
                                "new read waiting job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            job.is_last_job = true;
                            self.read_jobs.push(job);
                            self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                        }
                    }
                }
            }
            Data::ResumeJob((id, is_remote)) => {
                if is_remote {
                    if let Some(job) = get_job(id, &mut self.write_jobs) {
                        job.is_last_job = false;
                        job.is_resume = true;
                        let send = fs::new_send(
                            id,
                            fs::JobType::Generic,
                            job.remote.clone(),
                            job.file_num,
                            job.show_hidden,
                        );
                        let send = skipped_files::ask(send, self.device_goes_on);
                        allow_err!(peer.send(&send).await);
                    }
                } else {
                    if let Some(job) = get_job(id, &mut self.read_jobs) {
                        match &job.data_source {
                            fs::DataSource::FilePath(_p) => {
                                job.is_last_job = false;
                                job.is_resume = true;
                                job.set_finished_size_on_resume();
                                #[cfg(not(windows))]
                                let files = job.files().clone();
                                #[cfg(windows)]
                                let mut files = job.files().clone();
                                #[cfg(windows)]
                                if self.handler.peer_platform() != "Windows" {
                                    // peer is not windows, need transform \ to /
                                    fs::transform_windows_path(&mut files);
                                }
                                allow_err!(
                                    peer.send(&fs::new_receive(
                                        id,
                                        job.remote.clone(),
                                        job.file_num,
                                        files,
                                        job.total_size(),
                                    ))
                                    .await
                                );
                            }
                            fs::DataSource::MemoryCursor(_) => {
                                // unreachable!()
                                log::error!("Resume job with memory cursor");
                            }
                        }
                    }
                }
            }
            Data::SetNoConfirm(id) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    job.no_confirm = true;
                }
            }
            Data::ConfirmDeleteFiles((id, file_num)) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    let i = file_num as usize;
                    if i < job.files.len() {
                        self.handler.ui_handler.confirm_delete_files(
                            id,
                            file_num,
                            job.files[i].name.clone(),
                        );
                    }
                }
            }
            Data::SetConfirmOverrideFile((id, file_num, need_override, remember, is_upload)) => {
                if is_upload {
                    self.resumes.note_upload_confirm(id, file_num, false);
                    if let Some(job) = fs::get_job(id, &mut self.read_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        job.confirm(&FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        })
                        .await;
                    }
                } else {
                    if let Some(job) = fs::get_job(id, &mut self.write_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        let mut msg = Message::new();
                        let mut file_action = FileAction::new();
                        let req = FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        };
                        job.confirm(&req).await;
                        file_action.set_send_confirm(req);
                        msg.set_file_action(file_action);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            }
            Data::FileContentChecked((id, file_num, write_path, res)) => {
                self.confirm_download(id, file_num, write_path, res, peer)
                    .await;
            }
            Data::RemoveDirAll((id, path, is_remote, include_hidden)) => {
                let sep = self.handler.get_path_sep(is_remote);
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_all_files(ReadAllFiles {
                        id,
                        path: path.clone(),
                        include_hidden,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                    self.remove_jobs
                        .insert(id, RemoveJob::new(Vec::new(), path, sep, is_remote));
                } else {
                    match fs::get_recursive_files(&path, include_hidden) {
                        Ok(entries) => {
                            self.handler.update_folder_files(
                                id,
                                &entries,
                                path.clone(),
                                !is_remote,
                                false,
                            );
                            self.remove_jobs
                                .insert(id, RemoveJob::new(entries, path, sep, is_remote));
                        }
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                    }
                }
            }
            Data::CancelJob(id) => {
                self.resumes.finish(id);
                self.cancel_transfer_job(id, peer).await;
            }
            Data::RemoveDir((id, path)) => {
                let mut msg_out = Message::new();
                let mut file_action = FileAction::new();
                file_action.set_remove_dir(FileRemoveDir {
                    id,
                    path,
                    recursive: true,
                    ..Default::default()
                });
                msg_out.set_file_action(file_action);
                allow_err!(peer.send(&msg_out).await);
            }
            Data::RemoveFile((id, path, file_num, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_remove_file(FileRemoveFile {
                        id,
                        path,
                        file_num,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    match fs::remove_file(&path) {
                        Err(err) => {
                            self.handle_job_status(id, file_num, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, file_num, None);
                        }
                    }
                }
            }
            Data::CreateDir((id, path, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_create(FileDirCreate {
                        id,
                        path,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    match fs::create_dir(&path) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, -1, None);
                        }
                    }
                }
            }
            Data::RenameFile((id, path, new_name, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_rename(FileRename {
                        id,
                        path,
                        new_name,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    // Data protection (#1464): a local rename to or from a blocked
                    // ending while this computer calls out counts like a transfer.
                    crate::hbbs_http::data_protection::load_kept();
                    let hit = crate::dataprotection::gate_rename_hit(&path, &new_name);
                    let report = |event: &str, action: &str, h: &crate::dataprotection::Hit| {
                        let mut d = serde_json::json!({ "count": 1 });
                        if h.show_names {
                            let name = new_name
                                .rsplit(['/', '\\'])
                                .next()
                                .unwrap_or(&new_name)
                                .to_string();
                            d["files"] = serde_json::json!([name]);
                        }
                        crate::hbbs_http::data_protection::queue_file_event(
                            event,
                            action,
                            h.policy_id,
                            &h.policy_name,
                            d,
                        );
                    };
                    match hit {
                        Some(h)
                            if matches!(
                                h.action,
                                crate::dataprotection::decision::Action::Block
                            ) =>
                        {
                            report("file_rename_blocked", "block", &h);
                            tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                            self.handle_job_status(
                                id,
                                -1,
                                Some(crate::dataprotection::BLOCKED_MESSAGE.to_string()),
                            );
                        }
                        other => {
                            if let Some(h) = &other {
                                report("file_rename_logged", "log", h);
                                tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                            }
                            let err = fs::rename_file(&path, &new_name)
                                .err()
                                .map(|e| e.to_string());
                            self.handle_job_status(id, -1, err);
                        }
                    }
                }
            }
            Data::RecordScreen(start) => {
                self.handler.lc.write().unwrap().record_state = start;
                self.update_record_state();
            }
            Data::RecordFailed(attempt, display, dir) => {
                // A video thread can finish an old write after a stop or a retry.
                if self.record_attempt == Some(attempt) {
                    if !self.failed_recordings.contains(&display) {
                        self.failed_recordings.push(display);
                    }
                    if !self.handler.has_other_recording(&self.failed_recordings) {
                        self.handler.lc.write().unwrap().record_state = false;
                        self.update_record_state();
                    }
                    self.handler.recording_failed(display, &dir);
                }
            }
            Data::ElevateDirect => {
                let mut request = ElevationRequest::new();
                request.set_direct(true);
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::ElevateWithLogon(username, password) => {
                let mut request = ElevationRequest::new();
                request.set_logon(ElevationRequestWithLogon {
                    username,
                    password,
                    ..Default::default()
                });
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::NewVoiceCall => {
                let msg = new_voice_call_request(true);
                // Save the voice call request timestamp for the further validation.
                self.voice_call_request_timestamp = Some(
                    NonZeroI64::new(msg.voice_call_request().req_timestamp)
                        .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                );
                allow_err!(peer.send(&msg).await);
                self.handler.on_voice_call_waiting();
            }
            Data::CloseVoiceCall => {
                self.stop_voice_call();
                let msg = new_voice_call_request(false);
                self.handler
                    .on_voice_call_closed("Closed manually by the peer");
                allow_err!(peer.send(&msg).await);
            }
            Data::ResetDecoder(display) => match display {
                Some(display) => {
                    if let Some(v) = self.video_threads.get_mut(&display) {
                        v.video_sender.send(MediaData::Reset).ok();
                    }
                }
                None => {
                    for (_, v) in self.video_threads.iter_mut() {
                        v.video_sender.send(MediaData::Reset).ok();
                    }
                }
            },
            Data::TakeScreenshot((display, sid)) => {
                let mut msg = Message::new();
                msg.set_screenshot_request(ScreenshotRequest {
                    display,
                    sid,
                    ..Default::default()
                });
                allow_err!(peer.send(&msg).await);
            }
            _ => {}
        }
        true
    }

    #[inline]
    fn update_job_status(
        job: &fs::TransferJob,
        elapsed: i32,
        last_update_jobs_status: &mut (Instant, HashMap<i32, u64>),
        handler: &Session<T>,
    ) {
        if elapsed <= 0 {
            return;
        }
        let transferred = job.transferred();
        let last_transferred = {
            if let Some(v) = last_update_jobs_status.1.get(&job.id()) {
                v.to_owned()
            } else {
                0
            }
        };
        last_update_jobs_status.1.insert(job.id(), transferred);
        let speed = (transferred - last_transferred) as f64 / (elapsed as f64 / 1000.);
        let file_num = job.file_num() - 1;
        handler.job_progress(job.id(), file_num, speed, job.finished_size() as f64);
    }

    fn update_jobs_status(&mut self) {
        let elapsed = self.last_update_jobs_status.0.elapsed().as_millis() as i32;
        if elapsed >= 1000 {
            for job in self.read_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &self.handler,
                );
            }
            for job in self.write_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &mut self.handler,
                );
            }
            self.last_update_jobs_status.0 = Instant::now();
        }
    }

    /// Goes on with a file to download, by what is at the path it is written
    /// to: starts it, resumes it, skips it or asks.
    async fn confirm_download(
        &mut self,
        id: i32,
        file_num: i32,
        write_path: String,
        found: DigestCheckResult,
        peer: &mut Stream,
    ) {
        let can_auto_skip = self.resumes.can_auto_skip_download(id, file_num);
        let Some(job) = fs::get_job(id, &mut self.write_jobs) else {
            return;
        };
        let answer = match found {
            DigestCheckResult::IsSame => file_transfer_send_confirm_request::Union::Skip(true),
            DigestCheckResult::NoSuchFile => {
                file_transfer_send_confirm_request::Union::OffsetBlk(0)
            }
            DigestCheckResult::NeedConfirm(digest) => {
                if digest.is_identical
                    && job.is_resume
                    && digest.transferred_size > 0
                    && job.file_num() == file_num
                {
                    file_transfer_send_confirm_request::Union::OffsetBlk(
                        digest.transferred_size as _,
                    )
                } else if digest.is_identical
                    && job.is_resume
                    && digest.transferred_size == 0
                    && can_auto_skip
                    && job.files().len() > 1
                {
                    file_transfer_send_confirm_request::Union::Skip(true)
                } else {
                    match job.default_overwrite_strategy() {
                        Some(true) => file_transfer_send_confirm_request::Union::OffsetBlk(0),
                        Some(false) => file_transfer_send_confirm_request::Union::Skip(true),
                        None => {
                            self.handler.override_file_confirm(
                                id,
                                file_num,
                                write_path,
                                false,
                                digest.is_identical,
                            );
                            return;
                        }
                    }
                }
            }
        };
        let req = FileTransferSendConfirmRequest {
            id,
            file_num,
            union: Some(answer),
            ..Default::default()
        };
        job.confirm(&req).await;
        allow_err!(peer.send(&new_send_confirm(req)).await);
    }

    async fn cancel_transfer_job(&mut self, id: i32, peer: &mut Stream) {
        let mut msg_out = Message::new();
        let mut file_action = FileAction::new();
        file_action.set_cancel(FileTransferCancel {
            id,
            ..Default::default()
        });
        msg_out.set_file_action(file_action);
        allow_err!(peer.send(&msg_out).await);
        if let Some(job) = fs::remove_job(id, &mut self.write_jobs) {
            job.remove_download_file();
        }
        let _ = fs::remove_job(id, &mut self.read_jobs);
        self.remove_jobs.remove(&id);
        self.skipped_files.forget(id);
    }

    // Files that can't be opened stay out of an upload. An older device finishes the entry it
    // is at when the next one starts, even one it never wrote, and would put a stale .download
    // in its place, so uploads to it still end on such a file. So does a resumed upload: the
    // device takes a resume offset only for the entry it is at.
    async fn skip_unreadable_upload_files(&mut self) {
        if !self.device_goes_on {
            return;
        }
        for job in self
            .read_jobs
            .iter_mut()
            .filter(|job| !job.is_last_job && !job.is_resume)
        {
            for (file_num, err) in job.skip_unreadable_files().await {
                let name = job.files()[file_num as usize].name.clone();
                self.skipped_files.note(job.id(), file_num, name, err);
            }
        }
    }

    async fn tick_read_jobs(&mut self, peer: &mut Stream) -> hbb_common::ResultType<()> {
        self.skip_unreadable_upload_files().await;
        let before: Vec<_> = self
            .read_jobs
            .iter()
            .filter(|job| !job.is_last_job)
            .map(|job| (self.resumes.state(job), job.transferred()))
            .collect();
        let (_, ended) = fs::handle_read_jobs_finished(&mut self.read_jobs, peer).await?;
        for (state, before_transferred) in before {
            let id = state.meta.id;
            if let Some(job) = fs::get_job_immutable(id, &self.read_jobs) {
                self.resumes.note_upload_progress(
                    id,
                    state.meta.file_num,
                    job.file_num(),
                    job.transferred() > before_transferred,
                );
            } else if ended.iter().any(|e| e.id == id && e.error.is_none()) {
                // `handle_read_jobs_finished` removed the job as soon as Done
                // was sent, before the peer saved the last file and replied.
                let saved = self
                    .resumes
                    .save_state(state, self.skipped_files.nums(id));
                self.resumes.note_upload_awaiting_done(id, saved);
            }
        }
        for job in &ended {
            self.resumes.forget_listing(job.id);
        }
        self.update_jobs_status();
        Ok(())
    }

    fn snapshot_transfer_metas(&self) -> TransferSerde {
        let mut transfer_metas = TransferSerde::default();
        for job in self.read_jobs.iter() {
            let json_str = self.resumes.save(job, self.skipped_files.nums(job.id()));
            transfer_metas.read_jobs.push(json_str);
        }
        for json_str in self.resumes.awaiting_upload_done() {
            transfer_metas.read_jobs.push(json_str.clone());
        }
        for job in self.write_jobs.iter() {
            let json_str = self.resumes.save(job, self.skipped_files.nums(job.id()));
            transfer_metas.write_jobs.push(json_str);
        }
        transfer_metas
    }

    pub async fn sync_jobs_status_to_local(&mut self) -> bool {
        if !self.is_connected {
            return false;
        }
        let mut config: PeerConfig = self.handler.load_config();
        let transfer_metas = self.snapshot_transfer_metas();
        log::info!("meta: {:?}", transfer_metas);
        if config.transfer != transfer_metas {
            config.transfer = transfer_metas;
            self.handler.save_config(config);
        }
        true
    }

    async fn send_toggle_virtual_display_msg(&self, peer: &mut Stream) {
        if self.handler.is_view_camera() {
            return;
        }
        if !self.peer_info.is_support_virtual_display() {
            return;
        }
        let lc = self.handler.lc.read().unwrap();
        // The host refuses virtual displays without keyboard permission; the saved ones stay for a
        // later connection that has it.
        if lc.view_only.v || !*self.handler.server_keyboard_enabled.read().unwrap() {
            return;
        }
        let displays = lc.get_option("virtual-display");
        for d in displays.split(',') {
            if let Ok(index) = d.parse::<i32>() {
                let mut misc = Misc::new();
                misc.set_toggle_virtual_display(ToggleVirtualDisplay {
                    display: index,
                    on: true,
                    ..Default::default()
                });
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                allow_err!(peer.send(&msg_out).await);
            }
        }
    }

    async fn send_toggle_privacy_mode_msg(&self, peer: &mut Stream) {
        if self.handler.is_view_camera() {
            return;
        }
        let lc = self.handler.lc.read().unwrap();
        if lc.version >= hbb_common::get_version_number("1.2.4")
            && lc.get_toggle_option("privacy-mode")
        {
            let impl_key = lc.get_option("privacy-mode-impl-key");
            if impl_key == crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                && !self.peer_info.is_support_virtual_display()
            {
                return;
            }
            let mut misc = Misc::new();
            misc.set_toggle_privacy_mode(TogglePrivacyMode {
                impl_key,
                on: true,
                ..Default::default()
            });
            let mut msg_out = Message::new();
            msg_out.set_misc(misc);
            allow_err!(peer.send(&msg_out).await);
        }
    }

    async fn send_fps_mode_msg(&self, peer: &mut Stream) {
        if self.handler.is_view_camera() {
            return;
        }
        let mode = self.handler.lc.read().unwrap().get_fps_mode();
        let mut misc = Misc::new();
        misc.set_auto_adjust_fps(if mode == "adaptive" { 60 } else { 0 });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        allow_err!(peer.send(&msg_out).await);
    }

    fn contains_key_frame(vf: &VideoFrame) -> bool {
        use video_frame::Union::*;
        match &vf.union {
            Some(vf) => match vf {
                Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f) => f.frames.iter().any(|e| e.key),
                _ => false,
            },
            None => false,
        }
    }

    // Currently, this function only considers decoding speed and queue length, not network delay.
    // The controlled end can consider auto fps as the maximum decoding fps.
    #[inline]
    fn fps_control(&mut self, direct: bool, real_fps_map: HashMap<usize, i32>) {
        if self
            .handler
            .lc
            .read()
            .unwrap()
            .get_option(config::keys::OPTION_FPS_MODE)
            != "adaptive"
        {
            return;
        }
        self.video_threads.iter_mut().for_each(|(k, v)| {
            let real_fps = real_fps_map.get(k).cloned().unwrap_or_default();
            if real_fps == 0 {
                v.fps_control.inactive_counter += 1;
            } else {
                v.fps_control.inactive_counter = 0;
            }
        });
        let custom_fps = self.handler.lc.read().unwrap().custom_fps.clone();
        let custom_fps = custom_fps.lock().unwrap().clone();
        let mut custom_fps = custom_fps.unwrap_or(30);
        if custom_fps < 5 || custom_fps > 120 {
            custom_fps = 30;
        }
        let inactive_threshold = 15;
        let max_queue_len = self
            .video_threads
            .iter()
            .map(|v| v.1.video_queue.read().unwrap().len())
            .max()
            .unwrap_or_default();
        let min_decode_fps = self
            .video_threads
            .iter()
            .filter(|v| v.1.fps_control.inactive_counter < inactive_threshold)
            .map(|v| *v.1.decode_fps.read().unwrap())
            .min()
            .flatten();
        let Some(min_decode_fps) = min_decode_fps else {
            return;
        };
        let mut limited_fps = if direct {
            min_decode_fps * 9 / 10 // 30 got 27
        } else {
            min_decode_fps * 4 / 5 // 30 got 24
        };
        if limited_fps > custom_fps {
            limited_fps = custom_fps;
        }
        let last_auto_fps = self.handler.lc.read().unwrap().last_auto_fps.clone();
        let displays = self.video_threads.keys().cloned().collect::<Vec<_>>();
        let mut fps_trending = |display: usize| {
            let thread = self.video_threads.get_mut(&display)?;
            let ctl = &mut thread.fps_control;
            let len = thread.video_queue.read().unwrap().len();
            let decode_fps = thread.decode_fps.read().unwrap().clone()?;
            let last_auto_fps = last_auto_fps.clone().unwrap_or(custom_fps as _);
            if ctl.inactive_counter > inactive_threshold {
                return None;
            }
            if len > 1 && last_auto_fps > limited_fps || len > std::cmp::max(1, decode_fps / 2) {
                ctl.idle_counter = 0;
                return Some(false);
            }
            if len <= 1 {
                ctl.idle_counter += 1;
                if ctl.idle_counter > 3 && last_auto_fps + 3 <= limited_fps {
                    return Some(true);
                }
            }
            if len > 1 {
                ctl.idle_counter = 0;
            }
            None
        };
        let trendings: Vec<_> = displays.iter().map(|k| fps_trending(*k)).collect();
        let should_decrease = trendings.iter().any(|v| *v == Some(false));
        let should_increase = !should_decrease && trendings.iter().any(|v| *v == Some(true));
        if last_auto_fps.is_none() || should_decrease || should_increase {
            // limited_fps to ensure decoding is faster than encoding
            let mut auto_fps = limited_fps;
            if should_decrease && limited_fps < max_queue_len {
                auto_fps = limited_fps / 2;
            }
            if auto_fps < 1 {
                auto_fps = 1;
            }
            if Some(auto_fps) != last_auto_fps {
                let mut misc = Misc::new();
                misc.set_option(OptionMessage {
                    custom_fps: auto_fps as _,
                    ..Default::default()
                });
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.sender.send(Data::Message(msg)).ok();
                log::info!("Set fps to {}", auto_fps);
                self.handler.lc.write().unwrap().last_auto_fps = Some(auto_fps);
            }
        }
        // send refresh
        for (display, thread) in self.video_threads.iter_mut() {
            let ctl = &mut thread.fps_control;
            let video_queue = thread.video_queue.read().unwrap();
            let tolerable = std::cmp::min(min_decode_fps, video_queue.capacity() / 2);
            if ctl.refresh_times < 20 // enough
                    && (video_queue.len() > tolerable
                            && (ctl.refresh_times == 0 || ctl.last_refresh_instant.map(|t|t.elapsed().as_secs() > 10).unwrap_or(false)))
            {
                // Refresh causes client set_display, left frames cause flickering.
                drop(video_queue);
                self.handler.refresh_video(*display as _);
                log::info!("Refresh display {} to reduce delay", display);
                ctl.refresh_times += 1;
                ctl.last_refresh_instant = Some(Instant::now());
            }
        }
    }

    fn check_view_camera_support(&self, peer_version: &str, peer_platform: &str) -> bool {
        if self.peer_info.support_view_camera {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.3.9")
            && (peer_platform == "Windows" || peer_platform == "Linux")
        {
            self.handler.msgbox(
                "error",
                "Download new version",
                "upgrade_remote_rustdesk_client_to_{1.3.9}_tip",
                "",
            );
        } else {
            self.handler.on_error("view_camera_unsupported_tip");
        }
        return false;
    }

    fn check_terminal_support(&self, peer_version: &str) -> bool {
        if self.peer_info.support_terminal {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.4.1") {
            self.handler.msgbox(
                "error",
                "Remote terminal not supported",
                "Remote terminal is not supported by the remote side. Please upgrade to version 1.4.1 or higher.",
                "",
            );
        } else {
            self.handler
                .on_error("Remote terminal is not supported by the remote side");
        }
        return false;
    }

    async fn handle_msg_from_peer(&mut self, data: &[u8], peer: &mut Stream) -> bool {
        if let Ok(msg_in) = Message::parse_from_bytes(&data) {
            match msg_in.union {
                Some(message::Union::VideoFrame(vf)) => {
                    if !self.first_frame {
                        self.first_frame = true;
                        self.handler.close_success();
                        self.handler.adapt_size();
                        self.send_toggle_virtual_display_msg(peer).await;
                        self.send_toggle_privacy_mode_msg(peer).await;
                        self.send_fps_mode_msg(peer).await;
                    }
                    self.video_format = CodecFormat::from(&vf);

                    let display = vf.display as usize;
                    if !self.video_threads.contains_key(&display) {
                        self.new_video_thread(display);
                    }
                    let Some(thread) = self.video_threads.get_mut(&display) else {
                        return true;
                    };
                    if Self::contains_key_frame(&vf) {
                        thread
                            .video_sender
                            .send(MediaData::VideoFrame(Box::new(vf)))
                            .ok();
                    } else {
                        let video_queue = thread.video_queue.read().unwrap();
                        if video_queue.force_push(vf).is_some() {
                            drop(video_queue);
                            self.handler.refresh_video(display as _);
                        } else {
                            thread.video_sender.send(MediaData::VideoQueue).ok();
                        }
                    }
                }
                Some(message::Union::Hash(hash)) => {
                    if !self
                        .handler
                        .handle_hash(&self.handler.password.clone(), hash, peer)
                        .await
                    {
                        return false;
                    }
                }
                Some(message::Union::LoginResponse(lr)) => match lr.union {
                    Some(login_response::Union::Error(err)) => {
                        if err == client::REQUIRE_2FA {
                            // Offer "Trust this device" only when the device
                            // announced v2 trust (nd_trusted_device_v2) and this
                            // session is encrypted, so the box never shows where
                            // ticking it does nothing (#1298).
                            let encrypted = !self
                                .handler
                                .lc
                                .read()
                                .unwrap()
                                .nd_peer_keys
                                .device_handshake
                                .is_empty();
                            self.handler.lc.write().unwrap().enable_trusted_devices =
                                lr.nd_trusted_device_v2 && encrypted;
                            // Forget a stale key only when the device actually
                            // runs trusted devices and refused it; a device with
                            // the feature off must not cost us the key.
                            if lr.nd_trusted_device_v2 {
                                self.handler.lc.write().unwrap().nd_forget_trust_secret();
                            }
                        }
                        if !self.handler.handle_login_error(&err) {
                            return false;
                        }
                    }
                    Some(login_response::Union::PeerInfo(pi)) => {
                        let peer_version = pi.version.clone();
                        let peer_platform = pi.platform.clone();
                        self.set_peer_info(&pi);
                        self.device_goes_on = skipped_files::device_goes_on(&pi);
                        if self.handler.is_view_camera() {
                            if !self.check_view_camera_support(&peer_version, &peer_platform) {
                                self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                return false;
                            }
                        }
                        if self.handler.is_terminal() {
                            if !self.check_terminal_support(&peer_version) {
                                self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                return false;
                            }
                        }
                        self.handler.handle_peer_info(pi);
                        #[cfg(all(target_os = "windows", not(feature = "flutter")))]
                        self.check_clipboard_file_context();
                        if self.handler.is_default() {
                            #[cfg(feature = "flutter")]
                            #[cfg(not(target_os = "ios"))]
                            let rx = Client::try_start_clipboard(None);
                            #[cfg(not(feature = "flutter"))]
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            let rx = Client::try_start_clipboard(Some(
                                crate::client::ClientClipboardContext {
                                    cfg: self.handler.get_permission_config(),
                                    tx: self.sender.clone(),
                                    #[cfg(feature = "unix-file-copy-paste")]
                                    is_file_supported: crate::is_support_file_copy_paste(
                                        &peer_version,
                                    ),
                                },
                            ));
                            // To make sure current text clipboard data is updated.
                            #[cfg(not(target_os = "ios"))]
                            if let Some(mut rx) = rx {
                                timeout(CLIPBOARD_INTERVAL, rx.recv()).await.ok();
                            }

                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            if self.handler.lc.read().unwrap().sync_init_clipboard.v {
                                if let Some(msg_out) = crate::clipboard::get_current_clipboard_msg(
                                    &peer_version,
                                    &peer_platform,
                                    crate::clipboard::ClipboardSide::Client,
                                ) {
                                    let sender = self.sender.clone();
                                    let permission_config = self.handler.get_permission_config();
                                    tokio::spawn(async move {
                                        if permission_config.is_text_clipboard_required() {
                                            sender.send(Data::Message(msg_out)).ok();
                                        }
                                    });
                                }
                            }
                            // to-do: Android, is `sync_init_clipboard` really needed?
                            // https://github.com/rustdesk/rustdesk/discussions/9010

                            #[cfg(feature = "flutter")]
                            #[cfg(not(target_os = "ios"))]
                            crate::flutter::update_text_clipboard_required();

                            #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                            crate::flutter::update_file_clipboard_required();
                        }

                        if self.handler.is_file_transfer() {
                            self.handler.load_last_jobs();
                        }

                        self.is_connected = true;
                    }
                    _ => {}
                },
                Some(message::Union::CursorData(cd)) => {
                    let id = cd.id;
                    match super::cursor::unpack(cd) {
                        Ok(cd) => self.handler.set_cursor_data(cd),
                        Err(err) => log::warn!("Cursor {id} not shown: {err}"),
                    }
                }
                Some(message::Union::CursorId(id)) => {
                    self.handler.set_cursor_id(id.to_string());
                }
                Some(message::Union::CursorPosition(cp)) => {
                    self.handler.set_cursor_position(cp);
                }
                Some(message::Union::Clipboard(cb)) => {
                    let clipboard_allowed = {
                        let lc = self.handler.lc.read().unwrap();
                        takes_clipboard(
                            self.is_connected,
                            lc.conn_type,
                            lc.view_only.v,
                            lc.disable_clipboard.v,
                        )
                    };
                    if clipboard_allowed {
                        #[cfg(all(
                            feature = "flutter",
                            not(any(target_os = "android", target_os = "ios"))
                        ))]
                        if self.handler.is_text_clipboard_required()
                            && crate::clipboard::is_sync_clipboard_between_sessions_enabled()
                        {
                            let mut msg = Message::new();
                            msg.set_clipboard(cb.clone());
                            let session_id = self.handler.lc.read().unwrap().session_id;
                            crate::flutter::send_clipboard_msg_to_other_sessions(msg, session_id);
                        }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Client);
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                self.handler.clipboard(content);
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    let clipboard_allowed = {
                        let lc = self.handler.lc.read().unwrap();
                        takes_clipboard(
                            self.is_connected,
                            lc.conn_type,
                            lc.view_only.v,
                            lc.disable_clipboard.v,
                        )
                    };
                    if clipboard_allowed {
                        #[cfg(all(
                            feature = "flutter",
                            not(any(target_os = "android", target_os = "ios"))
                        ))]
                        if self.handler.is_text_clipboard_required()
                            && crate::clipboard::is_sync_clipboard_between_sessions_enabled()
                        {
                            let mut msg = Message::new();
                            msg.set_multi_clipboards(_mcb.clone());
                            let session_id = self.handler.lc.read().unwrap().session_id;
                            crate::flutter::send_clipboard_msg_to_other_sessions(msg, session_id);
                        }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(_mcb.clipboards, ClipboardSide::Client);
                        #[cfg(target_os = "ios")]
                        {
                            if let Some(cb) = _mcb
                                .clipboards
                                .iter()
                                .find(|c| c.format.enum_value() == Ok(ClipboardFormat::Text))
                            {
                                let content = if cb.compress {
                                    hbb_common::compress::decompress(&cb.content)
                                } else {
                                    cb.content.to_vec()
                                };
                                if let Ok(content) = String::from_utf8(content) {
                                    self.handler.clipboard(content);
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_multi_clipboards(_mcb);
                    }
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    self.handle_cliprdr_msg(clip, peer).await;
                }
                Some(message::Union::FileResponse(fr)) => {
                    match fr.union {
                        Some(file_response::Union::EmptyDirs(res)) => {
                            self.handler.update_empty_dirs(res);
                        }
                        Some(file_response::Union::Dir(fd)) => {
                            #[cfg(windows)]
                            let entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            let mut entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            {
                                if self.handler.peer_platform() == "Windows" {
                                    fs::transform_windows_path(&mut entries);
                                }
                            }
                            // The list of a folder someone looks at; the files of a transfer are
                            // checked by set_files
                            if fd.id <= 0 {
                                if let Err(err) = client::download::check_listing(
                                    &entries,
                                    self.handler.peer_platform() == "Windows",
                                ) {
                                    log::warn!("Refused a folder's list: {err}");
                                    self.handle_job_status(fd.id, -1, Some(err.to_string()));
                                    return true;
                                }
                            }
                            // Data protection (#1464): a download into this computer is
                            // judged by this computer's own rules (incoming) before anything
                            // is written — the remote may belong to someone else and enforce
                            // nothing. Blocked files are remembered by index so their digest
                            // is skipped and their blocks dropped (nothing of them is written);
                            // the neighbours still arrive. The list keeps every file, because
                            // the remote numbers its blocks by the full list.
                            // The real place on THIS computer each file would be
                            // written: the write job's own target path, not fd.path
                            // (the other side's path, which it can fill with anything).
                            let dlp_local_base = self
                                .write_jobs
                                .iter()
                                .find(|j| j.id() == fd.id)
                                .and_then(|j| match &j.data_source {
                                    fs::DataSource::FilePath(p) => Some(get_string(p)),
                                    _ => None,
                                });
                            let mut all_kept_back = false;
                            if let Some(local_base) = dlp_local_base {
                                // Read the kept rules first, as the upload does, so a
                                // just-started session process doesn't judge with none.
                                crate::hbbs_http::data_protection::load_kept();
                                self.dlp_blocked_write.retain(|(jid, _)| *jid != fd.id);
                                self.skipped_files.forget(fd.id);
                                let mut tally =
                                    crate::hbbs_http::data_protection::Tally::default();
                                for (i, e) in entries.iter().enumerate() {
                                    let judged =
                                        crate::dataprotection::final_path(&local_base, &e.name);
                                    match crate::dataprotection::gate_hit(
                                        crate::dataprotection::GateSite::ReceiveFile,
                                        &judged,
                                        crate::dataprotection::Direction::Incoming,
                                    ) {
                                        Some(hit)
                                            if matches!(
                                                hit.action,
                                                crate::dataprotection::decision::Action::Block
                                            ) =>
                                        {
                                            self.dlp_blocked_write.insert((fd.id, i as i32));
                                            self.skipped_files.keep_back(fd.id, &e.name);
                                            tally.add(hit, &judged);
                                        }
                                        Some(hit) => tally.add(hit, &judged),
                                        None => {}
                                    }
                                }
                                all_kept_back = crate::dataprotection::blocks_the_whole_job(
                                    entries.len(),
                                    self.dlp_blocked_write.iter().filter(|(jid, _)| *jid == fd.id).count(),
                                );
                                // One event for the whole download (#1464).
                                tally.report("incoming");
                                if !tally.is_empty() {
                                    tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                                }
                            }
                            // We cannot call cancel_transfer_job/handle_job_status while holding
                            // a mutable borrow from fs::get_job(&mut self.write_jobs), so defer
                            // the error handling until after the borrow scope ends.
                            let mut set_files_err = None;
                            if let Some(job) = fs::get_job(fd.id, &mut self.write_jobs) {
                                log::info!("job set_files: {:?}", entries);
                                if all_kept_back {
                                    // Nothing is left to receive, as with an upload
                                    set_files_err = Some(crate::dataprotection::BLOCKED_MESSAGE.to_owned());
                                } else if !self.resumes.accepts(fd.id, &entries) {
                                    set_files_err = Some(transfer_resume::changed_folder());
                                } else if let Err(err) = job.set_files(entries) {
                                    set_files_err = Some(err.to_string());
                                } else {
                                    job.set_finished_size_on_resume();
                                    self.handler.update_folder_files(
                                        fd.id,
                                        job.files(),
                                        fd.path,
                                        false,
                                        false,
                                    );
                                }
                            } else if let Some(job) = self.remove_jobs.get_mut(&fd.id) {
                                // Intentionally keep raw entries here:
                                // - remote remove flow executes deletions on peer side;
                                // - local remove flow is populated from local get_recursive_files().
                                job.files = entries;
                                self.handler
                                    .update_folder_files(fd.id, &job.files, fd.path, false, false);
                            } else {
                                self.handler
                                    .update_folder_files(fd.id, &entries, fd.path, false, false);
                            }
                            if let Some(err) = set_files_err {
                                log::warn!(
                                    "Rejected file list from remote peer for job {}: {}",
                                    fd.id,
                                    err
                                );
                                self.cancel_transfer_job(fd.id, peer).await;
                                self.handle_job_status(fd.id, -1, Some(err));
                            }
                        }
                        Some(file_response::Union::Digest(digest)) => {
                            if digest.is_upload {
                                self.resumes
                                    .note_upload_peer_reply(digest.id, digest.file_num);
                                let can_resume_here = self
                                    .resumes
                                    .can_resume_upload_at(digest.id, digest.file_num);
                                let can_auto_skip = self
                                    .resumes
                                    .can_auto_skip_upload(digest.id, digest.file_num);
                                let mut confirmed_skip = None;
                                if let Some(job) = fs::get_job(digest.id, &mut self.read_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        if let fs::DataSource::FilePath(p) = &job.data_source {
                                            let read_path =
                                                get_string(&fs::TransferJob::join(p, &file.name));
                                            let mut overwrite_strategy =
                                                job.default_overwrite_strategy();
                                            let mut offset = 0;
                                            if digest.is_identical && job.is_resume {
                                                if digest.transferred_size > 0 {
                                                    overwrite_strategy = Some(true);
                                                    if can_resume_here {
                                                        offset = digest.transferred_size as _;
                                                    }
                                                } else if can_auto_skip {
                                                    // Single-file jobs turn Skip into an error;
                                                    // re-sending from 0 finishes cleanly with Done.
                                                    overwrite_strategy =
                                                        Some(job.files().len() == 1);
                                                }
                                            }
                                            if let Some(overwrite) = overwrite_strategy {
                                                confirmed_skip = Some(!overwrite);
                                                let req = FileTransferSendConfirmRequest {
                                                    id: digest.id,
                                                    file_num: digest.file_num,
                                                    union: Some(if overwrite {
                                                        file_transfer_send_confirm_request::Union::OffsetBlk(offset)
                                                    } else {
                                                        file_transfer_send_confirm_request::Union::Skip(
                                                            true,
                                                        )
                                                    }),
                                                    ..Default::default()
                                                };
                                                job.confirm(&req).await;
                                                let msg = new_send_confirm(req);
                                                allow_err!(peer.send(&msg).await);
                                            } else {
                                                self.handler.override_file_confirm(
                                                    digest.id,
                                                    digest.file_num,
                                                    read_path,
                                                    true,
                                                    digest.is_identical,
                                                );
                                            }
                                        }
                                    }
                                }
                                if let Some(skipped) = confirmed_skip {
                                    self.resumes.note_upload_confirm(
                                        digest.id,
                                        digest.file_num,
                                        skipped,
                                    );
                                }
                            } else {
                                // Data protection (#1464): a download file this computer's
                                // rules block — tell the remote to skip it, so it never sends
                                // it and it is never written here.
                                if self.dlp_blocked_write.contains(&(digest.id, digest.file_num)) {
                                    let req = FileTransferSendConfirmRequest {
                                        id: digest.id,
                                        file_num: digest.file_num,
                                        union: Some(
                                            file_transfer_send_confirm_request::Union::Skip(true),
                                        ),
                                        ..Default::default()
                                    };
                                    allow_err!(peer.send(&new_send_confirm(req)).await);
                                    return true;
                                }
                                if let Some(job) = fs::get_job(digest.id, &mut self.write_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        if let fs::DataSource::FilePath(p) = &job.data_source {
                                            let write_path =
                                                get_string(&fs::TransferJob::join(p, &file.name));
                                            job.set_digest(digest.file_size, digest.last_modified);
                                            let peer_ver = self.handler.lc.read().unwrap().version;
                                            let is_support_resume =
                                                crate::is_support_file_transfer_resume_num(
                                                    peer_ver,
                                                );
                                            // Only the entry write_job is at honors a seek offset.
                                            let checked = job.check_write(
                                                is_support_resume
                                                    && job.is_resume
                                                    && job.file_num() == digest.file_num,
                                                &write_path,
                                                &digest,
                                            );
                                            match checked {
                                                Ok(fs::WriteCheck::Known(res)) => {
                                                    self.confirm_download(
                                                        digest.id,
                                                        digest.file_num,
                                                        write_path,
                                                        res,
                                                        peer,
                                                    )
                                                    .await;
                                                }
                                                Ok(fs::WriteCheck::Ask { request, result }) => {
                                                    allow_err!(peer.send(&request).await);
                                                    let sender = self.sender.clone();
                                                    let (id, file_num) =
                                                        (digest.id, digest.file_num);
                                                    tokio::spawn(async move {
                                                        match result.await {
                                                            Some(Ok(res)) => {
                                                                sender
                                                                    .send(Data::FileContentChecked(
                                                                        (id, file_num, write_path, res),
                                                                    ))
                                                                    .ok();
                                                            }
                                                            Some(Err(err)) => log::error!(
                                                                "error receiving digest: {}",
                                                                err
                                                            ),
                                                            None => {}
                                                        }
                                                    });
                                                }
                                                Err(err) => {
                                                    log::error!("error receiving digest: {}", err);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(file_response::Union::NdContentHash(hash)) => {
                            if let Some(job) = fs::get_job(hash.id, &mut self.write_jobs) {
                                job.set_content_hash(hash);
                            }
                        }
                        Some(file_response::Union::Block(block)) => {
                            let id = block.id;
                            // Data protection (#1464): drop a block of a download file this
                            // computer's rules block, so not a byte is written here (covers a
                            // resume too — the resumed blocks keep the same file index).
                            if self.dlp_blocked_write.contains(&(block.id, block.file_num)) {
                                return true;
                            }
                            let mut failed = None;
                            let mut save_failed_at = None;
                            if let Some(job) = fs::get_job(id, &mut self.write_jobs) {
                                let prev_file = job.file_num();
                                let had_save_err =
                                    !job.job_skipped() && job.job_error().is_some();
                                let written = job.write(block).await;
                                if !had_save_err && !job.job_skipped() && job.job_error().is_some()
                                {
                                    save_failed_at = Some(prev_file);
                                }
                                if job.r#type == fs::JobType::Generic {
                                    failed = written.err().map(|err| (job.file_num(), err));
                                    self.update_jobs_status();
                                }
                            }
                            if let Some(file_num) = save_failed_at {
                                self.resumes.note_save_error(id, file_num);
                            }
                            // The rest of the transfer would fail the same way
                            if let Some((file_num, err)) = failed {
                                self.resumes.finish(id);
                                self.cancel_transfer_job(id, peer).await;
                                self.handle_job_status(id, file_num, Some(err.to_string()));
                            }
                        }
                        Some(file_response::Union::Done(d)) => {
                            self.dlp_blocked_write.retain(|(jid, _)| *jid != d.id);
                            if !self.resumes.finish(d.id) {
                                return true;
                            }
                            let mut err: Option<String> = None;
                            let mut job_type = fs::JobType::Generic;
                            let mut printer_data = None;
                            if let Some(job) = fs::remove_job(d.id, &mut self.write_jobs) {
                                job.modify_time();
                                err = job.job_error();
                                job_type = job.r#type;
                                printer_data = match job.get_buf_data().await {
                                    Ok(d) => d,
                                    Err(e) => {
                                        log::error!("Failed to get the printer data: {}", e);
                                        None
                                    }
                                };
                            }
                            let left_out = self.skipped_files.take_error(d.id);
                            err = err.or(left_out);
                            match job_type {
                                fs::JobType::Generic => {
                                    self.handle_job_status(d.id, d.file_num, err);
                                }
                                fs::JobType::Printer => {
                                    if let Some(err) = err {
                                        log::error!("Receive print job failed, error {err}");
                                    } else {
                                        log::info!(
                                            "Receive print job done, data len: {:?}",
                                            printer_data.as_ref().map(|d| d.len()).unwrap_or(0)
                                        );
                                        #[cfg(target_os = "windows")]
                                        if let Some(data) = printer_data {
                                            let printer_name = self
                                                .handler
                                                .printer_names
                                                .write()
                                                .unwrap()
                                                .remove(&d.id);
                                            // Spawn a new thread to handle the print job.
                                            // Or print job will block the ui thread.
                                            std::thread::spawn(move || {
                                                if let Err(e) =
                                                    crate::platform::send_raw_data_to_printer(
                                                        printer_name,
                                                        data,
                                                    )
                                                {
                                                    log::error!("Print job error: {}", e);
                                                }
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        Some(file_response::Union::Error(e)) if e.skipped => {
                            // A skipped file: note it and keep the job going. The
                            // job is a write job when this side receives (a
                            // download) and a read job when it sends (an upload),
                            // so a data protection skip from the far side is found
                            // in either list (#1464).
                            let name = self
                                .write_jobs
                                .iter()
                                .chain(self.read_jobs.iter())
                                .find(|job| job.id() == e.id)
                                .and_then(|job| job.files().get(e.file_num as usize))
                                .map(|file| file.name.clone());
                            if let Some(name) = name {
                                self.skipped_files.note(e.id, e.file_num, name, e.error);
                            }
                        }
                        Some(file_response::Union::Error(e)) => {
                            if !self.resumes.finish(e.id) {
                                return true;
                            }
                            self.skipped_files.forget(e.id);
                            let job_type = fs::remove_job(e.id, &mut self.write_jobs)
                                .or_else(|| fs::remove_job(e.id, &mut self.read_jobs))
                                .map(|j| j.r#type)
                                .unwrap_or(fs::JobType::Generic);
                            match job_type {
                                fs::JobType::Generic => {
                                    self.handle_job_status(e.id, e.file_num, Some(e.error));
                                }
                                fs::JobType::Printer => {
                                    log::error!("Printer job error: {}", e.error);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::AudioFormat(f)) => {
                        self.audio_sender.send(MediaData::AudioFormat(f)).ok();
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        self.handler.new_message(c.text);
                    }
                    Some(misc::Union::PermissionInfo(p)) => {
                        log::info!("Change permission {:?} -> {}", p.permission, p.enabled);
                        // https://github.com/rustdesk/rustdesk/issues/3703#issuecomment-1474734754
                        match p.permission.enum_value() {
                            Ok(Permission::Keyboard) => {
                                *self.handler.server_keyboard_enabled.write().unwrap() = p.enabled;
                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                crate::flutter::update_text_clipboard_required();
                                #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                                crate::flutter::update_file_clipboard_required();
                                self.handler.set_permission("keyboard", p.enabled);
                            }
                            Ok(Permission::Clipboard) => {
                                *self.handler.server_clipboard_enabled.write().unwrap() = p.enabled;
                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                crate::flutter::update_text_clipboard_required();
                                self.handler.set_permission("clipboard", p.enabled);
                            }
                            Ok(Permission::Audio) => {
                                self.handler.set_permission("audio", p.enabled);
                            }
                            Ok(Permission::File) => {
                                *self.handler.server_file_transfer_enabled.write().unwrap() =
                                    p.enabled;
                                if !p.enabled && self.handler.is_file_transfer() {
                                    return true;
                                }
                                #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                                crate::flutter::update_file_clipboard_required();
                                self.handler.set_permission("file", p.enabled);
                                #[cfg(feature = "unix-file-copy-paste")]
                                if !p.enabled {
                                    try_empty_clipboard_files(
                                        ClipboardSide::Client,
                                        self.client_conn_id,
                                    );
                                }
                            }
                            Ok(Permission::Restart) => {
                                self.handler.set_permission("restart", p.enabled);
                            }
                            Ok(Permission::Recording) => {
                                self.handler.lc.write().unwrap().record_permission = p.enabled;
                                self.update_record_state();
                                self.handler.set_permission("recording", p.enabled);
                            }
                            Ok(Permission::BlockInput) => {
                                self.handler.set_permission("block_input", p.enabled);
                            }
                            Ok(Permission::PrivacyMode) => {
                                self.handler.set_permission("privacy_mode", p.enabled);
                            }
                            _ => {}
                        }
                    }
                    Some(misc::Union::SwitchDisplay(s)) => {
                        self.handler.handle_peer_switch_display(&s);
                        if let Some(thread) = self.video_threads.get_mut(&(s.display as usize)) {
                            thread.video_sender.send(MediaData::Reset).ok();
                        }

                        let mut scale = 1.0;
                        if let Some(pi) = &self.handler.lc.read().unwrap().peer_info {
                            if let Some(d) = pi.displays.get(s.display as usize) {
                                scale = d.scale;
                            }
                        }

                        if s.width > 0 && s.height > 0 {
                            self.handler.set_display(
                                s.x,
                                s.y,
                                s.width,
                                s.height,
                                s.cursor_embedded,
                                scale,
                            );
                        }
                    }
                    Some(misc::Union::CloseReason(c)) => {
                        self.sent_close_reason = true; // The controlled end will close, no need to send close reason
                        let (msgtype, title) = client::close_reason_msgbox(&c);
                        self.handler.msgbox(msgtype, title, &c, "");
                        return false;
                    }
                    Some(misc::Union::BackNotification(notification)) => {
                        if !self.handle_back_notification(notification).await {
                            return false;
                        }
                    }
                    Some(misc::Union::Uac(uac)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if uac && keyboard {
                                self.handler.msgbox(
                                    "on-uac",
                                    "Prompt",
                                    "Please wait for confirmation of UAC...",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-uac");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-uac-nocancel";
                            let title = "Prompt";
                            let text = "Please wait for confirmation of UAC...";
                            let link = "";
                            if uac && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ForegroundWindowElevated(elevated)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if elevated && keyboard {
                                self.handler.msgbox(
                                    "on-foreground-elevated",
                                    "Prompt",
                                    "elevated_foreground_window_tip",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-foreground-elevated");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-elevated-foreground-nocancel";
                            let title = "Prompt";
                            let text = "elevated_foreground_window_tip";
                            let link = "";
                            if elevated && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ElevationResponse(err)) => {
                        if err.is_empty() {
                            self.handler.msgbox("wait-uac", "", "", "");
                        } else {
                            self.handler.cancel_msgbox("wait-uac");
                            self.handler
                                .msgbox("elevation-error", "Elevation Error", &err, "");
                        }
                    }
                    Some(misc::Union::PortableServiceRunning(b)) => {
                        self.handler.portable_service_running(b);
                        if self.elevation_requested && b {
                            self.handler.msgbox(
                                "custom-nocancel-success",
                                "Successful",
                                "Elevate successfully",
                                "",
                            );
                        }
                    }
                    #[cfg(feature = "flutter")]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::SwitchBack(_)) => {
                        let allow_switch_back = self
                            .handler
                            .lc
                            .write()
                            .unwrap()
                            .consume_switch_back_permission();
                        if allow_switch_back {
                            self.handler.switch_back(&self.handler.get_id());
                        } else {
                            log::warn!(
                                "Ignored unsolicited SwitchBack from {}",
                                self.handler.get_id()
                            );
                        }
                    }
                    Some(misc::Union::SupportedEncoding(e)) => {
                        log::info!("update supported encoding:{:?}", e);
                        self.handler.lc.write().unwrap().supported_encoding = e;
                    }
                    Some(misc::Union::FollowCurrentDisplay(d_idx)) => {
                        self.handler.set_current_display(d_idx);
                    }
                    _ => {}
                },
                Some(message::Union::TestDelay(t)) => {
                    self.handler.handle_test_delay(t, peer).await;
                }
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.handler.lc.read().unwrap().disable_audio.v {
                        self.audio_sender
                            .send(MediaData::AudioFrame(Box::new(frame)))
                            .ok();
                    }
                }
                Some(message::Union::FileAction(action)) => match action.union {
                    Some(file_action::Union::Send(_s)) => match _s.file_type.enum_value() {
                        #[cfg(target_os = "windows")]
                        Ok(file_transfer_send_request::FileType::Printer) => {
                            #[cfg(feature = "flutter")]
                            let action = LocalConfig::get_option(
                                config::keys::OPTION_PRINTER_INCOMING_JOB_ACTION,
                            );
                            #[cfg(not(feature = "flutter"))]
                            let action = "";
                            if action == "dismiss" {
                                // Just ignore the incoming print job.
                            } else {
                                let id = fs::get_next_job_id();
                                #[cfg(feature = "flutter")]
                                let allow_auto_print = LocalConfig::get_bool_option(
                                    config::keys::OPTION_PRINTER_ALLOW_AUTO_PRINT,
                                );
                                #[cfg(not(feature = "flutter"))]
                                let allow_auto_print = false;
                                let too_many = self
                                    .handler
                                    .print_pace
                                    .lock()
                                    .unwrap()
                                    .too_many(std::time::Instant::now());
                                if allow_auto_print && !too_many {
                                    let printer_name = if action == "" {
                                        "".to_string()
                                    } else {
                                        LocalConfig::get_option(
                                            config::keys::OPTION_PRINTER_SELECTED_NAME,
                                        )
                                    };
                                    self.handler.printer_response(id, _s.path, printer_name);
                                } else {
                                    self.handler.printer_request(
                                        id,
                                        _s.path,
                                        allow_auto_print,
                                    );
                                }
                            }
                        }
                        _ => {}
                    },
                    Some(file_action::Union::SendConfirm(c)) => {
                        self.resumes.note_upload_peer_reply(c.id, c.file_num);
                        self.resumes.note_upload_confirm(
                            c.id,
                            c.file_num,
                            matches!(c.union, Some(file_transfer_send_confirm_request::Union::Skip(true))),
                        );
                        if let Some(job) = fs::get_job(c.id, &mut self.read_jobs) {
                            job.confirm(&c).await;
                        }
                    }
                    Some(file_action::Union::NdContentHash(r)) => {
                        if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                            let answer = job.answer_content_hash(&r);
                            let sender = self.sender.clone();
                            tokio::spawn(async move {
                                sender.send(Data::Message(answer.await)).ok();
                            });
                        }
                    }
                    _ => {}
                },
                Some(message::Union::MessageBox(msgbox)) => {
                    let mut link = msgbox.link;
                    if let Some(v) = config::HELPER_URL.get(&link as &str) {
                        link = v.to_string();
                    } else {
                        log::warn!("Message box ignore link {} for security", &link);
                        link = "".to_string();
                    }
                    let text = crate::clipboard_notice::localized(&msgbox.text);
                    self.handler
                        .msgbox(&msgbox.msgtype, &msgbox.title, &text, &link);
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        // TODO: maybe we will do a voice call from the peer in the future.
                    } else {
                        log::debug!("The remote has requested to close the voice call");
                        if let Some(sender) = self.stop_voice_call_sender.take() {
                            allow_err!(sender.send(()));
                            self.handler.on_voice_call_closed("");
                        }
                    }
                }
                Some(message::Union::VoiceCallResponse(response)) => {
                    let ts = std::mem::replace(&mut self.voice_call_request_timestamp, None);
                    if let Some(ts) = ts {
                        if response.req_timestamp != ts.get() {
                            log::debug!("Possible encountering a voice call attack.");
                        } else {
                            if response.accepted {
                                // The peer accepted the voice call.
                                self.handler.on_voice_call_started();
                                self.stop_voice_call_sender = self.start_voice_call();
                            } else {
                                // The peer refused the voice call.
                                self.handler.on_voice_call_closed("");
                            }
                        }
                    }
                }
                Some(message::Union::PeerInfo(pi)) => {
                    self.handler.set_displays(&pi.displays);
                    self.handler.set_platform_additions(&pi.platform_additions);
                }
                Some(message::Union::ScreenshotResponse(response)) => {
                    crate::client::screenshot::set_screenshot(response.data);
                    self.handler
                        .handle_screenshot_resp(response.sid, response.msg);
                }
                Some(message::Union::TerminalResponse(response)) => {
                    use hbb_common::message_proto::terminal_response::Union;
                    if let Some(Union::Opened(opened)) = &response.union {
                        if opened.success && !opened.service_id.is_empty() {
                            let mut lc = self.handler.lc.write().unwrap();
                            let key = lc.get_key_terminal_service_id().to_owned();
                            lc.set_option(key, opened.service_id.clone());
                        }
                    }
                    self.handler.handle_terminal_response(response);
                }
                _ => {}
            }
        }
        true
    }

    fn set_peer_info(&mut self, pi: &PeerInfo) {
        self.peer_info.platform = pi.platform.clone();

        // Check features field for terminal support
        if let Some(features) = pi.features.as_ref() {
            self.peer_info.support_terminal = features.terminal;
        }

        if let Ok(platform_additions) =
            serde_json::from_str::<HashMap<String, serde_json::Value>>(&pi.platform_additions)
        {
            self.peer_info.is_installed = platform_additions
                .get("is_installed")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
            self.peer_info.idd_impl = platform_additions
                .get("idd_impl")
                .map(|v| v.as_str())
                .flatten()
                .unwrap_or_default()
                .to_string();
            self.peer_info.support_view_camera = platform_additions
                .get("support_view_camera")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
        }
    }

    async fn handle_back_notification(&mut self, notification: BackNotification) -> bool {
        match notification.union {
            Some(back_notification::Union::BlockInputState(state)) => {
                self.handle_back_msg_block_input(
                    state.enum_value_or(back_notification::BlockInputState::BlkStateUnknown),
                    notification.details,
                )
                .await;
            }
            Some(back_notification::Union::PrivacyModeState(state)) => {
                if !self
                    .handle_back_msg_privacy_mode(
                        state.enum_value_or(back_notification::PrivacyModeState::PrvStateUnknown),
                        notification.details,
                        notification.impl_key,
                    )
                    .await
                {
                    return false;
                }
            }
            _ => {}
        }
        true
    }

    #[inline(always)]
    fn update_block_input_state(&mut self, on: bool) {
        self.handler.update_block_input_state(on);
    }

    async fn handle_back_msg_block_input(
        &mut self,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        match state {
            back_notification::BlockInputState::BlkOnSucceeded => {
                self.update_block_input_state(true);
            }
            back_notification::BlockInputState::BlkOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Block user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffSucceeded => {
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffFailed => {
                self.update_block_input_state(true);
                self.handler.msgbox(
                    "custom-error",
                    "Unblock user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
            }
            _ => {}
        }
    }

    #[inline(always)]
    fn update_privacy_mode(&mut self, impl_key: String, on: bool) {
        let mut config = self.handler.load_config();
        config.privacy_mode.v = on;
        if on {
            // For compatibility, version < 1.2.4, the default value is 'privacy_mode_impl_mag'.
            let impl_key = if impl_key.is_empty() {
                "privacy_mode_impl_mag".to_string()
            } else {
                impl_key
            };
            config
                .options
                .insert("privacy-mode-impl-key".to_string(), impl_key);
        }
        self.handler.save_config(config);

        self.handler.update_privacy_mode();
    }

    async fn handle_back_msg_privacy_mode(
        &mut self,
        state: back_notification::PrivacyModeState,
        details: String,
        impl_key: String,
    ) -> bool {
        match state {
            back_notification::PrivacyModeState::PrvOnByOther => {
                self.handler.msgbox(
                    "error",
                    "Connecting...",
                    "Someone turns on privacy mode, exit",
                    "",
                );
                return false;
            }
            back_notification::PrivacyModeState::PrvNotSupported => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Unsupported", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Enter privacy mode", "");
                self.update_privacy_mode(impl_key, true);
            }
            back_notification::PrivacyModeState::PrvOnFailedDenied => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    privacy_denied_text(&details),
                    "",
                );
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnFailedPlugin
            | back_notification::PrivacyModeState::PrvOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Exit privacy mode", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffByPeer => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Peer exit", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed to turn off"
                    } else {
                        &details
                    },
                    "",
                );
            }
            back_notification::PrivacyModeState::PrvOffUnknown => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Turned off", "");
                // log::error!("Privacy mode is turned off with unknown reason");
                self.update_privacy_mode(impl_key, false);
            }
            _ => {}
        }
        true
    }

    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    fn check_clipboard_file_context(&self) {
        let enabled = *self.handler.server_file_transfer_enabled.read().unwrap()
            && self.handler.lc.read().unwrap().enable_file_copy_paste.v;
        ContextSend::enable(enabled);
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_cliprdr_msg(
        &mut self,
        clip: hbb_common::message_proto::Cliprdr,
        _peer: &mut Stream,
    ) {
        let allowed = {
            let lc = self.handler.lc.read().unwrap();
            takes_file_clipboard(
                &clip,
                self.is_connected,
                lc.conn_type,
                lc.view_only.v,
                lc.enable_file_copy_paste.v,
                *self.handler.server_file_transfer_enabled.read().unwrap(),
            )
        };
        if !allowed {
            log::debug!("Discarding a file clipboard message this session doesn't take");
            return;
        }
        log::debug!("handling cliprdr msg from server peer");
        #[cfg(feature = "flutter")]
        if let Some(hbb_common::message_proto::cliprdr::Union::FormatList(_)) = &clip.union {
            if self.client_conn_id
                != clipboard::get_client_conn_id(&crate::flutter::get_cur_peer_id()).unwrap_or(0)
            {
                return;
            }
        }

        let Some(clip) = crate::clipboard_file::msg_2_clip(clip) else {
            log::warn!("failed to decode cliprdr msg from server peer");
            return;
        };

        let is_stopping_allowed = clip.is_beginning_message();
        let file_transfer_enabled = self.handler.is_file_clipboard_required();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
                "Process clipboard message from server peer, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
                stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            #[cfg(any(
                target_os = "windows",
                all(target_os = "macos", feature = "unix-file-copy-paste")
            ))]
            if let Err(e) = ContextSend::make_sure_enabled() {
                log::error!("failed to restart clipboard context: {}", e);
            };
            #[cfg(target_os = "windows")]
            {
                let _ = ContextSend::proc(|context| -> ResultType<()> {
                    context
                        .server_clip_file(self.client_conn_id, clip)
                        .map_err(|e| e.into())
                });
            }
            #[cfg(feature = "unix-file-copy-paste")]
            if crate::is_support_file_copy_paste_num(self.handler.lc.read().unwrap().version) {
                let mut out_msgs = vec![];

                #[cfg(target_os = "macos")]
                if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                    if let Err(e) = ContextSend::proc(|context| -> ResultType<()> {
                        context
                            .server_clip_file(self.client_conn_id, clip)
                            .map_err(|e| e.into())
                    }) {
                        log::error!("failed to handle cliprdr msg: {}", e);
                    }
                } else {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                #[cfg(not(target_os = "macos"))]
                {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                for msg in out_msgs.into_iter() {
                    allow_err!(_peer.send(&msg).await);
                }
            }
        }
    }

    fn new_video_thread(&mut self, display: usize) {
        let video_queue = Arc::new(RwLock::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE)));
        let (video_sender, video_receiver) = std::sync::mpsc::channel::<MediaData>();
        let decode_fps = Arc::new(RwLock::new(None));
        let frame_count = Arc::new(RwLock::new(0));
        let discard_queue = Arc::new(RwLock::new(false));
        let video_thread = VideoThread {
            video_queue: video_queue.clone(),
            video_sender,
            decode_fps: decode_fps.clone(),
            frame_count: frame_count.clone(),
            fps_control: Default::default(),
            discard_queue: discard_queue.clone(),
        };
        let handler = self.handler.ui_handler.clone();
        crate::client::start_video_thread(
            self.handler.clone(),
            video_receiver,
            video_queue,
            decode_fps,
            self.chroma.clone(),
            discard_queue,
            move |display: usize,
                  data: &mut scrap::ImageRgb,
                  _texture: *mut c_void,
                  pixelbuffer: bool| {
                *frame_count.write().unwrap() += 1;
                if pixelbuffer {
                    handler.on_rgba(display, data);
                } else {
                    #[cfg(all(feature = "vram", feature = "flutter"))]
                    handler.on_texture(display, _texture);
                }
            },
        );
        self.video_threads.insert(display, video_thread);
        if self.video_threads.len() == 1 {
            let auto_record =
                LocalConfig::get_bool_option(config::keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING);
            // The first time a display is shown for this session, honour the
            // auto-record option (even if earlier connection attempts failed
            // before any display came up). On a later first-display event (a
            // real reconnect after a session was shown) keep the state the
            // viewer had, so a dropped connection resumes a running recording
            // into a new file instead of silently ending it.
            // `update_record_state` then starts a fresh record attempt and
            // re-emits `record_status`, so the button comes back.
            {
                let mut lc = self.handler.lc.write().unwrap();
                lc.record_state =
                    initial_record_state(lc.record_state_applied, lc.record_state, auto_record);
                lc.record_state_applied = true;
            }
            self.update_record_state();
        } else if self.record_attempt.is_some() {
            let _ = self.video_threads[&display]
                .video_sender
                .send(MediaData::RecordScreen(self.record_attempt));
        }
    }

    fn update_record_state(&mut self) {
        // state
        let permission = self.handler.lc.read().unwrap().record_permission;
        if !permission {
            self.handler.lc.write().unwrap().record_state = false;
        }
        let state = self.handler.lc.read().unwrap().record_state;
        let start = state && permission;
        if self.record_attempt.is_some() == start {
            // Retry just the failed displays, without splitting the other files.
            for display in self.failed_recordings.drain(..) {
                if let Some(thread) = self.video_threads.get(&display) {
                    let _ = thread
                        .video_sender
                        .send(MediaData::RecordScreen(self.record_attempt));
                }
            }
            return;
        }
        self.record_attempt = start.then(uuid::Uuid::new_v4);
        self.failed_recordings.clear();
        log::info!("record screen start: {start}");
        for v in self.video_threads.values() {
            let _ = v
                .video_sender
                .send(MediaData::RecordScreen(self.record_attempt));
        }
        self.handler.update_record_status(start);
        // update remote
        let mut misc = Misc::new();
        misc.set_client_record_status(start);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.sender.send(Data::Message(msg)).ok();
    }
}

/// The recording state to apply when a display comes up. Before the session
/// has ever applied it (`already_applied` false), follow the auto-record
/// option. Once it has (a real reconnect after a session was shown), keep
/// what the viewer had, so a recording that was running resumes instead of
/// ending silently when the connection drops.
fn initial_record_state(already_applied: bool, previous: bool, auto_record: bool) -> bool {
    if already_applied {
        previous
    } else {
        auto_record
    }
}

struct RemoveJob {
    files: Vec<FileEntry>,
    path: String,
    sep: &'static str,
    is_remote: bool,
    no_confirm: bool,
    last_update_job_status: Instant,
}

impl RemoveJob {
    fn new(files: Vec<FileEntry>, path: String, sep: &'static str, is_remote: bool) -> Self {
        Self {
            files,
            path,
            sep,
            is_remote,
            no_confirm: false,
            last_update_job_status: Instant::now(),
        }
    }

    pub fn _gen_meta(&self) -> RemoveJobMeta {
        RemoveJobMeta {
            path: self.path.clone(),
            is_remote: self.is_remote,
            no_confirm: self.no_confirm,
        }
    }
}

#[derive(Debug, Default)]
struct FpsControl {
    refresh_times: usize,
    last_refresh_instant: Option<Instant>,
    idle_counter: usize,
    inactive_counter: usize,
}

struct VideoThread {
    video_queue: Arc<RwLock<ArrayQueue<VideoFrame>>>,
    video_sender: MediaSender,
    decode_fps: Arc<RwLock<Option<usize>>>,
    frame_count: Arc<RwLock<usize>>,
    discard_queue: Arc<RwLock<bool>>,
    fps_control: FpsControl,
}

impl Drop for VideoThread {
    fn drop(&mut self) {
        // since channels are buffered, messages sent before the disconnect will still be properly received.
        *self.discard_queue.write().unwrap() = true;
    }
}

#[cfg(test)]
#[cfg(feature = "flutter")]
mod tests {
    use super::*;
    use crate::flutter::FlutterHandler;

    /// A round's `Remote` over a loopback pair, before any login: what it sends to `peer`
    /// arrives at `far`.
    async fn remote_and_peer() -> (Remote<FlutterHandler>, Stream, Stream) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer, accepted) = tokio::join!(
            hbb_common::socket_client::connect_tcp(addr.to_string(), 3000),
            listener.accept()
        );
        let (accepted, far_addr) = accepted.unwrap();
        let far = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, far_addr));
        let (sender, receiver) = mpsc::unbounded_channel::<Data>();
        let remote = Remote::new(Session::<FlutterHandler>::default(), receiver, sender);
        (remote, peer.unwrap(), far)
    }

    #[tokio::test]
    async fn failed_recording_stops_both_indicators_but_not_a_later_attempt() {
        let (mut remote, mut peer, _) = remote_and_peer().await;
        remote.handler.lc.write().unwrap().record_permission = true;
        remote
            .handle_msg_from_ui(Data::RecordScreen(true), &mut peer)
            .await;
        let failure = Data::RecordFailed(remote.record_attempt.unwrap(), 0, "videos".into());
        remote.handle_msg_from_ui(failure.clone(), &mut peer).await;
        assert!(!remote.handler.is_recording());
        for expected in [true, false] {
            let Data::Message(msg) = remote.receiver.try_recv().unwrap() else {
                panic!("expected recording status");
            };
            assert!(matches!(
                msg.misc().union,
                Some(misc::Union::ClientRecordStatus(value)) if value == expected
            ));
        }
        remote
            .handle_msg_from_ui(Data::RecordScreen(true), &mut peer)
            .await;
        remote.handle_msg_from_ui(failure, &mut peer).await;
        assert!(remote.handler.is_recording());
    }

    async fn arrives(far: &mut Stream) -> bool {
        matches!(hbb_common::timeout(300, far.next()).await, Ok(Some(Ok(_))))
    }

    fn clipboard() -> Data {
        let mut msg = Message::new();
        msg.set_clipboard(Clipboard {
            content: b"copied while this login was pending".to_vec().into(),
            ..Default::default()
        });
        Data::Message(msg)
    }

    fn auth_2fa() -> Data {
        let mut msg = Message::new();
        msg.set_auth_2fa(Auth2FA {
            code: "123456".to_owned(),
            ..Default::default()
        });
        Data::Message(msg)
    }

    // A clipboard queued before this round's login stays here; what the login itself sends
    // through the same queue does not.
    #[tokio::test]
    async fn a_clipboard_queued_before_this_rounds_login_is_dropped() {
        let (mut remote, mut peer, mut far) = remote_and_peer().await;
        assert!(!remote.is_connected);
        assert!(remote.handle_msg_from_ui(clipboard(), &mut peer).await);
        assert!(
            !arrives(&mut far).await,
            "a clipboard went out before the login"
        );
        assert!(remote.handle_msg_from_ui(auth_2fa(), &mut peer).await);
        assert!(arrives(&mut far).await, "the 2FA code was held back");

        remote.is_connected = true;
        assert!(remote.handle_msg_from_ui(clipboard(), &mut peer).await);
        assert!(
            arrives(&mut far).await,
            "a clipboard after the login was held back"
        );
    }

    #[cfg(not(target_os = "ios"))]
    mod transfer_cut_tests {
        use super::*;
        use hbb_common::{
            config::TransferSerde,
            fs::{self, JobType, TransferJobMeta},
            message_proto::{file_action, file_response, message, Message},
            protobuf::Message as ProtoMessage,
        };
        use std::collections::BTreeMap;
        use std::path::Path;

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(prefix: &str) -> Self {
                let path = std::env::temp_dir()
                    .join(format!("nd-{prefix}-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }

        fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
            (0..len)
                .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)).wrapping_add((i >> 8) as u8))
                .collect()
        }

        fn populate_source(dir: &Path) {
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("a.bin"), pattern_bytes(150_000, 1)).unwrap();
            std::fs::write(dir.join("sub/b.bin"), pattern_bytes(280_000, 2)).unwrap();
            std::fs::write(dir.join("c.bin"), pattern_bytes(40_000, 3)).unwrap();
            std::fs::write(dir.join("empty.bin"), b"").unwrap();
        }

        fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
            fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
                for entry in std::fs::read_dir(dir).unwrap() {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    if path.is_dir() {
                        walk(base, &path, out);
                    } else {
                        let rel = path
                            .strip_prefix(base)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        out.insert(rel, std::fs::read(&path).unwrap());
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(root, root, &mut out);
            out
        }

        fn assert_trees_equal_byte_for_byte(src: &Path, dst: &Path, label: &str) {
            let expected = snapshot_tree(src);
            let actual = snapshot_tree(dst);
            let expected_keys: Vec<_> = expected.keys().cloned().collect();
            let actual_keys: Vec<_> = actual.keys().cloned().collect();
            assert_eq!(actual_keys, expected_keys, "file set mismatch at {label}");
            for (name, want) in expected {
                let got = &actual[&name];
                assert_eq!(
                    got.len(),
                    want.len(),
                    "size mismatch for {name} at {label}"
                );
                assert_eq!(got, &want, "byte mismatch for {name} at {label}");
            }
        }

        async fn connected_remote() -> (Remote<FlutterHandler>, Stream, Stream) {
            let (mut remote, peer, far) = remote_and_peer().await;
            remote.is_connected = true;
            remote.device_goes_on = true;
            remote.handler.lc.write().unwrap().version =
                hbb_common::get_version_number("1.8.0");
            (remote, peer, far)
        }

        async fn handle_server_download_msg(
            bytes: &[u8],
            far: &mut Stream,
            read_jobs: &mut Vec<fs::TransferJob>,
        ) -> bool {
            let Ok(msg) = Message::parse_from_bytes(bytes) else {
                return false;
            };
            let Some(message::Union::FileAction(fa)) = msg.union else {
                return false;
            };
            match fa.union {
                Some(file_action::Union::Send(s)) => {
                    let mut job = fs::TransferJob::new_read(
                        s.id,
                        JobType::Generic,
                        String::new(),
                        fs::DataSource::FilePath(PathBuf::from(&s.path)),
                        s.file_num,
                        s.include_hidden,
                        true,
                        true,
                    )
                    .unwrap();
                    job.skip_unreadable = s.skip_unreadable;
                    let files = job.files().clone();
                    far.send(&fs::new_dir(s.id, s.path, files)).await.unwrap();
                    read_jobs.push(job);
                    false
                }
                Some(file_action::Union::SendConfirm(r)) => {
                    if let Some(job) = fs::get_job(r.id, read_jobs) {
                        job.confirm(&r).await;
                    }
                    false
                }
                Some(file_action::Union::NdContentHash(r)) => {
                    if let Some(job) = fs::get_job(r.id, read_jobs) {
                        let answer = job.answer_content_hash(&r).await;
                        far.send(&answer).await.unwrap();
                    }
                    false
                }
                Some(file_action::Union::Cancel(c)) => {
                    let _ = fs::remove_job(c.id, read_jobs);
                    true
                }
                _ => false,
            }
        }

        /// Runs a download until completion or until `cut_after` steps elapse.
        /// Returns `(steps_run, saved_state, server_cancelled)`.
        async fn drive_download(
            src: &Path,
            dst: &Path,
            job_id: i32,
            saved: Option<TransferSerde>,
            cut_after: Option<usize>,
        ) -> (usize, TransferSerde, bool) {
            let (mut remote, mut peer, mut far) = connected_remote().await;
            let src_s = src.to_string_lossy().to_string();
            let dst_s = dst.to_string_lossy().to_string();
            if let Some(s) = saved {
                let meta: TransferJobMeta =
                    serde_json::from_str(&s.write_jobs[0]).unwrap();
                remote
                    .handle_msg_from_ui(Data::RestoreJobs(s), &mut peer)
                    .await;
                remote
                    .handle_msg_from_ui(
                        Data::AddJob((
                            job_id,
                            JobType::Generic,
                            meta.remote,
                            meta.to,
                            meta.file_num,
                            meta.show_hidden,
                            meta.is_remote,
                        )),
                        &mut peer,
                    )
                    .await;
                remote
                    .handle_msg_from_ui(Data::ResumeJob((job_id, true)), &mut peer)
                    .await;
            } else {
                remote
                    .handle_msg_from_ui(
                        Data::SendFiles((
                            job_id,
                            JobType::Generic,
                            src_s,
                            dst_s,
                            0,
                            true,
                            true,
                        )),
                        &mut peer,
                    )
                    .await;
            }

            let mut server_read_jobs: Vec<fs::TransferJob> = Vec::new();
            let mut steps = 0usize;
            let mut cancelled = false;
            loop {
                if cut_after.is_some_and(|limit| steps >= limit) {
                    break;
                }
                if remote.write_jobs.is_empty() && server_read_jobs.is_empty() {
                    break;
                }
                assert!(steps < 500, "download stalled after {steps} steps");

                let mut progressed = false;
                if let Ok(d) = remote.receiver.try_recv() {
                    remote.handle_msg_from_ui(d, &mut peer).await;
                    steps += 1;
                    progressed = true;
                } else if let Ok(Some(Ok(bytes))) = hbb_common::timeout(2, peer.next()).await {
                    remote.handle_msg_from_peer(&bytes, &mut peer).await;
                    steps += 1;
                    progressed = true;
                } else if let Ok(Some(Ok(bytes))) = hbb_common::timeout(2, far.next()).await {
                    if handle_server_download_msg(&bytes, &mut far, &mut server_read_jobs).await {
                        cancelled = true;
                    }
                    steps += 1;
                    progressed = true;
                } else if server_read_jobs
                    .iter()
                    .any(|j| !j.file_is_waiting() || j.file_confirmed())
                {
                    fs::handle_read_jobs(&mut server_read_jobs, &mut far)
                        .await
                        .unwrap();
                    steps += 1;
                    progressed = true;
                }

                if !progressed {
                    tokio::select! {
                        Some(d) = remote.receiver.recv() => {
                            remote.handle_msg_from_ui(d, &mut peer).await;
                            steps += 1;
                        }
                        Some(Ok(bytes)) = peer.next() => {
                            remote.handle_msg_from_peer(&bytes, &mut peer).await;
                            steps += 1;
                        }
                        Some(Ok(bytes)) = far.next() => {
                            if handle_server_download_msg(&bytes, &mut far, &mut server_read_jobs).await {
                                cancelled = true;
                            }
                            steps += 1;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {
                            panic!("download timed out at step {steps}");
                        }
                    }
                }
            }
            let metas = remote.snapshot_transfer_metas();
            (steps, metas, cancelled)
        }

        async fn forward_upload_msg_to_cm(
            bytes: &[u8],
            write_jobs: &mut Vec<fs::TransferJob>,
            read_jobs: &mut Vec<fs::TransferJob>,
            tx: &mpsc::UnboundedSender<crate::ipc::Data>,
            legacy_server_resume: bool,
        ) {
            let Ok(msg) = Message::parse_from_bytes(bytes) else {
                return;
            };
            match msg.union {
                Some(message::Union::FileAction(fa)) => match fa.union {
                    Some(file_action::Union::Receive(r)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::NewWrite {
                                path: r.path,
                                id: r.id,
                                file_num: r.file_num,
                                files: r
                                    .files
                                    .into_iter()
                                    .map(|f| (f.name, f.modified_time))
                                    .collect(),
                                overwrite_detection: true,
                                total_size: r.total_size,
                                conn_id: 1,
                            },
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    Some(file_action::Union::SendConfirm(r)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::SendConfirm(r.write_to_bytes().unwrap()),
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    Some(file_action::Union::Cancel(c)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::CancelWrite { id: c.id },
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    _ => {}
                },
                Some(message::Union::FileResponse(fr)) => match fr.union {
                    Some(file_response::Union::Digest(d)) => {
                        if legacy_server_resume {
                            // Simulate an older 1.8.0 server that checks resume
                            // even when write_job.file_num() != d.file_num.
                            if let Some(job) = fs::get_job(d.id, write_jobs) {
                                if let (fs::DataSource::FilePath(p), Some(file)) =
                                    (&job.data_source, job.files().get(d.file_num as usize))
                                {
                                    let path = get_string(&fs::TransferJob::join(p, &file.name));
                                    let digest = FileTransferDigest {
                                        id: d.id,
                                        file_num: d.file_num,
                                        last_modified: d.last_modified,
                                        file_size: d.file_size,
                                        nd_content_hash: false,
                                        ..Default::default()
                                    };
                                    job.set_digest(d.file_size, d.last_modified);
                                    let found = fs::is_write_need_confirmation(
                                        d.is_resume,
                                        &path,
                                        &digest,
                                    )
                                    .unwrap();
                                    let reply = match found {
                                        fs::DigestCheckResult::NeedConfirm(mut nd) => {
                                            nd.is_upload = true;
                                            let mut fr = FileResponse::new();
                                            fr.set_digest(nd);
                                            let mut out = Message::new();
                                            out.set_file_response(fr);
                                            out
                                        }
                                        fs::DigestCheckResult::IsSame => new_send_confirm(
                                            FileTransferSendConfirmRequest {
                                                id: d.id,
                                                file_num: d.file_num,
                                                union: Some(
                                                    file_transfer_send_confirm_request::Union::Skip(
                                                        true,
                                                    ),
                                                ),
                                                ..Default::default()
                                            },
                                        ),
                                        fs::DigestCheckResult::NoSuchFile => new_send_confirm(
                                            FileTransferSendConfirmRequest {
                                                id: d.id,
                                                file_num: d.file_num,
                                                union: Some(
                                                    file_transfer_send_confirm_request::Union::OffsetBlk(0),
                                                ),
                                                ..Default::default()
                                            },
                                        ),
                                    };
                                    tx.send(crate::ipc::Data::RawMessage(
                                        reply.write_to_bytes().unwrap(),
                                    ))
                                    .ok();
                                }
                            }
                        } else {
                            crate::ui_cm_interface::handle_fs(
                                crate::ipc::FS::CheckDigest {
                                    id: d.id,
                                    file_num: d.file_num,
                                    file_size: d.file_size,
                                    last_modified: d.last_modified,
                                    is_upload: true,
                                    is_resume: d.is_resume,
                                    content_hash: d.nd_content_hash,
                                },
                                write_jobs,
                                read_jobs,
                                tx,
                                None,
                                1,
                            )
                            .await;
                        }
                    }
                    Some(file_response::Union::NdContentHash(h)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::ContentHash(h.write_to_bytes().unwrap()),
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    Some(file_response::Union::Block(b)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::WriteBlock {
                                id: b.id,
                                file_num: b.file_num,
                                data: b.data,
                                compressed: b.compressed,
                            },
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    Some(file_response::Union::Done(d)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::WriteDone {
                                id: d.id,
                                file_num: d.file_num,
                            },
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    Some(file_response::Union::Error(e)) => {
                        crate::ui_cm_interface::handle_fs(
                            crate::ipc::FS::WriteError {
                                id: e.id,
                                file_num: e.file_num,
                                err: e.error,
                            },
                            write_jobs,
                            read_jobs,
                            tx,
                            None,
                            1,
                        )
                        .await;
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        /// Runs an upload until completion or until `cut_after` steps elapse.
        /// Returns `(steps_run, saved_state, restore_rejected)`.
        async fn drive_upload(
            src: &Path,
            dst: &Path,
            job_id: i32,
            saved: Option<TransferSerde>,
            cut_after: Option<usize>,
            legacy_server_resume: bool,
        ) -> (usize, TransferSerde, bool) {
            let (mut remote, mut peer, mut far) = connected_remote().await;
            let src_s = src.to_string_lossy().to_string();
            let dst_s = dst.to_string_lossy().to_string();
            if let Some(s) = saved {
                let meta: TransferJobMeta = serde_json::from_str(&s.read_jobs[0]).unwrap();
                remote
                    .handle_msg_from_ui(Data::RestoreJobs(s), &mut peer)
                    .await;
                remote
                    .handle_msg_from_ui(
                        Data::AddJob((
                            job_id,
                            JobType::Generic,
                            meta.to,
                            meta.remote,
                            meta.file_num,
                            meta.show_hidden,
                            meta.is_remote,
                        )),
                        &mut peer,
                    )
                    .await;
                if remote.read_jobs.is_empty() {
                    return (0, remote.snapshot_transfer_metas(), true);
                }
                remote
                    .handle_msg_from_ui(Data::ResumeJob((job_id, false)), &mut peer)
                    .await;
            } else {
                remote
                    .handle_msg_from_ui(
                        Data::SendFiles((
                            job_id,
                            JobType::Generic,
                            src_s,
                            dst_s,
                            0,
                            true,
                            false,
                        )),
                        &mut peer,
                    )
                    .await;
            }

            let mut server_write_jobs: Vec<fs::TransferJob> = Vec::new();
            let mut server_read_jobs: Vec<fs::TransferJob> = Vec::new();
            let (cm_tx, mut cm_rx) = mpsc::unbounded_channel::<crate::ipc::Data>();
            let mut steps = 0usize;
            let mut saw_done = false;
            loop {
                if cut_after.is_some_and(|limit| steps >= limit) {
                    break;
                }
                if saw_done
                    && remote.read_jobs.is_empty()
                    && server_write_jobs.is_empty()
                    && remote.resumes.awaiting_upload_done().next().is_none()
                {
                    break;
                }
                assert!(steps < 600, "upload stalled after {steps} steps");

                let mut progressed = false;
                if let Ok(d) = remote.receiver.try_recv() {
                    remote.handle_msg_from_ui(d, &mut peer).await;
                    steps += 1;
                    progressed = true;
                } else if let Ok(ipc_msg) = cm_rx.try_recv() {
                    if let crate::ipc::Data::RawMessage(bytes) = ipc_msg {
                        if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                            if matches!(
                                msg.union,
                                Some(message::Union::FileResponse(ref fr))
                                    if matches!(fr.union, Some(file_response::Union::Done(_)))
                            ) {
                                saw_done = true;
                            }
                            far.send(&msg).await.unwrap();
                        }
                    }
                    steps += 1;
                    progressed = true;
                } else if let Ok(Some(Ok(bytes))) = hbb_common::timeout(2, peer.next()).await {
                    remote.handle_msg_from_peer(&bytes, &mut peer).await;
                    steps += 1;
                    progressed = true;
                } else if let Ok(Some(Ok(bytes))) = hbb_common::timeout(2, far.next()).await {
                    forward_upload_msg_to_cm(
                        &bytes,
                        &mut server_write_jobs,
                        &mut server_read_jobs,
                        &cm_tx,
                        legacy_server_resume,
                    )
                    .await;
                    steps += 1;
                    progressed = true;
                } else if remote
                    .read_jobs
                    .iter()
                    .any(|j| !j.is_last_job && (!j.file_is_waiting() || j.file_confirmed()))
                {
                    remote.tick_read_jobs(&mut peer).await.unwrap();
                    steps += 1;
                    progressed = true;
                }

                if !progressed {
                    tokio::select! {
                        Some(d) = remote.receiver.recv() => {
                            remote.handle_msg_from_ui(d, &mut peer).await;
                            steps += 1;
                        }
                        Some(ipc_msg) = cm_rx.recv() => {
                            if let crate::ipc::Data::RawMessage(bytes) = ipc_msg {
                                if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                                    if matches!(
                                        msg.union,
                                        Some(message::Union::FileResponse(ref fr))
                                            if matches!(fr.union, Some(file_response::Union::Done(_)))
                                    ) {
                                        saw_done = true;
                                    }
                                    far.send(&msg).await.unwrap();
                                }
                            }
                            steps += 1;
                        }
                        Some(Ok(bytes)) = peer.next() => {
                            remote.handle_msg_from_peer(&bytes, &mut peer).await;
                            steps += 1;
                        }
                        Some(Ok(bytes)) = far.next() => {
                            forward_upload_msg_to_cm(
                                &bytes,
                                &mut server_write_jobs,
                                &mut server_read_jobs,
                                &cm_tx,
                                legacy_server_resume,
                            )
                            .await;
                            steps += 1;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {
                            panic!("upload timed out at step {steps}");
                        }
                    }
                }
            }
            let metas = remote.snapshot_transfer_metas();
            (steps, metas, false)
        }

        #[tokio::test]
        async fn download_resumes_byte_for_byte_across_cuts_at_every_step() {
            let root = TempDir::new("dl-cut");
            let src = root.0.join("src");
            let baseline_dst = root.0.join("baseline");
            populate_source(&src);
            std::fs::create_dir_all(&baseline_dst).unwrap();

            let (total_steps, _, _) = drive_download(&src, &baseline_dst, 1, None, None).await;
            assert!(total_steps > 10, "expected multi-step transfer, got {total_steps}");
            assert_trees_equal_byte_for_byte(&src, &baseline_dst, "baseline");

            for cut in 1..total_steps {
                let dst = root.0.join(format!("cut-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) = drive_download(&src, &dst, 1, None, Some(cut)).await;
                if !saved.write_jobs.is_empty() {
                    let (_, after, cancelled) =
                        drive_download(&src, &dst, 2, Some(saved), None).await;
                    assert!(!cancelled, "download unexpectedly cancelled at cut {cut}");
                    assert!(after.write_jobs.is_empty(), "download left job at cut {cut}");
                }
                assert_trees_equal_byte_for_byte(&src, &dst, &format!("download cut {cut}"));
            }
        }

        #[tokio::test]
        async fn upload_resumes_byte_for_byte_across_cuts_at_every_step() {
            let root = TempDir::new("ul-cut");
            let src = root.0.join("src");
            let baseline_dst = root.0.join("baseline");
            populate_source(&src);
            std::fs::create_dir_all(&baseline_dst).unwrap();

            let (total_steps, _, _) =
                drive_upload(&src, &baseline_dst, 1, None, None, false).await;
            assert!(total_steps > 10, "expected multi-step upload, got {total_steps}");
            assert_trees_equal_byte_for_byte(&src, &baseline_dst, "baseline");

            for cut in 1..total_steps {
                let dst = root.0.join(format!("cut-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) =
                    drive_upload(&src, &dst, 1, None, Some(cut), false).await;
                if !saved.read_jobs.is_empty() {
                    let (_, after, rejected) =
                        drive_upload(&src, &dst, 2, Some(saved), None, false).await;
                    assert!(!rejected, "upload unexpectedly rejected at cut {cut}");
                    assert!(after.read_jobs.is_empty(), "upload left job at cut {cut}");
                }
                assert_trees_equal_byte_for_byte(&src, &dst, &format!("upload cut {cut}"));
            }

            // Single-file upload cut at every step (including after WriteDone is
            // sent and after the server has renamed the file).
            let single_src = root.0.join("single.bin");
            let single_bytes = pattern_bytes(200_000, 9);
            std::fs::write(&single_src, &single_bytes).unwrap();
            let base_dir = root.0.join("single-base");
            std::fs::create_dir_all(&base_dir).unwrap();
            let base_dst = base_dir.join("single.bin");
            let (single_steps, _, _) =
                drive_upload(&single_src, &base_dst, 10, None, None, false).await;
            assert!(single_steps > 4, "expected multi-step single upload");
            assert_eq!(std::fs::read(&base_dst).unwrap(), single_bytes);
            for cut in 1..single_steps {
                let dir = root.0.join(format!("single-cut-{cut}"));
                std::fs::create_dir_all(&dir).unwrap();
                let dst = dir.join("single.bin");
                let (_, saved, _) =
                    drive_upload(&single_src, &dst, 10, None, Some(cut), false).await;
                if !saved.read_jobs.is_empty() {
                    let (_, after, rejected) =
                        drive_upload(&single_src, &dst, 11, Some(saved), None, false).await;
                    assert!(!rejected, "single upload rejected at cut {cut}");
                    assert!(after.read_jobs.is_empty(), "single upload left job at cut {cut}");
                }
                let tree = snapshot_tree(&dir);
                assert_eq!(
                    tree.keys().cloned().collect::<Vec<_>>(),
                    vec!["single.bin".to_string()],
                    "single upload leftover files at cut {cut}"
                );
                assert_eq!(tree["single.bin"], single_bytes, "single upload bytes at cut {cut}");
            }
        }

        // Hashing a large folder takes longer than sending a block.
        #[tokio::test]
        async fn an_upload_hashes_its_folder_only_once() {
            let root = TempDir::new("ul-once");
            let src = root.0.join("src");
            let dst = root.0.join("dst");
            populate_source(&src);
            std::fs::create_dir_all(&dst).unwrap();
            let hashed = &transfer_resume::LISTINGS_HASHED;
            hashed.with(|n| n.set(0));
            drive_upload(&src, &dst, 1, None, None, false).await;
            assert_trees_equal_byte_for_byte(&src, &dst, "upload");
            assert_eq!(hashed.with(|n| n.get()), 1);
        }

        #[tokio::test]
        async fn changed_folder_stops_resumed_transfer_and_legacy_fallback_keeps_all_bytes() {
            // Download: cut after file 1 is mid-transfer (file_num > 0).
            let root = TempDir::new("dl-changed");
            let src = root.0.join("src");
            populate_source(&src);
            let files = fs::get_recursive_files(&src.to_string_lossy(), true).unwrap();
            assert_eq!(files.len(), 4);
            let first_name = files[0].name.clone();

            let mut saved_at_mid = None;
            let mut dst_at_mid = None;
            for cut in 1..80 {
                let dst = root.0.join(format!("find-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) = drive_download(&src, &dst, 1, None, Some(cut)).await;
                if let Some(json) = saved.write_jobs.first() {
                    let meta: TransferJobMeta = serde_json::from_str(json).unwrap();
                    let partial_exists = snapshot_tree(&dst)
                        .keys()
                        .any(|k| k.ends_with(".download"));
                    if meta.file_num >= 1 && partial_exists {
                        saved_at_mid = Some(saved);
                        dst_at_mid = Some(dst);
                        break;
                    }
                }
            }
            let saved = saved_at_mid.expect("did not reach mid-transfer download cut");
            let dst = dst_at_mid.unwrap();

            // 1. Removing the first file stops the resumed download and cancels it.
            let changed_src = root.0.join("src-changed");
            populate_source(&changed_src);
            std::fs::remove_file(changed_src.join(&first_name)).unwrap();
            let mut changed_saved = saved.clone();
            let mut val: serde_json::Value =
                serde_json::from_str(&changed_saved.write_jobs[0]).unwrap();
            val["remote"] = serde_json::json!(changed_src.to_string_lossy().to_string());
            changed_saved.write_jobs[0] = val.to_string();
            let (_, after_changed, cancelled) =
                drive_download(&changed_src, &dst, 2, Some(changed_saved), None).await;
            assert!(cancelled, "resumed download of changed folder must cancel");
            assert!(after_changed.write_jobs.is_empty());

            // 2. Legacy 1.8.0 snapshot (no listing) falls back to file 0 and must
            //    not truncate the already-partial later file.
            let mut legacy = saved.clone();
            let meta: TransferJobMeta = serde_json::from_str(&legacy.write_jobs[0]).unwrap();
            legacy.write_jobs[0] = serde_json::to_string(&meta).unwrap();
            // Remove the already-finished first file so file 0 re-downloads before
            // reaching the partial .download of file 1.
            std::fs::remove_file(dst.join(&first_name)).ok();
            let (_, after_legacy, cancelled) =
                drive_download(&src, &dst, 3, Some(legacy), None).await;
            assert!(!cancelled);
            assert!(after_legacy.write_jobs.is_empty());
            assert_trees_equal_byte_for_byte(&src, &dst, "legacy download fallback");

            // Upload: cut after file 1 has a partial .download on the peer.
            let mut ul_saved = None;
            let mut ul_dst = None;
            for cut in 1..120 {
                let dst = root.0.join(format!("ul-find-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) =
                    drive_upload(&src, &dst, 1, None, Some(cut), false).await;
                let tree = snapshot_tree(&dst);
                let has_first = tree.contains_key(&first_name);
                let has_second_partial = tree
                    .keys()
                    .any(|k| k.ends_with(".download") && !k.starts_with(&first_name));
                if has_first && has_second_partial && !saved.read_jobs.is_empty() {
                    ul_saved = Some(saved);
                    ul_dst = Some(dst);
                    break;
                }
            }
            let ul_saved = ul_saved.expect("did not reach mid-transfer upload cut");
            let ul_dst = ul_dst.unwrap();

            // 3. Changing a file in the upload folder rejects AddJob when file_num > 0.
            let mut ul_saved_gt0 = None;
            for cut in 1..200 {
                let dst = root.0.join(format!("ul-gt0-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) =
                    drive_upload(&src, &dst, 1, None, Some(cut), false).await;
                if let Some(json) = saved.read_jobs.first() {
                    let meta: TransferJobMeta = serde_json::from_str(json).unwrap();
                    if meta.file_num >= 1 {
                        ul_saved_gt0 = Some((saved, dst));
                        break;
                    }
                }
            }
            let (ul_gt0, ul_gt0_dst) =
                ul_saved_gt0.expect("did not reach upload cut with file_num >= 1");
            let mut mutated = ul_gt0;
            let mutated_src = root.0.join("ul-mutated");
            populate_source(&mutated_src);
            std::fs::write(mutated_src.join(&first_name), b"changed").unwrap();
            let mut val: serde_json::Value =
                serde_json::from_str(&mutated.read_jobs[0]).unwrap();
            val["to"] = serde_json::json!(mutated_src.to_string_lossy().to_string());
            mutated.read_jobs[0] = val.to_string();
            let (_, _, rejected) =
                drive_upload(&mutated_src, &ul_gt0_dst, 2, Some(mutated), None, false).await;
            assert!(rejected, "resumed upload of changed folder must be rejected");

            // 4. Legacy 1.8.0 upload snapshot against an older 1.8.0 server:
            //    file 0 re-uploads while file 1 has a partial .download; file 1 must
            //    still arrive byte-for-byte intact.
            let mut ul_legacy = ul_saved;
            let mut meta: TransferJobMeta =
                serde_json::from_str(&ul_legacy.read_jobs[0]).unwrap();
            meta.file_num = 1;
            ul_legacy.read_jobs[0] = serde_json::to_string(&meta).unwrap();
            std::fs::remove_file(ul_dst.join(&first_name)).ok();
            let (_, after_ul, rejected) =
                drive_upload(&src, &ul_dst, 3, Some(ul_legacy), None, true).await;
            assert!(!rejected);
            assert!(after_ul.read_jobs.is_empty());
            assert_trees_equal_byte_for_byte(&src, &ul_dst, "legacy upload fallback");
        }

        #[tokio::test]
        async fn download_retries_failed_rename_byte_for_byte_across_cuts_at_every_step() {
            let root = TempDir::new("dl-rename-cut");
            let src = root.0.join("src");
            populate_source(&src);
            let files = fs::get_recursive_files(&src.to_string_lossy(), true).unwrap();
            let first_name = files[0].name.clone();

            let make_blocker = |dst: &Path| {
                let blocker = dst.join(&first_name);
                std::fs::create_dir_all(&blocker).unwrap();
                std::fs::write(blocker.join("keep"), b"locked").unwrap();
            };

            let base_dst = root.0.join("baseline");
            std::fs::create_dir_all(&base_dst).unwrap();
            make_blocker(&base_dst);
            let (total_steps, _, _) = drive_download(&src, &base_dst, 1, None, None).await;
            assert!(total_steps > 10, "expected multi-step download, got {total_steps}");

            for cut in 1..total_steps {
                let dst = root.0.join(format!("cut-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                make_blocker(&dst);
                let (_, saved, _) = drive_download(&src, &dst, 1, None, Some(cut)).await;
                std::fs::remove_dir_all(dst.join(&first_name)).ok();
                if !saved.write_jobs.is_empty() {
                    let (_, after, cancelled) =
                        drive_download(&src, &dst, 2, Some(saved), None).await;
                    assert!(!cancelled, "download cancelled at rename-retry cut {cut}");
                    assert!(after.write_jobs.is_empty(), "download left job at cut {cut}");
                }
                assert_trees_equal_byte_for_byte(
                    &src,
                    &dst,
                    &format!("download failed-rename cut {cut}"),
                );
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn download_retries_unreadable_file_byte_for_byte_across_cuts_at_every_step() {
            use std::os::unix::fs::PermissionsExt;

            let root = TempDir::new("dl-unreadable-cut");
            let src = root.0.join("src");
            populate_source(&src);
            let files = fs::get_recursive_files(&src.to_string_lossy(), true).unwrap();
            let first_name = files[0].name.clone();
            let blocked = src.join(&first_name);

            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&blocked).is_ok() {
                // Running as root bypasses mode 0000 checks.
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).ok();
                return;
            }

            let base_dst = root.0.join("baseline");
            std::fs::create_dir_all(&base_dst).unwrap();
            let (total_steps, _, _) = drive_download(&src, &base_dst, 1, None, None).await;
            assert!(total_steps > 6, "expected multi-step download, got {total_steps}");

            for cut in 1..total_steps {
                let dst = root.0.join(format!("cut-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                let (_, saved, _) = drive_download(&src, &dst, 1, None, Some(cut)).await;
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                if !saved.write_jobs.is_empty() {
                    let (_, after, cancelled) =
                        drive_download(&src, &dst, 2, Some(saved), None).await;
                    assert!(!cancelled, "download cancelled at unreadable cut {cut}");
                    assert!(after.write_jobs.is_empty(), "download left job at cut {cut}");
                }
                assert_trees_equal_byte_for_byte(
                    &src,
                    &dst,
                    &format!("download unreadable cut {cut}"),
                );
            }

            // Even if the first file stays unreadable on reconnect, a later file
            // with a partial .download must still finish intact without truncation.
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let mut found_partial = false;
            for cut in 1..total_steps {
                let dst = root.0.join(format!("still-blocked-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                let (_, saved, _) = drive_download(&src, &dst, 1, None, Some(cut)).await;
                let has_partial = snapshot_tree(&dst)
                    .keys()
                    .any(|k| k.ends_with(".download"));
                if has_partial && !saved.write_jobs.is_empty() {
                    found_partial = true;
                    let (_, after, cancelled) =
                        drive_download(&src, &dst, 2, Some(saved), None).await;
                    assert!(!cancelled);
                    assert!(after.write_jobs.is_empty());
                    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                    let mut expected = snapshot_tree(&src);
                    expected.remove(&first_name);
                    let actual = snapshot_tree(&dst);
                    assert_eq!(actual, expected, "still-blocked download corrupted later file at cut {cut}");
                    break;
                }
            }
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).ok();
            assert!(found_partial, "did not hit partial .download while first file was blocked");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn upload_retries_unreadable_file_byte_for_byte_across_cuts_at_every_step() {
            use std::os::unix::fs::PermissionsExt;

            let root = TempDir::new("ul-unreadable-cut");
            let src = root.0.join("src");
            populate_source(&src);
            let files = fs::get_recursive_files(&src.to_string_lossy(), true).unwrap();
            let first_name = files[0].name.clone();
            let blocked = src.join(&first_name);

            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&blocked).is_ok() {
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).ok();
                return;
            }

            let base_dst = root.0.join("baseline");
            std::fs::create_dir_all(&base_dst).unwrap();
            let (total_steps, _, _) =
                drive_upload(&src, &base_dst, 1, None, None, false).await;
            assert!(total_steps > 6, "expected multi-step upload, got {total_steps}");

            for cut in 1..total_steps {
                let dst = root.0.join(format!("cut-{cut}"));
                std::fs::create_dir_all(&dst).unwrap();
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                let (_, saved, _) =
                    drive_upload(&src, &dst, 1, None, Some(cut), false).await;
                std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                if !saved.read_jobs.is_empty() {
                    let (_, after, rejected) =
                        drive_upload(&src, &dst, 2, Some(saved), None, false).await;
                    assert!(!rejected, "upload rejected at unreadable cut {cut}");
                    assert!(after.read_jobs.is_empty(), "upload left job at cut {cut}");
                }
                assert_trees_equal_byte_for_byte(
                    &src,
                    &dst,
                    &format!("upload unreadable cut {cut}"),
                );
            }
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).ok();
        }
    }
}

/// What the caller reads when the other computer turned privacy mode down:
/// its reason (where the person there allows it), or the plain decline an
/// older version sends.
fn privacy_denied_text(details: &str) -> &str {
    if details.is_empty() {
        "Peer denied"
    } else {
        details
    }
}

/// Whether this session takes clipboard contents from the other computer: a
/// remote desktop session that is let in and shares its clipboard. A file
/// transfer, a terminal, a camera or a tunnel shares none.
fn takes_clipboard(
    connected: bool,
    conn_type: ConnType,
    view_only: bool,
    clipboard_off: bool,
) -> bool {
    connected && conn_type == ConnType::DEFAULT_CONN && !view_only && !clipboard_off
}

/// Whether this session takes a file clipboard message from the other
/// computer. A message that asks for files on this computer's clipboard also
/// needs what offering them needs: View Only off, copying files on here, and
/// file transfer allowed there.
#[cfg(any(target_os = "windows", feature = "unix-file-copy-paste", test))]
fn takes_file_clipboard(
    clip: &hbb_common::message_proto::Cliprdr,
    connected: bool,
    conn_type: ConnType,
    view_only: bool,
    file_copy_paste: bool,
    file_transfer_allowed: bool,
) -> bool {
    connected
        && conn_type == ConnType::DEFAULT_CONN
        && (!crate::clipboard_file::is_file_data_request(clip)
            || (!view_only && file_copy_paste && file_transfer_allowed))
}

#[cfg(test)]
mod session_clipboard_tests {
    use super::*;
    use hbb_common::message_proto::{
        CliprdrFileContentsRequest, CliprdrMonitorReady, CliprdrServerFormatDataRequest,
    };

    const OTHER_SESSIONS: [ConnType; 5] = [
        ConnType::FILE_TRANSFER,
        ConnType::PORT_FORWARD,
        ConnType::RDP,
        ConnType::VIEW_CAMERA,
        ConnType::TERMINAL,
    ];

    #[test]
    fn only_a_remote_desktop_session_takes_clipboard_contents() {
        assert!(takes_clipboard(true, ConnType::DEFAULT_CONN, false, false));
        for conn_type in OTHER_SESSIONS {
            assert!(!takes_clipboard(true, conn_type, false, false), "{conn_type:?}");
        }
        assert!(!takes_clipboard(false, ConnType::DEFAULT_CONN, false, false));
        assert!(!takes_clipboard(true, ConnType::DEFAULT_CONN, true, false));
        assert!(!takes_clipboard(true, ConnType::DEFAULT_CONN, false, true));
    }

    #[test]
    fn files_are_handed_out_only_where_they_were_offered() {
        let mut contents = Cliprdr::new();
        contents.set_file_contents_request(CliprdrFileContentsRequest::new());
        let mut list = Cliprdr::new();
        list.set_format_data_request(CliprdrServerFormatDataRequest::new());
        for request in [&contents, &list] {
            let takes = |connected, conn_type, view_only, copy, allowed| {
                takes_file_clipboard(request, connected, conn_type, view_only, copy, allowed)
            };
            assert!(takes(true, ConnType::DEFAULT_CONN, false, true, true));
            assert!(!takes(false, ConnType::DEFAULT_CONN, false, true, true));
            assert!(!takes(true, ConnType::DEFAULT_CONN, true, true, true));
            assert!(!takes(true, ConnType::DEFAULT_CONN, false, false, true));
            assert!(!takes(true, ConnType::DEFAULT_CONN, false, true, false));
            for conn_type in OTHER_SESSIONS {
                assert!(!takes(true, conn_type, false, true, true), "{conn_type:?}");
            }
        }
    }

    #[test]
    fn other_file_clipboard_messages_need_a_remote_desktop_session() {
        let mut ready = Cliprdr::new();
        ready.set_ready(CliprdrMonitorReady::new());
        // Emptying the clipboard and the like still pass with copying files off
        assert!(takes_file_clipboard(&ready, true, ConnType::DEFAULT_CONN, true, false, false));
        for conn_type in OTHER_SESSIONS {
            assert!(!takes_file_clipboard(&ready, true, conn_type, false, true, true));
        }
    }
}

#[cfg(test)]
mod record_resume_tests {
    use super::initial_record_state;

    #[test]
    fn a_reconnect_keeps_a_running_recording_on() {
        // A real reconnect (the flag is already set because a display was
        // shown before): a running recording resumes, a stopped one stays
        // stopped, whatever the auto-record option is.
        assert!(initial_record_state(true, true, false));
        assert!(initial_record_state(true, true, true));
        assert!(!initial_record_state(true, false, false));
        assert!(!initial_record_state(true, false, true));
    }

    #[test]
    fn auto_record_still_starts_after_a_failed_first_attempt() {
        // Earlier attempts failed before any display came up, so the flag is
        // still unset and no previous state was recorded. When a display
        // finally shows, the auto-record option must still take effect.
        assert!(initial_record_state(false, false, true));
        assert!(!initial_record_state(false, false, false));
    }
}

#[cfg(test)]
mod privacy_denied_tests {
    /// A decline that says why is shown as it is; an older version's plain
    /// decline still reads as declined.
    #[test]
    fn a_privacy_decline_shows_its_reason() {
        assert_eq!(
            super::privacy_denied_text("nd-privacy-mode-off-there"),
            "nd-privacy-mode-off-there"
        );
        assert_eq!(super::privacy_denied_text(""), "Peer denied");
    }
}
