use hbb_common::{
    anyhow,
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    config, log,
    tcp::{DynTcpStream, FramedStream},
    tokio::{
        self,
        net::UdpSocket,
        sync::{mpsc, oneshot, watch},
    },
    tokio_util, ResultType, Stream,
};
use kcp_sys::{
    endpoint::{ConnId, KcpEndpoint},
    packet_def::{KcpPacket, KcpPacketHeader},
    stream,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};

/// Listed to the server: a tunnel to this device over UDP loses nothing at its
/// end. Apps from before [`KcpStream::finish`] do, so a NeoDesk server lets
/// their tunnels go over TCP or the relay.
pub const CAP_TUNNEL_OVER_UDP: &str = "tunnel_over_udp_v1";

/// How long [`KcpStream::finish`] waits at most: for a peer that is gone, or
/// so slow that what is on its way takes longer.
const FINISH: Duration = Duration::from_secs(30);

/// The library repeats the packet that ends a connection every two seconds, for
/// the case that it got lost. It goes out a few more times right away, so that
/// nobody has to wait that long.
const END_REPEATS: u32 = 2;
const END_GAP: Duration = Duration::from_millis(50);

/// What drives a connection over UDP. The connection ends with it at once, and
/// what is still on its way is lost: call [`KcpStream::finish`] instead of
/// dropping it.
pub struct KcpStream {
    endpoint: KcpEndpoint,
    conn_id: ConnId,
    /// True once the end of the connection went out, which is after the peer
    /// acknowledged everything before it.
    ended: watch::Receiver<bool>,
    stop_sender: Option<oneshot::Sender<()>>,
}

impl KcpStream {
    fn create_framed(stream: stream::KcpStream, local_addr: Option<SocketAddr>) -> Stream {
        Stream::Tcp(FramedStream(
            tokio_util::codec::Framed::new(DynTcpStream(Box::new(stream)), BytesCodec::new()),
            local_addr.unwrap_or(config::Config::get_any_listen_addr(true)),
            None,
            0,
        ))
    }

    pub async fn accept(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
        init_packet: Option<BytesMut>,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;

        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        if let Some(packet) = init_packet {
            if packet.len() >= std::mem::size_of::<KcpPacketHeader>() {
                input.send(packet.into()).await?;
            }
        }
        let ended = Self::kcp_io(udp_socket.clone(), input, output, stop_receiver).await;

        let conn_id = tokio::time::timeout(timeout, endpoint.accept()).await??;
        if let Some(stream) = stream::KcpStream::new(&endpoint, conn_id) {
            Ok((
                Self {
                    endpoint,
                    conn_id,
                    ended,
                    stop_sender: Some(stop_sender),
                },
                Self::create_framed(stream, udp_socket.local_addr().ok()),
            ))
        } else {
            Err(anyhow::anyhow!("Failed to create KcpStream"))
        }
    }

    pub async fn connect(
        udp_socket: Arc<UdpSocket>,
        timeout: std::time::Duration,
    ) -> ResultType<(Self, Stream)> {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;

        let (input, output) = (
            endpoint.input_sender(),
            endpoint
                .output_receiver()
                .ok_or_else(|| anyhow::anyhow!("Failed to get output receiver"))?,
        );
        let (stop_sender, stop_receiver) = oneshot::channel();
        let ended = Self::kcp_io(udp_socket.clone(), input, output, stop_receiver).await;

        let conn_id = endpoint.connect(timeout, 0, 0, Bytes::new()).await?;
        if let Some(stream) = stream::KcpStream::new(&endpoint, conn_id) {
            Ok((
                Self {
                    endpoint,
                    conn_id,
                    ended,
                    stop_sender: Some(stop_sender),
                },
                Self::create_framed(stream, udp_socket.local_addr().ok()),
            ))
        } else {
            Err(anyhow::anyhow!("Failed to create KcpStream"))
        }
    }

    /// How long nothing came from the peer, `None` once the connection is gone.
    /// The library asks a quiet peer every two seconds whether it is there, and
    /// apps with an older one answer that too. It doesn't depend on the session
    /// reading, so it also holds while that is busy sending.
    pub fn silent_for(&self) -> Option<Duration> {
        self.endpoint.peer_silent_for(&self.conn_id)
    }

    /// Waits until the peer has everything that was sent and knows that the
    /// connection is closed. Over TCP the system does that after a socket was
    /// closed. The stream has to be dropped before.
    pub async fn finish(mut self) {
        if tokio::time::timeout(FINISH, self.ended.wait_for(|ended| *ended)).await.is_err() {
            log::debug!("The peer of a connection over UDP didn't take the rest");
            return;
        }
        // The packets of the end that are still to come
        tokio::time::sleep(END_GAP * (END_REPEATS + 1)).await;
    }

    async fn kcp_io(
        udp_socket: Arc<UdpSocket>,
        input: mpsc::Sender<KcpPacket>,
        mut output: mpsc::Receiver<KcpPacket>,
        mut stop_receiver: oneshot::Receiver<()>,
    ) -> watch::Receiver<bool> {
        let (ended, has_ended) = watch::channel(false);
        let udp = udp_socket.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; 1500];
            // The other side's "nobody listens on this port", as before its end is
            // open. That is a lost packet: the library sends it again, and gives up
            // on a peer that stays silent.
            let failed = |what: &'static str, e: std::io::Error| async move {
                log::trace!("KCP {what} error: {e:?}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            loop {
                tokio::select! {
                    _ = &mut stop_receiver => {
                        log::debug!("KCP io loop received stop signal");
                        break;
                    }
                    Some(data) = output.recv() => {
                        let is_end = data.header().is_fin();
                        let packet = data.inner();
                        if let Err(e) = udp.send(&packet).await {
                            failed("send", e).await;
                        }
                        if is_end && !ended.send_replace(true) {
                            let udp = udp.clone();
                            tokio::spawn(async move {
                                for _ in 0..END_REPEATS {
                                    tokio::time::sleep(END_GAP).await;
                                    udp.send(&packet).await.ok();
                                }
                            });
                        }
                    }
                    result = udp.recv_from(&mut buf) => {
                        match result {
                            Ok((size, _)) => {
                                if size < std::mem::size_of::<KcpPacketHeader>() {
                                    continue;
                                }
                                let packet = KcpPacket::from(BytesMut::from(&buf[..size]));
                                if packet.header().is_fin() {
                                    // It closed both ways, so nothing has to reach it any more
                                    ended.send_replace(true);
                                }
                                input.send(packet).await.ok();
                            }
                            Err(e) => {
                                failed("receive", e).await;
                            }
                        }
                    }
                    else => {
                        log::debug!("KCP endpoint input closed");
                        break;
                    }
                }
            }
        });
        has_ended
    }
}

impl Drop for KcpStream {
    fn drop(&mut self) {
        if let Some(sender) = self.stop_sender.take() {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    async fn connected_pair() -> (Arc<UdpSocket>, Arc<UdpSocket>) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        a.connect(b.local_addr().unwrap()).await.unwrap();
        b.connect(a.local_addr().unwrap()).await.unwrap();
        (Arc::new(a), Arc::new(b))
    }

    /// Whoever sends closes right after the last byte, as a program does that
    /// answered a request.
    #[tokio::test]
    async fn what_was_sent_before_the_close_arrives() {
        use hbb_common::futures::StreamExt;
        const PIECES: usize = 300;
        for slow in [false, true] {
            let ((_ours, mut receiver), (theirs, mut sender)) = establish().await;
            let send = async {
                for i in 0..PIECES {
                    sender.send_raw(vec![i as u8; 10_000]).await.unwrap();
                }
                drop(sender);
                let started = std::time::Instant::now();
                theirs.finish().await;
                started.elapsed()
            };
            let receive = async {
                let Stream::Tcp(receiver) = &mut receiver else { panic!("not a stream") };
                let mut got = 0;
                while let Some(Ok(piece)) = receiver.0.next().await {
                    if slow {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    assert!(piece.len() == 10_000 && piece.iter().all(|b| *b == got as u8));
                    got += 1;
                }
                got
            };
            let both = async { tokio::join!(send, receive) };
            let (waited, got) = tokio::time::timeout(Duration::from_secs(25), both).await.expect("the end never arrived");
            assert_eq!(got, PIECES);
            assert!(waited < Duration::from_secs(5), "waited {waited:?} for a peer that was there");
        }
    }

    /// Behind some routers the first packets reach the device before it listens,
    /// and its system answers that nobody does.
    #[tokio::test]
    async fn a_port_that_opens_late_is_no_end() {
        let (a, b) = connected_pair().await;
        let there = b.local_addr().unwrap();
        drop(b);
        let late = async {
            tokio::time::sleep(Duration::from_millis(700)).await;
            let b = UdpSocket::bind(there).await.unwrap();
            b.connect(a.local_addr().unwrap()).await.unwrap();
            KcpStream::accept(Arc::new(b), Duration::from_secs(8), None).await
        };
        let (accepted, connected) = tokio::join!(late, KcpStream::connect(a.clone(), Duration::from_secs(8)));
        assert!(connected.is_ok() && accepted.is_ok());
    }

    /// A KCP connection over loopback: (the connecting side, the accepting
    /// side), each with the guard that keeps its endpoint running.
    pub(crate) async fn establish() -> ((KcpStream, Stream), (KcpStream, Stream)) {
        let (a, b) = connected_pair().await;
        let (accept_res, connect_res) = tokio::join!(
            KcpStream::accept(b, Duration::from_secs(5), None),
            KcpStream::connect(a, Duration::from_secs(5))
        );
        (
            connect_res.expect("connect over loopback"),
            accept_res.expect("accept over loopback"),
        )
    }
}
