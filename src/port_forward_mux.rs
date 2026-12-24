//! A tunnel's connections in one session.
//!
//! Without it every TCP connection to a tunnel's local port sets up and logs
//! in to a session of its own (port_forward.rs). Here one session carries
//! them all as channels: the caller asks for it with `PortForward.multiplex`
//! in its login, only on an encrypted connection, and the device answers with
//! `Features.port_forward_mux`. When the answer is missing (an older app),
//! the tunnel goes on as before. The messages are RustDesk's, so it works
//! with a RustDesk app that knows them on the other side too.
//!
//! A channel has a window: what may be on its way to the other side before
//! that side has passed it on. A program that takes nothing holds up its own
//! channel at that point and no other, and what waits for the connection
//! itself is a few frames ([`FrameQueue`]), so a large download delays the
//! channels next to it by little.

use hbb_common::{
    bytes::Bytes,
    duplex::Duplex,
    log,
    protobuf::Message as _,
    tokio::{
        self,
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
        sync::{mpsc, watch, Notify},
    },
    ResultType,
};
use hbb_common::message_proto::*;
use std::sync::{Arc, Mutex};

/// On the wire and fixed forever: what the controller may have in flight on a
/// channel before `opened` brings the peer's window.
pub const INITIAL_WINDOW: u32 = 64 * 1024;
/// Also on the wire and fixed forever: the window a `data` frame costs at
/// minimum, whatever its length. It bounds the per-frame bookkeeping a peer
/// can make us hold — 1-byte frames would otherwise cost it one byte and us
/// a queue entry.
pub const MIN_FRAME_CHARGE: u32 = 64;
/// What this side lets the other have on its way on a channel. It bounds a
/// channel's speed to one window per round trip.
pub const CHANNEL_WINDOW: u32 = 1024 * 1024;
pub const MAX_FRAME: usize = 64 * 1024;
/// Cap on one framed packet once the tunnel is up: a `MAX_FRAME` data frame,
/// its protobuf envelope and the 16-byte MAC fit with room to spare. The codec
/// otherwise takes a header declaring up to 1 GiB, and the channel window is
/// only checked once the whole packet has arrived.
pub const MAX_PACKET: usize = 2 * MAX_FRAME;
pub const UPDATE_THRESHOLD: u32 = CHANNEL_WINDOW / 2;
pub const MAX_CHANNELS: usize = 256;
/// Frames of all channels that wait for the connection. Each channel waits
/// with one frame at a time and they take turns, so few are enough.
pub const DATA_QUEUE_FRAMES: usize = 4;
/// Never keep more than our own advertised window in flight, whatever the peer
/// offers.
pub const MAX_SEND_CREDIT: u32 = CHANNEL_WINDOW;

pub fn effective_window(advertised: u32) -> u32 {
    advertised.max(INITIAL_WINDOW)
}

/// For a tunnel's stream once multiplexing is agreed, on both sides.
pub fn cap_packet_size(stream: &mut hbb_common::Stream) {
    stream.set_max_packet_length(MAX_PACKET);
}

/// What a `data` frame of this length costs its channel's window.
pub fn charge(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX).max(MIN_FRAME_CHARGE)
}

/// Receiver-side accounting: the credit the peer still has, and what we have
/// drained to the local socket since the last `window_update`. Both are
/// bounded — a cumulative counter would wear out on a long transfer.
pub struct RecvWindow {
    remaining: u32,
    drained_since_update: u32,
}

impl RecvWindow {
    pub fn new(granted: u32) -> Self {
        Self {
            remaining: effective_window(granted),
            drained_since_update: 0,
        }
    }

    /// False means the peer overran the window: a protocol violation.
    pub fn accept(&mut self, len: usize) -> bool {
        match self.remaining.checked_sub(charge(len)) {
            Some(left) => {
                self.remaining = left;
                true
            }
            None => false,
        }
    }

    /// Widens the window without advertising: the grant travels in `opened`.
    pub fn grant(&mut self, n: u32) {
        self.remaining = self.remaining.saturating_add(n);
    }

    /// Returns the amount to advertise in a `window_update` once enough has
    /// been drained; the same amount is credited back.
    pub fn drained(&mut self, n: usize) -> Option<u32> {
        self.drained_since_update = self.drained_since_update.saturating_add(charge(n));
        if self.drained_since_update < UPDATE_THRESHOLD {
            return None;
        }
        let add = self.drained_since_update;
        self.drained_since_update = 0;
        self.remaining = self.remaining.saturating_add(add);
        Some(add)
    }
}

/// Sender-side credit. `take` parks until credit is available; the lock is
/// never held across an await.
pub struct SendCredit {
    credit: Mutex<u32>,
    notify: Notify,
}

impl SendCredit {
    pub fn new(initial: u32) -> Self {
        Self {
            credit: Mutex::new(initial.min(MAX_SEND_CREDIT)),
            notify: Notify::new(),
        }
    }

    /// `max` must be at least `MIN_FRAME_CHARGE` (`MAX_FRAME` is), and the
    /// caller pays `charge(bytes_read)` and refunds the rest — so this parks
    /// until a whole minimum charge is available rather than at zero.
    pub async fn take(&self, max: usize) -> usize {
        debug_assert!(max >= MIN_FRAME_CHARGE as usize);
        loop {
            {
                let mut credit = self.credit.lock().unwrap();
                if *credit >= MIN_FRAME_CHARGE {
                    let n = (*credit as usize).min(max);
                    *credit -= n as u32;
                    return n;
                }
            }
            self.notify.notified().await;
        }
    }

    pub fn add(&self, n: u32) {
        {
            let mut credit = self.credit.lock().unwrap();
            *credit = credit.saturating_add(n).min(MAX_SEND_CREDIT);
        }
        self.notify.notify_one();
    }

    /// The controller starts a channel with `INITIAL_WINDOW` of credit; when
    /// `opened` advertises the peer's real window this re-bases to it.
    pub fn raise_initial(&self, total: u32) {
        let extra = effective_window(total) - INITIAL_WINDOW;
        if extra > 0 {
            self.add(extra);
        }
    }
}

fn channel_msg(union: port_forward_channel::Union) -> Message {
    let mut ch = PortForwardChannel::new();
    ch.union = Some(union);
    let mut msg = Message::new();
    msg.set_port_forward_channel(ch);
    msg
}

pub fn open_msg(id: i32, host: &str, port: i32, window: u32) -> Message {
    channel_msg(port_forward_channel::Union::Open(PortForwardOpen {
        channel_id: id,
        host: host.to_owned(),
        port,
        window,
        ..Default::default()
    }))
}

pub fn opened_msg(id: i32, success: bool, message: &str, window: u32) -> Message {
    channel_msg(port_forward_channel::Union::Opened(PortForwardOpened {
        channel_id: id,
        success,
        message: message.to_owned(),
        window,
        ..Default::default()
    }))
}

pub fn data_msg(id: i32, data: Bytes) -> Message {
    channel_msg(port_forward_channel::Union::Data(PortForwardData {
        channel_id: id,
        data,
        ..Default::default()
    }))
}

pub fn close_msg(id: i32) -> Message {
    channel_msg(port_forward_channel::Union::Close(PortForwardClose {
        channel_id: id,
        ..Default::default()
    }))
}

pub fn window_update_msg(id: i32, add: u32) -> Message {
    channel_msg(port_forward_channel::Union::WindowUpdate(PortForwardWindowUpdate {
        channel_id: id,
        add,
        ..Default::default()
    }))
}

/// Where a channel's frames go. `window_update` bypasses bulk data; `open` is
/// not control: it rides the ordered queue so it can never arrive after the
/// channel's first `data`.
#[derive(Clone)]
pub struct FrameSink {
    data: mpsc::Sender<Message>,
    control: mpsc::UnboundedSender<Message>,
    used: Arc<Mutex<std::time::Instant>>,
}

/// The frames that wait for the connection.
pub struct FrameQueue {
    data: mpsc::Receiver<Message>,
    control: mpsc::UnboundedReceiver<Message>,
}

pub fn frame_queue() -> (FrameSink, FrameQueue) {
    let (data_tx, data) = mpsc::channel(DATA_QUEUE_FRAMES);
    let (control_tx, control) = mpsc::unbounded_channel();
    let used = Arc::new(Mutex::new(std::time::Instant::now()));
    (FrameSink { data: data_tx, control: control_tx, used }, FrameQueue { data, control })
}

fn writer_gone() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the tunnel's session is over")
}

impl FrameSink {
    /// A channel was opened, closed or had data.
    pub fn note_use(&self) {
        *self.used.lock().unwrap() = std::time::Instant::now();
    }

    /// How long ago that was.
    pub fn idle_for(&self) -> std::time::Duration {
        self.used.lock().unwrap().elapsed()
    }

    pub async fn send_ordered(&self, msg: Message) -> ResultType<()> {
        self.note_use();
        self.data.send(msg).await.map_err(|_| writer_gone().into())
    }

    pub fn send_control(&self, msg: Message) -> ResultType<()> {
        self.control.send(msg).map_err(|_| writer_gone().into())
    }

    /// The session is over: nothing takes frames any more.
    pub fn is_closed(&self) -> bool {
        self.data.is_closed()
    }
}

impl FrameQueue {
    /// The next frame to send; None once nothing can come any more.
    pub async fn next(&mut self) -> Option<Message> {
        tokio::select! {
            biased;
            Some(msg) = self.control.recv() => Some(msg),
            Some(msg) = self.data.recv() => Some(msg),
            else => None,
        }
    }

    /// Sends what waits until the connection fails, and returns why.
    pub async fn send_all(&mut self, stream: &Duplex<'_>) -> hbb_common::anyhow::Error {
        loop {
            let Some(msg) = self.next().await else {
                return writer_gone().into();
            };
            let sent = match msg.write_to_bytes() {
                Ok(bytes) => stream.send_raw(bytes).await,
                Err(err) => Err(err.into()),
            };
            if let Err(err) = sent {
                return err;
            }
        }
    }
}

pub enum Inbound {
    Data(Bytes),
    Close,
    /// The demultiplexer found the peer over its window; the channel task
    /// closes and tells the peer, so the frame still leaves in order.
    Violation,
}

#[derive(Debug, PartialEq)]
pub enum RelayEnd {
    LocalEof,
    PeerClosed,
    Violation,
    Cancelled,
    TunnelGone,
}

/// Local socket -> tunnel, under the peer's credit. `prebuf` is simply the
/// head of the byte stream.
async fn relay_socket_to_tunnel<R: AsyncRead + Unpin>(
    id: i32,
    reader: R,
    prebuf: Vec<u8>,
    credit: Arc<SendCredit>,
    sink: FrameSink,
    mut cancel: watch::Receiver<bool>,
) -> RelayEnd {
    let mut reader = std::io::Cursor::new(prebuf).chain(reader);
    // One scratch buffer per channel and an exact-size copy per frame: a frame
    // that owned its read allocation would pin up to MAX_FRAME until sent,
    // whatever its length, and interactive traffic is mostly tiny frames.
    let mut scratch = vec![0u8; MAX_FRAME];
    loop {
        let allow = tokio::select! {
            n = credit.take(MAX_FRAME) => n,
            _ = cancel.changed() => return RelayEnd::Cancelled,
        };
        let got = tokio::select! {
            r = reader.read(&mut scratch[..allow]) => r.unwrap_or(0),
            _ = cancel.changed() => {
                credit.add(allow as u32);
                return RelayEnd::Cancelled;
            }
        };
        let spent = if got == 0 { 0 } else { charge(got) };
        if (spent as usize) < allow {
            credit.add(allow as u32 - spent);
        }
        if got == 0 {
            return RelayEnd::LocalEof;
        }
        let frame = data_msg(id, Bytes::copy_from_slice(&scratch[..got]));
        if sink.send_ordered(frame).await.is_err() {
            return RelayEnd::TunnelGone;
        }
    }
}

/// Tunnel -> local socket. `initial` is written before anything from the
/// queue (the controlled side's bytes buffered while connecting).
async fn relay_tunnel_to_socket<W: AsyncWrite + Unpin>(
    id: i32,
    mut writer: W,
    initial: Vec<Bytes>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    window: Arc<Mutex<RecvWindow>>,
    sink: FrameSink,
    mut cancel: watch::Receiver<bool>,
) -> RelayEnd {
    let mut pending: std::collections::VecDeque<Bytes> = initial.into();
    loop {
        let chunk = match pending.pop_front() {
            Some(c) => c,
            None => {
                let next = tokio::select! {
                    n = inbound.recv() => n,
                    _ = cancel.changed() => return RelayEnd::Cancelled,
                };
                match next {
                    Some(Inbound::Data(c)) => c,
                    Some(Inbound::Close) => return RelayEnd::PeerClosed,
                    Some(Inbound::Violation) => return RelayEnd::Violation,
                    None => return RelayEnd::TunnelGone,
                }
            }
        };
        let written = tokio::select! {
            r = writer.write_all(&chunk) => r.is_ok(),
            _ = cancel.changed() => return RelayEnd::Cancelled,
        };
        if !written {
            return RelayEnd::LocalEof;
        }
        let update = window.lock().unwrap().drained(chunk.len());
        if let Some(add) = update {
            if sink.send_control(window_update_msg(id, add)).is_err() {
                return RelayEnd::TunnelGone;
            }
        }
    }
}

/// Runs both halves as independent tasks; whichever ends first cancels the
/// other. Sends `close` once, after the last data, and only when the channel
/// ended for a local reason — the peer's own `close` is never echoed.
/// `teardown` is the tunnel closing under the channel: it cancels both halves
/// even when they are parked on the socket, where dropping the inbound sender
/// reaches neither. It is a level, so a channel opened as the tunnel closes,
/// subscribing after the signal went out, still sees it.
pub async fn run_channel<R, W>(
    id: i32,
    reader: R,
    writer: W,
    prebuf: Vec<u8>,
    initial_out: Vec<Bytes>,
    credit: Arc<SendCredit>,
    window: Arc<Mutex<RecvWindow>>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    sink: FrameSink,
    mut teardown: watch::Receiver<bool>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut to_tunnel = tokio::spawn(relay_socket_to_tunnel(
        id, reader, prebuf, credit, sink.clone(), cancel_rx.clone(),
    ));
    let mut to_socket = tokio::spawn(relay_tunnel_to_socket(
        id, writer, initial_out, inbound, window, sink.clone(), cancel_rx,
    ));
    let (first, second) = tokio::select! {
        r = &mut to_tunnel => {
            let _ = cancel_tx.send(true);
            (r.unwrap_or(RelayEnd::Cancelled), to_socket.await.unwrap_or(RelayEnd::Cancelled))
        }
        r = &mut to_socket => {
            let _ = cancel_tx.send(true);
            (r.unwrap_or(RelayEnd::Cancelled), to_tunnel.await.unwrap_or(RelayEnd::Cancelled))
        }
        // Wrapped so `select!` keeps a `bool`, not the `Ref` (a read guard,
        // not `Send`) it would otherwise hold across the joins.
        _ = async { teardown.wait_for(|down| *down).await.is_ok() } => {
            let _ = cancel_tx.send(true);
            (to_tunnel.await.unwrap_or(RelayEnd::Cancelled), to_socket.await.unwrap_or(RelayEnd::Cancelled))
        }
    };
    let peer_closed = first == RelayEnd::PeerClosed || second == RelayEnd::PeerClosed;
    let tunnel_gone = first == RelayEnd::TunnelGone || second == RelayEnd::TunnelGone;
    let local_reason = matches!(first, RelayEnd::LocalEof | RelayEnd::Violation)
        || matches!(second, RelayEnd::LocalEof | RelayEnd::Violation);
    if !peer_closed && !tunnel_gone && local_reason {
        if let Err(e) = sink.send_ordered(close_msg(id)).await {
            log::debug!("port forward channel {} close not sent: {}", id, e);
        }
    }
    log::debug!("port forward channel {} ended: {:?} / {:?}", id, first, second);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use tunnel::{Report, TunnelSession};

/// The caller's side.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tunnel {
    use super::*;
    use hbb_common::{config::READ_TIMEOUT, timeout, tokio::net::TcpStream, Stream};
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicI32, Ordering},
        time::{Duration, Instant},
    };

    /// A refused reason is shown once, then not again until it has been quiet
    /// for this long: a page load's dozen refusals make one dialog, and a
    /// target that breaks again hours later is reported again.
    const REPORT_AGAIN_AFTER: Duration = Duration::from_secs(10);
    /// Distinct reasons remembered at once, so the dialog count stays bounded
    /// however the peer varies the text it sends.
    const MAX_REPORTED_OPEN_ERRORS: usize = 8;

    /// What the person is told.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Report {
        /// The device didn't open a connection, for this reason.
        Refused(String),
        /// The device ended the session on purpose, for this reason.
        Ended(String),
    }

    struct ChannelEntry {
        inbound: mpsc::UnboundedSender<Inbound>,
        credit: Arc<SendCredit>,
        window: Arc<Mutex<RecvWindow>>,
        opened: bool,
    }

    /// One session that carries a tunnel's connections. It ends when the
    /// connection does or with [`TunnelSession::close`].
    pub struct TunnelSession {
        sink: FrameSink,
        channels: Mutex<HashMap<i32, ChannelEntry>>,
        next_id: AtomicI32,
        reported: Mutex<HashMap<String, Instant>>,
        /// Raised once, by `close_all`, for the channels its `clear` cannot
        /// reach: one parked on its local socket is not on the inbound queue.
        teardown: watch::Sender<bool>,
    }

    impl TunnelSession {
        /// Takes over the connection after a login that agreed on it.
        pub fn start(
            stream: Stream,
            kcp: Option<crate::kcp_stream::KcpStream>,
            report: impl FnMut(Report) + Send + 'static,
        ) -> Arc<Self> {
            let (sink, queue) = frame_queue();
            let session = Arc::new(Self {
                sink,
                channels: Mutex::new(HashMap::new()),
                next_id: AtomicI32::new(1),
                reported: Default::default(),
                teardown: watch::channel(false).0,
            });
            tokio::spawn(run(session.clone(), stream, kcp, queue, report));
            session
        }

        /// Whether it takes another connection.
        pub fn has_room(&self) -> bool {
            !self.is_closed() && self.channels.lock().unwrap().len() < MAX_CHANNELS
        }

        pub fn is_closed(&self) -> bool {
            self.sink.is_closed() || *self.teardown.borrow()
        }

        /// `open` leaves from inside the channel's own task, down the ordered
        /// data queue, ahead of the channel's first `data`. On the control
        /// queue it could be overtaken by that `data` whenever the tunnel loop
        /// resumes with both queues non-empty.
        pub fn open(
            self: &Arc<Self>,
            host: &str,
            port: i32,
            socket: TcpStream,
            prebuf: Vec<u8>,
        ) -> ResultType<()> {
            if self.is_closed() {
                hbb_common::bail!("port forward tunnel is gone");
            }
            let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
            let credit = Arc::new(SendCredit::new(INITIAL_WINDOW));
            let window = Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW)));
            let id = {
                let mut channels = self.channels.lock().unwrap();
                if channels.len() >= MAX_CHANNELS {
                    hbb_common::bail!("too many port forward channels");
                }
                // Once the counter has come all the way round it can land on
                // a channel still up; fewer than MAX_CHANNELS are, so a free
                // id is a few steps away.
                let mut id = self.next_id.fetch_add(1, Ordering::Relaxed);
                while channels.contains_key(&id) {
                    id = self.next_id.fetch_add(1, Ordering::Relaxed);
                }
                channels.insert(
                    id,
                    ChannelEntry {
                        inbound: inbound_tx,
                        credit: credit.clone(),
                        window: window.clone(),
                        opened: false,
                    },
                );
                id
            };
            let open = open_msg(id, host, port, CHANNEL_WINDOW);
            let (reader, writer) = socket.into_split();
            let sink = self.sink.clone();
            let teardown = self.teardown.subscribe();
            let handle = self.clone();
            tokio::spawn(async move {
                if sink.send_ordered(open).await.is_ok() {
                    run_channel(id, reader, writer, prebuf, Vec::new(), credit, window, inbound_rx, sink, teardown).await;
                }
                handle.channels.lock().unwrap().remove(&id);
            });
            Ok(())
        }

        pub(super) fn on_frame(&self, ch: PortForwardChannel) -> Option<String> {
            match ch.union {
                Some(port_forward_channel::Union::Opened(o)) => {
                    let refused = {
                        let mut channels = self.channels.lock().unwrap();
                        if o.success {
                            // A repeated `opened` must not raise the credit again.
                            if let Some(e) = channels.get_mut(&o.channel_id) {
                                if !e.opened {
                                    e.opened = true;
                                    e.credit.raise_initial(o.window);
                                }
                            }
                            None
                        } else if let Some(e) = channels.remove(&o.channel_id) {
                            log::debug!("port forward channel {} refused: {}", o.channel_id, o.message);
                            e.inbound.send(Inbound::Close).ok();
                            Some(o.message)
                        } else {
                            None
                        }
                    };
                    refused.and_then(|message| self.first_report(message))
                }
                Some(port_forward_channel::Union::Data(d)) => {
                    let mut channels = self.channels.lock().unwrap();
                    let Some(e) = channels.get(&d.channel_id) else {
                        log::debug!("port forward data for unknown channel {}", d.channel_id);
                        return None;
                    };
                    let accepted = e.window.lock().unwrap().accept(d.data.len());
                    let delivered = accepted && e.inbound.send(Inbound::Data(d.data)).is_ok();
                    if delivered {
                        return None;
                    }
                    // Dropped here and now, so the peer cannot queue anything more
                    // for this id while the task is still on its way out.
                    if let Some(e) = channels.remove(&d.channel_id) {
                        if !accepted {
                            log::warn!("port forward channel {} overran its window", d.channel_id);
                            e.inbound.send(Inbound::Violation).ok();
                        }
                    }
                    None
                }
                Some(port_forward_channel::Union::Close(c)) => {
                    if let Some(e) = self.channels.lock().unwrap().remove(&c.channel_id) {
                        e.inbound.send(Inbound::Close).ok();
                    }
                    None
                }
                Some(port_forward_channel::Union::WindowUpdate(u)) => {
                    if let Some(e) = self.channels.lock().unwrap().get(&u.channel_id) {
                        e.credit.add(u.add);
                    }
                    None
                }
                Some(port_forward_channel::Union::Open(o)) => {
                    log::debug!("ignoring open for channel {} on the controller", o.channel_id);
                    None
                }
                _ => None,
            }
        }

        /// The peer's reason for refusing a channel, unless it was reported
        /// within `REPORT_AGAIN_AFTER`. One page load can have a dozen
        /// connections refused for the same reason, and the user needs one
        /// dialog, not a dozen; a burst that keeps going keeps it quiet.
        fn first_report(&self, message: String) -> Option<String> {
            self.first_report_at(message, Instant::now())
        }

        fn first_report_at(&self, message: String, now: Instant) -> Option<String> {
            if message.is_empty() {
                return None;
            }
            let mut reported = self.reported.lock().unwrap();
            reported.retain(|_, last| now.duration_since(*last) < REPORT_AGAIN_AFTER);
            if let Some(last) = reported.get_mut(&message) {
                *last = now;
                return None;
            }
            if reported.len() >= MAX_REPORTED_OPEN_ERRORS {
                return None;
            }
            reported.insert(message.clone(), now);
            Some(message)
        }

        /// Ends the session and every connection in it.
        pub fn close(&self) {
            self.channels.lock().unwrap().clear();
            // Not `send`: with no channel live it stores nothing, and one
            // opened as the tunnel closes would never see it.
            self.teardown.send_replace(true);
        }

        #[cfg(test)]
        pub fn live_channels(&self) -> usize {
            self.channels.lock().unwrap().len()
        }
    }

    /// Runs the session to its end.
    async fn run(
        session: Arc<TunnelSession>,
        mut stream: Stream,
        // Drives a KCP stream's UDP I/O; dropping it kills the stream.
        kcp: Option<crate::kcp_stream::KcpStream>,
        mut queue: FrameQueue,
        mut report: impl FnMut(Report),
    ) {
        cap_packet_size(&mut stream);
        let mut teardown = session.teardown.subscribe();
        let (why, told) = {
            let stream = Duplex::new(&mut stream);
            let receive = async {
                loop {
                    // The device sends a TestDelay every second
                    let bytes = match timeout(READ_TIMEOUT, stream.next()).await {
                        Ok(Some(Ok(bytes))) => bytes,
                        Ok(Some(Err(err))) => return (err.to_string(), None),
                        Ok(None) => return ("closed by the device".to_owned(), None),
                        Err(_) => return ("the device doesn't answer any more".to_owned(), None),
                    };
                    let Ok(msg) = Message::parse_from_bytes(&bytes) else { continue };
                    match msg.union {
                        Some(message::Union::PortForwardChannel(ch)) => {
                            if let Some(reason) = session.on_frame(ch) {
                                report(Report::Refused(reason));
                            }
                        }
                        Some(message::Union::TestDelay(t)) if !t.from_client => {
                            let mut answer = Message::new();
                            answer.set_test_delay(t);
                            session.sink.send_control(answer).ok();
                        }
                        Some(message::Union::Misc(Misc {
                            union: Some(misc::Union::CloseReason(reason)),
                            ..
                        })) => return (reason.clone(), Some(reason)),
                        _ => {}
                    }
                }
            };
            tokio::select! {
                err = queue.send_all(&stream) => (err.to_string(), None),
                end = receive => end,
                _ = async { teardown.wait_for(|down| *down).await.is_ok() } => ("the tunnel was closed".to_owned(), None),
            }
        };
        log::info!("The tunnel's session ended: {why}");
        // Nobody may put a connection into it from here on
        drop(queue);
        session.close();
        drop(stream);
        if let Some(reason) = told {
            report(Report::Ended(reason));
        }
        if kcp.is_some() {
            // Its end reaches the device only while this lives
            hbb_common::sleep(1.0).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn tiny_frames_are_charged_at_the_minimum() {
        let mut w = RecvWindow::new(INITIAL_WINDOW);
        for _ in 0..(INITIAL_WINDOW / MIN_FRAME_CHARGE) {
            assert!(w.accept(1));
        }
        // A 64 KiB window holds 1024 one-byte frames, not 65536 of them.
        assert!(!w.accept(1));
    }

    #[test]
    fn accounting_survives_a_transfer_far_larger_than_the_window() {
        // Cumulative counters used to overflow around 4 GiB on one channel and
        // read as a protocol violation mid-transfer.
        let mut w = RecvWindow::new(CHANNEL_WINDOW);
        let mut moved: u64 = 0;
        while moved < 8 * 1024 * 1024 * 1024 {
            assert!(w.accept(MAX_FRAME));
            w.drained(MAX_FRAME);
            moved += MAX_FRAME as u64;
        }
    }

    #[test]
    fn send_credit_blocks_at_zero_and_resumes_on_add() {
        rt().block_on(async {
            let credit = std::sync::Arc::new(SendCredit::new(MIN_FRAME_CHARGE + 4));
            assert_eq!(
                credit.take(MAX_FRAME).await,
                (MIN_FRAME_CHARGE + 4) as usize
            );
            let c = credit.clone();
            let waiter = tokio::spawn(async move { c.take(MAX_FRAME).await });
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert!(!waiter.is_finished());
            // Below one minimum charge the taker stays parked: whatever it
            // reads next has to be payable.
            credit.add(MIN_FRAME_CHARGE - 1);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert!(!waiter.is_finished());
            credit.add(1);
            assert_eq!(waiter.await.unwrap(), MIN_FRAME_CHARGE as usize);
        });
    }

    #[test]
    fn send_credit_is_capped_whatever_the_peer_advertises() {
        rt().block_on(async {
            let credit = SendCredit::new(u32::MAX);
            assert_eq!(credit.take(usize::MAX).await, MAX_SEND_CREDIT as usize);
            // A flood of window updates cannot lift it past the cap either.
            for _ in 0..10 {
                credit.add(u32::MAX);
            }
            assert_eq!(credit.take(usize::MAX).await, MAX_SEND_CREDIT as usize);
        });
    }

    #[test]
    fn raise_initial_rebases_credit_from_initial_window() {
        rt().block_on(async {
            let credit = SendCredit::new(INITIAL_WINDOW);
            assert_eq!(credit.take(1000).await, 1000);
            credit.raise_initial(CHANNEL_WINDOW);
            // Credit is now CHANNEL_WINDOW - 1000, not CHANNEL_WINDOW - 1000 + INITIAL_WINDOW.
            assert_eq!(
                credit.take(usize::MAX).await,
                (CHANNEL_WINDOW - 1000) as usize
            );
            credit.raise_initial(0);
            // A zero or sub-INITIAL_WINDOW advertisement adds nothing.
            let c = std::sync::Arc::new(credit);
            let c2 = c.clone();
            let waiter = tokio::spawn(async move { c2.take(MAX_FRAME).await });
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert!(!waiter.is_finished());
            c.add(MIN_FRAME_CHARGE);
            assert_eq!(waiter.await.unwrap(), MIN_FRAME_CHARGE as usize);
        });
    }

    use hbb_common::message_proto::{message, port_forward_channel};
    use hbb_common::tokio::{self, io::AsyncReadExt, io::AsyncWriteExt, sync::mpsc};
    use std::sync::{Arc, Mutex};

    struct Harness {
        queue: FrameQueue,
        _inbound_tx: mpsc::UnboundedSender<Inbound>,
        credit: Arc<SendCredit>,
        local: tokio::io::DuplexStream,
        _teardown: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    /// A channel whose "local socket" is one end of a duplex pipe and whose
    /// "tunnel" is a pair of queues the test reads directly.
    fn harness(id: i32, prebuf: Vec<u8>, initial_out: Vec<Bytes>) -> Harness {
        harness_on(id, prebuf, initial_out, watch::channel(false).0)
    }

    fn harness_on(id: i32, prebuf: Vec<u8>, initial_out: Vec<Bytes>, teardown: watch::Sender<bool>) -> Harness {
        let (sink, queue) = frame_queue();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (local, remote) = tokio::io::duplex(1 << 20);
        let (r, w) = tokio::io::split(remote);
        let credit = Arc::new(SendCredit::new(INITIAL_WINDOW));
        let window = Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW)));
        let teardown_rx = teardown.subscribe();
        let task = tokio::spawn(run_channel(
            id, r, w, prebuf, initial_out, credit.clone(), window, inbound_rx, sink, teardown_rx,
        ));
        Harness { queue, _inbound_tx: inbound_tx, credit, local, _teardown: teardown, task }
    }

    // `PortForwardData.data` is generated as `bytes::Bytes` (hbb_common builds
    // rust-protobuf with the bytes feature), so it converts with `to_vec()`, not
    // `clone()`, and needs no wrapping when it becomes an `Inbound::Data`.
    fn frame_kind(m: &Message) -> (&'static str, i32, Vec<u8>) {
        match &m.union {
            Some(message::Union::PortForwardChannel(ch)) => match &ch.union {
                Some(port_forward_channel::Union::Data(d)) => ("data", d.channel_id, d.data.to_vec()),
                Some(port_forward_channel::Union::Close(c)) => ("close", c.channel_id, vec![]),
                Some(port_forward_channel::Union::WindowUpdate(u)) => {
                    ("window_update", u.channel_id, u.add.to_le_bytes().to_vec())
                }
                Some(port_forward_channel::Union::Open(o)) => ("open", o.channel_id, vec![]),
                Some(port_forward_channel::Union::Opened(o)) => ("opened", o.channel_id, vec![]),
                None => ("none", 0, vec![]),
                // `port_forward_channel::Union` is `#[non_exhaustive]` in the
                // generated protobuf code, so it needs a catch-all here even
                // though every current variant is already matched above.
                _ => ("other", 0, vec![]),
            },
            _ => ("other", 0, vec![]),
        }
    }

    #[test]
    fn send_side_stops_at_credit_and_resumes_on_add() {
        rt().block_on(async {
            let mut h = harness(3, vec![], vec![]);
            let payload = vec![1u8; INITIAL_WINDOW as usize + 5];
            h.local.write_all(&payload).await.unwrap();
            let mut got = 0usize;
            while got < INITIAL_WINDOW as usize {
                got += frame_kind(&h.queue.next().await.unwrap()).2.len();
            }
            assert_eq!(got, INITIAL_WINDOW as usize);
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(50),
                h.queue.next()
            )
            .await
            .is_err());
            // One minimum charge is enough to send the 5-byte tail.
            h.credit.add(MIN_FRAME_CHARGE);
            assert_eq!(frame_kind(&h.queue.next().await.unwrap()).2.len(), 5);
        });
    }

    #[test]
    fn local_eof_sends_close_exactly_once_after_the_data() {
        rt().block_on(async {
            let mut h = harness(5, vec![], vec![]);
            h.local.write_all(b"bye").await.unwrap();
            drop(h.local);
            assert_eq!(frame_kind(&h.queue.next().await.unwrap()).0, "data");
            assert_eq!(frame_kind(&h.queue.next().await.unwrap()), ("close", 5, vec![]));
            h.task.await.unwrap();
            assert!(h.queue.next().await.is_none());
        });
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    mod tunnel {
        use super::*;
        use crate::port_forward_mux::{Report, TunnelSession};
        use hbb_common::{
            protobuf::Message as _,
            tcp::FramedStream,
            tokio::net::{TcpListener, TcpStream},
            Stream,
        };

        /// A loopback TCP pair wrapped as two `Stream`s: one for the tunnel,
        /// one for the fake peer.
        async fn stream_pair() -> (Stream, Stream) {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = l.accept().await.unwrap();
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            (
                Stream::Tcp(FramedStream::from(client, addr)),
                Stream::Tcp(FramedStream::from(server, addr)),
            )
        }

        async fn recv_frame(s: &mut Stream) -> PortForwardChannel {
            let bytes = s.next().await.unwrap().unwrap();
            let m = Message::parse_from_bytes(&bytes).unwrap();
            match m.union {
                Some(message::Union::PortForwardChannel(ch)) => ch,
                other => panic!("unexpected {:?}", other),
            }
        }

        async fn local_pair() -> (TcpStream, TcpStream) {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let a = TcpStream::connect(addr).await.unwrap();
            let (b, _) = l.accept().await.unwrap();
            (a, b)
        }

        #[test]
        fn a_packet_declared_over_the_cap_ends_the_tunnel_before_it_arrives() {
            rt().block_on(async {
                use std::time::{Duration, Instant};
                let (ours, mut theirs) = local_pair().await;
                let addr = ours.peer_addr().unwrap();
                let h = TunnelSession::start(Stream::Tcp(FramedStream::from(ours, addr)), None, |_| {});
                assert!(!h.is_closed());
                // The codec's three-byte header form, declaring one byte more
                // than the cap, and nothing behind it: an uncapped codec waits
                // for the whole packet and the tunnel stays up.
                let head = ((MAX_PACKET as u32 + 1) << 2) | 0x2;
                theirs.write_all(&head.to_le_bytes()[..3]).await.unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !h.is_closed() {
                    assert!(Instant::now() < deadline, "tunnel still up: the oversized header was accepted");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        }

        #[test]
        fn open_sends_open_then_pipelined_data_and_relays_replies() {
            rt().block_on(async {
                let (ours, mut peer) = stream_pair().await;
                let h = TunnelSession::start(ours, None, |_| {});
                let (mut app, sock) = local_pair().await;
                h.open("localhost", 80, sock, b"GET / HTTP/1.0\r\n\r\n".to_vec()).unwrap();
                let open = recv_frame(&mut peer).await;
                let id = match &open.union {
                    Some(port_forward_channel::Union::Open(o)) => {
                        assert_eq!((o.host.as_str(), o.port, o.window), ("localhost", 80, CHANNEL_WINDOW));
                        o.channel_id
                    }
                    other => panic!("expected open, got {:?}", other),
                };
                let d = recv_frame(&mut peer).await;
                match &d.union {
                    Some(port_forward_channel::Union::Data(d)) => assert_eq!(d.data, b"GET / HTTP/1.0\r\n\r\n".to_vec()),
                    other => panic!("expected data, got {:?}", other),
                }
                peer.send(&opened_msg(id, true, "", CHANNEL_WINDOW)).await.unwrap();
                peer.send(&data_msg(id, Bytes::from_static(b"HTTP/1.0 200 OK\r\n"))).await.unwrap();
                let mut buf = [0u8; 17];
                app.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"HTTP/1.0 200 OK\r\n");
                peer.send(&close_msg(id)).await.unwrap();
                assert_eq!(app.read(&mut buf).await.unwrap(), 0);
            });
        }

        #[test]
        fn closing_the_session_ends_the_peer_connection() {
            rt().block_on(async {
                let (ours, mut peer) = stream_pair().await;
                let h = TunnelSession::start(ours, None, |_| {});
                let (app, sock) = local_pair().await;
                h.open("localhost", 80, sock, Vec::new()).unwrap();
                let id = match recv_frame(&mut peer).await.union {
                    Some(port_forward_channel::Union::Open(o)) => o.channel_id,
                    other => panic!("expected open, got {:?}", other),
                };
                peer.send(&close_msg(id)).await.unwrap();
                drop(app);
                h.close();
                let end = hbb_common::timeout(2000, peer.next()).await;
                assert!(
                    matches!(end, Ok(None) | Ok(Some(Err(_)))),
                    "peer still connected: {:?}",
                    end
                );
            });
        }

        #[test]
        fn a_refused_channel_is_reported_once_per_reason() {
            rt().block_on(async {
                let (ours, mut peer) = stream_pair().await;
                let shown = Arc::new(Mutex::new(Vec::new()));
                let ui = shown.clone();
                let h = TunnelSession::start(ours, None, move |report| ui.lock().unwrap().push(report));
                for reason in ["unreachable", "unreachable", "no permission"] {
                    let (mut app, sock) = local_pair().await;
                    h.open("localhost", 1, sock, vec![]).unwrap();
                    let id = match recv_frame(&mut peer).await.union {
                        Some(port_forward_channel::Union::Open(o)) => o.channel_id,
                        other => panic!("expected open, got {:?}", other),
                    };
                    peer.send(&opened_msg(id, false, reason, 0)).await.unwrap();
                    let mut buf = [0u8; 1];
                    assert_eq!(app.read(&mut buf).await.unwrap(), 0);
                }
                // A page load can have a dozen connections refused for one
                // reason; the user gets one dialog per reason, not per socket.
                let refused = |reason: &str| Report::Refused(reason.to_owned());
                assert_eq!(*shown.lock().unwrap(), vec![refused("unreachable"), refused("no permission")]);
            });
        }

        #[test]
        fn an_over_window_frame_drops_the_channel_at_once() {
            rt().block_on(async {
                let (ours, mut peer) = stream_pair().await;
                let h = TunnelSession::start(ours, None, |_| {});
                let (_app, sock) = local_pair().await;
                h.open("localhost", 1, sock, vec![]).unwrap();
                let id = match recv_frame(&mut peer).await.union {
                    Some(port_forward_channel::Union::Open(o)) => o.channel_id,
                    other => panic!("expected open, got {:?}", other),
                };
                let mut ch = PortForwardChannel::new();
                ch.set_data(PortForwardData {
                    channel_id: id,
                    data: Bytes::from(vec![0u8; CHANNEL_WINDOW as usize + 1]),
                    ..Default::default()
                });
                h.on_frame(ch.clone());
                // Gone on the spot: a peer that keeps sending past the window
                // can no longer queue anything for this channel.
                assert_eq!(h.live_channels(), 0);
                h.on_frame(ch);
                assert_eq!(h.live_channels(), 0);
            });
        }

        #[test]
        fn a_broken_connection_ends_every_channel() {
            rt().block_on(async {
                let (ours, peer) = stream_pair().await;
                let h = TunnelSession::start(ours, None, |_| {});
                let (mut app_a, sock_a) = local_pair().await;
                let (mut app_b, sock_b) = local_pair().await;
                h.open("localhost", 1, sock_a, vec![]).unwrap();
                h.open("localhost", 1, sock_b, vec![]).unwrap();
                drop(peer);
                // One tunnel is one failure domain: every channel on it ends.
                let mut buf = [0u8; 1];
                assert_eq!(app_a.read(&mut buf).await.unwrap(), 0);
                assert_eq!(app_b.read(&mut buf).await.unwrap(), 0);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert!(h.open("localhost", 1, local_pair().await.1, vec![]).is_err());
                assert!(!h.has_room());
            });
        }

        #[test]
        fn the_devices_reason_for_the_end_is_reported() {
            rt().block_on(async {
                let (ours, mut peer) = stream_pair().await;
                let (tx, mut rx) = mpsc::unbounded_channel();
                let _h = TunnelSession::start(ours, None, move |report| tx.send(report).unwrap());
                let mut misc = Misc::new();
                misc.set_close_reason("Closed manually by web console".to_owned());
                let mut msg = Message::new();
                msg.set_misc(misc);
                peer.send(&msg).await.unwrap();
                let report = hbb_common::timeout(2000, rx.recv()).await.unwrap();
                assert_eq!(report, Some(Report::Ended("Closed manually by web console".to_owned())));
            });
        }

        use crate::server::port_forward_mux::PortForwardMux;

        /// Stands in for the device's session.
        fn fake_controlled(mut stream: Stream, login_target: String) {
            tokio::spawn(async move {
                let (mut mux, mut queue) = PortForwardMux::new(login_target);
                let stream = Duplex::new(&mut stream);
                let receive = async {
                    while let Some(Ok(bytes)) = stream.next().await {
                        let Ok(m) = Message::parse_from_bytes(&bytes) else { continue };
                        if let Some(message::Union::PortForwardChannel(ch)) = m.union {
                            mux.handle(ch);
                        }
                    }
                };
                tokio::select! {
                    _ = queue.send_all(&stream) => {}
                    _ = receive => {}
                }
            });
        }

        async fn echo_target() -> u16 {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (mut s, _) = l.accept().await.unwrap();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        loop {
                            let n = s.read(&mut buf).await.unwrap_or(0);
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() { return; }
                        }
                    });
                }
            });
            port
        }

        async fn muxed_tunnel() -> (Arc<TunnelSession>, u16) {
            let (ours, theirs) = stream_pair().await;
            let port = echo_target().await;
            fake_controlled(theirs, format!("127.0.0.1:{}", port));
            let h = TunnelSession::start(ours, None, |_| {});
            (h, port)
        }

        #[test]
        fn many_channels_echo_concurrently() {
            rt().block_on(async {
                let (h, port) = muxed_tunnel().await;
                let mut apps = Vec::new();
                for i in 0..20u8 {
                    let (app, sock) = local_pair().await;
                    h.open("127.0.0.1", port as i32, sock, vec![i]).unwrap();
                    apps.push(app);
                }
                // Twenty channels round-trip concurrently: channel 0 streams 4 MiB
                // while the other nineteen each exchange one byte.
                // Read and write the bulk socket from separate tasks: the echo can only
                // drain if this side keeps reading while it writes.
                let bulk = vec![0xAB; 4 << 20];
                let (mut bulk_rd, mut bulk_wr) = apps.remove(0).into_split();
                let bulk_reader = {
                    let bulk = bulk.clone();
                    tokio::spawn(async move {
                        let mut back = vec![0u8; bulk.len() + 1];
                        bulk_rd.read_exact(&mut back).await.unwrap();
                        assert_eq!(back[0], 0);
                        assert_eq!(&back[1..], &bulk[..]);
                    })
                };
                let bulk_writer = {
                    let bulk = bulk.clone();
                    tokio::spawn(async move {
                        bulk_wr.write_all(&bulk).await.unwrap();
                        // Hold the write half open: dropping it half-closes the
                        // socket, which ends the whole channel by design.
                        bulk_wr
                    })
                };
                for (i, app) in apps.iter_mut().enumerate() {
                    let mut b = [0u8; 1];
                    tokio::time::timeout(std::time::Duration::from_secs(2), app.read_exact(&mut b))
                        .await
                        .expect("small channel starved")
                        .unwrap();
                    assert_eq!(b[0], (i + 1) as u8);
                }
                bulk_reader.await.unwrap();
                let _bulk_wr = bulk_writer.await.unwrap();
            });
        }

        /// One program takes nothing of its download: the others go on, and
        /// what waits for it stays within its window.
        #[test]
        fn a_connection_nobody_reads_from_holds_up_no_other() {
            rt().block_on(async {
                let (h, port) = muxed_tunnel().await;
                let (stuck, sock) = local_pair().await;
                h.open("127.0.0.1", port as i32, sock, vec![]).unwrap();
                let (_unread, mut stuck) = stuck.into_split();
                // Echoed back and never read, until nothing goes in any more
                let fill = async { while stuck.write_all(&[7; 64 * 1024]).await.is_ok() {} };
                assert!(hbb_common::timeout(1000, fill).await.is_err());
                for i in 0..20u8 {
                    let (mut app, sock) = local_pair().await;
                    h.open("127.0.0.1", port as i32, sock, vec![i]).unwrap();
                    let (sent, mut back) = (vec![i; 256 * 1024], vec![0; 256 * 1024 + 1]);
                    let (mut rd, mut wr) = app.split();
                    let both = async { tokio::join!(wr.write_all(&sent), rd.read_exact(&mut back)) };
                    let (wrote, read) = hbb_common::timeout(5000, both).await.expect("held up");
                    wrote.unwrap();
                    read.unwrap();
                    assert!(back.iter().all(|b| *b == i));
                }
            });
        }

        #[test]
        fn one_byte_frames_never_trip_the_window() {
            rt().block_on(async {
                let (h, port) = muxed_tunnel().await;
                let (mut app, sock) = local_pair().await;
                h.open("127.0.0.1", port as i32, sock, vec![]).unwrap();
                for i in 0..5000u32 {
                    app.write_all(&[(i % 251) as u8]).await.unwrap();
                    app.flush().await.unwrap();
                }
                let mut back = vec![0u8; 5000];
                app.read_exact(&mut back).await.unwrap();
                for (i, b) in back.iter().enumerate() {
                    assert_eq!(*b, (i as u32 % 251) as u8);
                }
            });
        }

        #[test]
        fn sequential_connections_far_beyond_max_channels_all_succeed() {
            rt().block_on(async {
                let (h, port) = muxed_tunnel().await;
                for i in 0..(MAX_CHANNELS * 3) {
                    let (mut app, sock) = local_pair().await;
                    h.open("127.0.0.1", port as i32, sock, vec![i as u8]).unwrap();
                    let mut b = [0u8; 1];
                    app.read_exact(&mut b).await.unwrap();
                    assert_eq!(b[0], i as u8);
                    drop(app);
                    // The controller's entry goes when its coordinator task exits,
                    // which takes a cancel and a join; wait for it rather than
                    // trusting a single yield, or the cap trips around round 256.
                    while h.live_channels() != 0 {
                        tokio::task::yield_now().await;
                    }
                }
            });
        }
    }
}
