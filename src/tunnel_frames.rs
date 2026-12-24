//! How the bytes of a TCP or RDP tunnel travel once the login is through.
//!
//! - Raw mode, as RustDesk and older NeoDesk apps know it: the connection
//!   carries the tunnel's bytes and nothing else, so a tunnel the device
//!   ends just drops.
//! - Frames: both sides keep the message channel. Each message is a piece
//!   of the tunnel's data or the device's last word, why it ends the tunnel
//!   (neodeskapp/neodesk#1141).
//!
//! The controller asks for frames with `PortForward.nd_frames` in its
//! login, and the device says it does them with `Features.nd_tunnel_frames`
//! in the answer. When either is missing (an older app, RustDesk), both
//! sides use raw mode. Both messages travel before the switch, so the two
//! sides always decide the same way. Raw mode has no encryption, so a server
//! that requires it (kx_minimum.rs) leaves only frames.
//!
//! Both directions run side by side (hbb_common's duplex.rs): when each side
//! sends a lot, neither may wait with reading until its own data is out.
//!
//! A frame's kind is its last byte, so the data in front of it never moves.

use hbb_common::{
    bytes::{Bytes, BytesMut},
    duplex::Duplex,
    log, timeout, ResultType, Stream,
};

/// A piece of the tunnel's data.
const DATA: u8 = 1;
/// Why the device ends the tunnel, as UTF-8 text: a close reason as in
/// `Misc.close_reason`.
const END: u8 = 2;

/// How long the device takes at most to send the reason and wait for the
/// controller to close: closing at once can lose the reason to data the
/// controller is still sending, and a controller whose network hangs takes
/// nothing any more.
const END_WAIT_MS: u64 = 3_000;

/// The connection of a tunnel after the login.
pub struct TunnelStream<'a> {
    stream: Duplex<'a>,
    frames: bool,
}

/// What came in.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Data(Bytes),
    /// The device ended the tunnel for this reason.
    Ended(String),
}

impl<'a> TunnelStream<'a> {
    /// Takes `stream` over: with `frames` when both sides do them, else in
    /// raw mode.
    pub fn new(stream: &'a mut Stream, frames: bool) -> Self {
        if !frames {
            stream.set_raw();
        }
        Self { stream: Duplex::new(stream), frames }
    }

    pub async fn send(&self, mut data: BytesMut) -> ResultType<()> {
        if self.frames {
            data.extend_from_slice(&[DATA]);
        }
        self.stream.send_raw(data.into()).await
    }

    /// The next data or the tunnel's end; None when the connection closed.
    pub async fn next(&self) -> Option<ResultType<Received>> {
        loop {
            let mut bytes = match self.stream.next().await? {
                Ok(bytes) => bytes,
                Err(err) => return Some(Err(err.into())),
            };
            if !self.frames {
                return Some(Ok(Received::Data(bytes.freeze())));
            }
            let kind = bytes.last().copied();
            bytes.truncate(bytes.len().saturating_sub(1));
            match kind {
                Some(DATA) => return Some(Ok(Received::Data(bytes.freeze()))),
                Some(END) => {
                    let reason = String::from_utf8_lossy(&bytes).into_owned();
                    return Some(Ok(Received::Ended(reason)));
                }
                kind => log::debug!("A tunnel frame of kind {kind:?} was left out"),
            }
        }
    }

    /// Tells the controller why the device ends the tunnel and waits for it
    /// to close, both within [`END_WAIT_MS`]. In raw mode there is no way to
    /// say it.
    pub async fn end(&self, reason: &str) {
        if !self.frames {
            return;
        }
        let mut frame = reason.as_bytes().to_vec();
        frame.push(END);
        let told: Result<ResultType<()>, _> = timeout(END_WAIT_MS, async {
            self.stream.send_raw(frame).await?;
            while let Some(Ok(_)) = self.stream.next().await {}
            Ok(())
        })
        .await;
        if let Ok(Err(err)) = told {
            log::debug!("The tunnel's caller didn't get the reason it ended: {err}");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use hbb_common::{
        sodiumoxide::{self, crypto::secretbox},
        tcp::FramedStream,
        tokio::{
            self,
            io::AsyncReadExt,
            net::{TcpListener, TcpStream},
        },
    };

    /// libsodium picks its implementations when it is initialised, which has
    /// to come before any thread uses a key (common.rs, init_crypto).
    fn key() -> secretbox::Key {
        sodiumoxide::init().unwrap();
        secretbox::gen_key()
    }

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let caller = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        (caller, listener.accept().await.unwrap().0)
    }

    fn stream(socket: TcpStream, key: &secretbox::Key) -> Stream {
        let addr = socket.local_addr().unwrap();
        let mut stream = FramedStream::from(socket, addr);
        stream.set_key(key.clone());
        Stream::Tcp(stream)
    }

    /// The two ends of an encrypted connection: the caller's, the device's.
    pub(crate) async fn encrypted_ends() -> (Stream, Stream) {
        let key = key();
        let (caller, device) = sockets().await;
        (stream(caller, &key), stream(device, &key))
    }

    #[tokio::test]
    async fn frames_carry_the_data_and_the_reason_of_the_end() {
        let (mut caller, mut device) = encrypted_ends().await;
        let caller = TunnelStream::new(&mut caller, true);
        let device = TunnelStream::new(&mut device, true);
        for data in [&b"\x03\x00\x00\x13"[..], b"", &[END; 9000]] {
            caller.send(data.into()).await.unwrap();
            let got = device.next().await.unwrap().unwrap();
            assert_eq!(got, Received::Data(Bytes::copy_from_slice(data)));
        }
        let ended = async {
            let got = caller.next().await.unwrap().unwrap();
            assert_eq!(got, Received::Ended("Closed manually by web console".to_owned()));
        };
        // The caller doesn't close here, so the device stops waiting itself
        tokio::join!(device.end("Closed manually by web console"), ended);
    }

    /// A caller whose network hangs takes nothing any more: sending the
    /// reason must not hold the end past its limit.
    #[tokio::test]
    async fn the_end_keeps_its_limit_when_the_caller_takes_nothing() {
        let (_caller, mut device) = encrypted_ends().await;
        let device = TunnelStream::new(&mut device, true);
        // Until the connection's buffers are full
        while timeout(200, device.send(vec![0; 256 * 1024][..].into())).await.is_ok() {}
        let started = std::time::Instant::now();
        let ended = timeout(2 * END_WAIT_MS, device.end("Closed manually by web console")).await;
        assert!(ended.is_ok(), "still sending after {:?}", started.elapsed());
    }

    /// With an app that doesn't know frames the bytes go out as they are.
    #[tokio::test]
    async fn without_frames_the_bytes_travel_as_they_are() {
        let key = key();
        let (mut old_app, device) = sockets().await;
        let mut device = stream(device, &key);
        let device = TunnelStream::new(&mut device, false);
        device.send(b"SSH-2.0"[..].into()).await.unwrap();
        device.end("Closed manually by web console").await;
        drop(device);
        let mut got = [0; 7];
        old_app.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"SSH-2.0");
    }

    /// Frames travel in the connection's encrypted message channel.
    #[tokio::test]
    async fn frames_keep_the_encryption() {
        let key = key();
        let (mut wire, device) = sockets().await;
        let mut device = stream(device, &key);
        let device = TunnelStream::new(&mut device, true);
        device.send(b"a password on its way"[..].into()).await.unwrap();
        let mut seen = vec![0; 256];
        let n = wire.read(&mut seen).await.unwrap();
        assert!(!seen[..n].windows(8).any(|w| w == b"password"), "{:?}", &seen[..n]);
    }
}
