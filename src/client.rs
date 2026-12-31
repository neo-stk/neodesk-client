#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::clipboard_listener;
use async_trait::async_trait;
use bytes::Bytes;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use clipboard_master::CallbackResult;
#[cfg(not(target_os = "linux"))]
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, Host, StreamConfig,
};
use crossbeam_queue::ArrayQueue;
use magnum_opus::{Channels::*, Decoder as AudioDecoder};
#[cfg(not(target_os = "linux"))]
use ringbuf::{ring_buffer::RbBase, Rb};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::c_void,
    net::SocketAddr,
    ops::Deref,
    str::FromStr,
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex, RwLock,
    },
};
use uuid::Uuid;

use crate::{
    check_port,
    common::input::{MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_TYPE_DOWN, MOUSE_TYPE_UP},
    create_symmetric_key_msg, decode_id_pk, get_rs_pk, is_keyboard_mode_supported,
    kcp_stream::KcpStream,
    secure_tcp,
    ui_interface::{get_builtin_option, resolve_avatar_url, use_texture_render},
    ui_session_interface::{InvokeUiSession, Session},
};
#[cfg(feature = "unix-file-copy-paste")]
use crate::{clipboard::check_clipboard_files, clipboard_file::unix_file_clip};
pub use file_trait::FileManager;
#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::tokio::sync::mpsc::UnboundedSender;
use hbb_common::{
    kx2,
    allow_err,
    anyhow::{anyhow, Context},
    bail,
    config::{
        self, keys, use_ws, Config, LocalConfig, PeerConfig, PeerInfoSerde, Resolution,
        CONNECT_TIMEOUT, READ_TIMEOUT, RELAY_PORT, RENDEZVOUS_PORT,
    },
    fs::JobType,
    futures::future::{select_ok, FutureExt},
    get_version_number, log,
    message_proto::{option_message::BoolOption, *},
    protobuf::{Message as _, MessageField},
    rand,
    rendezvous_proto::*,
    sha2::{Digest, Sha256},
    socket_client::{connect_tcp, connect_tcp_local, ipv4_to_ipv6, new_direct_udp_for},
    sodiumoxide::{base64, crypto::sign},
    timeout,
    tokio::{
        self,
        net::UdpSocket,
        sync::{
            mpsc::{unbounded_channel, UnboundedReceiver},
            oneshot,
        },
        time::{interval, Duration, Instant},
    },
    websocket::{check_ws, is_ws_endpoint},
    AddrMangle, ResultType, Stream,
};
pub use helper::*;
use scrap::{
    codec::Decoder,
    record::{Recorder, RecorderContext},
    CodecFormat, ImageFormat, ImageRgb, ImageTexture,
};

#[cfg(not(target_os = "ios"))]
use crate::clipboard::CLIPBOARD_INTERVAL;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{check_clipboard, ClipboardSide};
#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::ui_session_interface::SessionPermissionConfig;

pub use super::lang::*;

pub mod cursor;
pub mod download;
pub mod file_trait;
pub mod headless_peer;
pub mod helper;
pub mod io_loop;
mod login_method;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub mod print_pace;
pub mod screenshot;
pub mod skipped_files;
mod transfer_resume;

pub const MILLI1: Duration = Duration::from_millis(1);
pub const SEC30: Duration = Duration::from_secs(30);
// Empirical restart reconnect grace window.
const RESTART_REMOTE_DEVICE_GRACE: Duration = Duration::from_secs(5 * 60);
pub const VIDEO_QUEUE_SIZE: usize = 120;
const MAX_DECODE_FAIL_COUNTER: usize = 3;

pub const LOGIN_MSG_PASSWORD_EMPTY: &str = "Empty Password";
pub const LOGIN_MSG_PASSWORD_WRONG: &str = "Wrong Password";
pub const LOGIN_MSG_2FA_WRONG: &str = "Wrong 2FA Code";
pub const REQUIRE_2FA: &'static str = "2FA Required";
pub const LOGIN_MSG_NO_PASSWORD_ACCESS: &str = "No Password Access";
pub const LOGIN_MSG_OFFLINE: &str = "Offline";
pub const LOGIN_SCREEN_WAYLAND: &str = "Wayland login screen is not supported";
#[cfg(target_os = "linux")]
pub const SCRAP_UBUNTU_HIGHER_REQUIRED: &str = "ubuntu-21-04-required";
#[cfg(target_os = "linux")]
pub const SCRAP_OTHER_VERSION_OR_X11_REQUIRED: &str =
    "wayland-requires-higher-linux-version";
#[cfg(target_os = "linux")]
pub const SCRAP_XDP_PORTAL_UNAVAILABLE: &str =
    "xdp-portal-unavailable";
pub const SCRAP_X11_REQUIRED: &str = "x11 expected";
/// The NeoDesk docs page about Linux login screens on X11 and Wayland.
pub const LINUX_LOGIN_SCREEN_DOCS_URL: &str =
    "https://docs.neode.sk/getting-started/connect-a-client/linux-login-screen/";
pub const SCRAP_X11_REF_URL: &str = LINUX_LOGIN_SCREEN_DOCS_URL;

#[cfg(not(target_os = "linux"))]
pub const AUDIO_BUFFER_MS: usize = 3000;

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) struct ClientClipboardContext;

#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) struct ClientClipboardContext {
    pub cfg: SessionPermissionConfig,
    pub tx: UnboundedSender<Data>,
    #[cfg(feature = "unix-file-copy-paste")]
    pub is_file_supported: bool,
}

/// Client of the remote desktop.
pub struct Client;

#[cfg(not(target_os = "ios"))]
struct ClipboardState {
    #[cfg(feature = "flutter")]
    is_text_required: bool,
    #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
    is_file_required: bool,
    running: bool,
}

#[cfg(not(target_os = "linux"))]
lazy_static::lazy_static! {
    static ref AUDIO_HOST: Host = cpal::default_host();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref ENIGO: Arc<Mutex<enigo::Enigo>> = Arc::new(Mutex::new(enigo::Enigo::new()));
}

#[cfg(not(target_os = "ios"))]
lazy_static::lazy_static! {
    static ref CLIPBOARD_STATE: Arc<Mutex<ClipboardState>> = Arc::new(Mutex::new(ClipboardState::new()));
}

const PUBLIC_SERVER: &str = "public";

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_key_state(key: enigo::Key) -> bool {
    use enigo::KeyboardControllable;
    #[cfg(target_os = "macos")]
    if key == enigo::Key::NumLock {
        return true;
    }
    ENIGO.lock().unwrap().get_key_state(key)
}

/// What the secure handshake left for the login: the device's identity key
/// (for the fingerprint and the trusted-device check) and the two handshake
/// messages of this session, which a trusted-device v2 proof binds
/// (trusted_device.rs). Empty for an unencrypted connection.
#[derive(Debug, Clone, Default)]
pub struct PeerKeys {
    pub identity: Option<Vec<u8>>,
    pub device_handshake: Vec<u8>,
    pub caller_handshake: Vec<u8>,
}

impl Client {
    const CLIENT_CLIPBOARD_NAME: &'static str = "client-clipboard";

    /// Start a new connection.
    pub async fn start(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
    ) -> ResultType<(
        (
            Stream,
            bool,
            PeerKeys,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
    )> {
        debug_assert!(peer == interface.get_id());
        interface.update_direct(None);
        interface.update_received(false);
        match Self::_start(peer, key, token, conn_type, interface.clone()).await {
            Err(err) => {
                let err_str = err.to_string();
                if err_str.starts_with("Failed") {
                    bail!(err_str + ": Please try later");
                } else {
                    return Err(err);
                }
            }
            Ok(x) => {
                if !x.0 .0.is_secured() && crate::kx_minimum::requires_encryption() {
                    log::error!("The connection is not encrypted, and the server requires encryption");
                    bail!(crate::kx_minimum::UNENCRYPTED_NOT_STARTED);
                }
                interface
                    .get_lch()
                    .write()
                    .unwrap()
                    .note_stream_secured(x.0 .0.is_secured());
                // Set x.2 to true only in the connect() function to indicate that direct_failures needs to be updated; everywhere else it should be set to false.
                if x.2 {
                    let direct_failures = interface.get_lch().read().unwrap().direct_failures;
                    let direct = x.0 .1;
                    if !interface.is_force_relay() && (direct_failures == 0) != direct {
                        let n = if direct { 0 } else { 1 };
                        log::info!("direct_failures updated to {}", n);
                        interface.get_lch().write().unwrap().set_direct_failure(n);
                    }
                }
                Ok((x.0, x.1))
            }
        }
    }

    /// Start a new connection.
    async fn _start(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
    ) -> ResultType<(
        (
            Stream,
            bool,
            PeerKeys,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
        bool,
    )> {
        if config::is_incoming_only() && !is_switch_sides_back(conn_type, &interface).await {
            bail!("Incoming only mode");
        }
        // to-do: remember the port for each peer, so that we can retry easier
        if hbb_common::is_ip_str(peer) {
            return Ok((
                (
                    connect_tcp_local(check_port(peer, RELAY_PORT + 1), None, CONNECT_TIMEOUT)
                        .await?,
                    true,
                    PeerKeys::default(),
                    None,
                    "TCP",
                ),
                (0, "".to_owned()),
                false,
            ));
        }
        // Allow connect to {domain}:{port}
        if hbb_common::is_domain_port_str(peer) {
            return Ok((
                (
                    connect_tcp_local(peer, None, CONNECT_TIMEOUT).await?,
                    true,
                    PeerKeys::default(),
                    None,
                    "TCP",
                ),
                (0, "".to_owned()),
                false,
            ));
        }

        let other_server = interface.get_lch().read().unwrap().other_server.clone();
        let (peer, other_server, key, token) = if let Some((a, b, c)) = other_server.as_ref() {
            (a.as_ref(), b.as_ref(), c.as_ref(), "")
        } else {
            (peer, "", key, token)
        };
        let (rendezvous_server, servers, contained) = if other_server.is_empty() {
            crate::get_rendezvous_server(1_000).await
        } else {
            if other_server == PUBLIC_SERVER {
                bail!(
                    "Public RustDesk servers are disabled in NeoDesk. Configure your NeoDesk server in Network settings."
                );
            } else {
                (check_port(other_server, RENDEZVOUS_PORT), Vec::new(), true)
            }
        };

        if crate::should_offer_ipv6() && !interface.is_force_relay() {
            crate::test_ipv6().await;
        }

        let (stop_udp_tx, stop_udp_rx) = oneshot::channel::<()>();
        let udp =
        // no need to care about multiple rendezvous servers case, since it is acutally not used any more.
        // Shared state for UDP NAT test result
        if crate::get_udp_punch_enabled() && !interface.is_force_relay() {
            if let Ok((socket, addr)) = new_direct_udp_for(&rendezvous_server).await {
                let udp_port = Arc::new(Mutex::new(0));
                let up_cloned = udp_port.clone();
                let socket_cloned = socket.clone();
                let func = async move {
                    allow_err!(test_udp_uat(socket_cloned, addr, up_cloned, stop_udp_rx).await);
                };
                tokio::spawn(func);
                (Some(socket), Some(udp_port))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let fut = Self::_start_inner(
            peer.to_owned(),
            key.to_owned(),
            token.to_owned(),
            conn_type,
            interface.clone(),
            udp.clone(),
            Some(stop_udp_tx),
            rendezvous_server.clone(),
            servers.clone(),
            contained,
        );
        if udp.0.is_none() {
            return fut.await;
        }
        let mut connect_futures = Vec::new();
        connect_futures.push(fut.boxed());
        let fut = Self::_start_inner(
            peer.to_owned(),
            key.to_owned(),
            token.to_owned(),
            conn_type,
            interface,
            (None, None),
            None,
            rendezvous_server,
            servers,
            contained,
        );
        connect_futures.push(fut.boxed());
        match select_ok(connect_futures).await {
            Ok(conn) => Ok((conn.0 .0, conn.0 .1, conn.0 .2)),
            Err(e) => Err(e),
        }
    }

    /// How long an attempt waits for the server to say which UDP port it sees,
    /// from when it is connected to it over TCP. It goes on as soon as it knows,
    /// and the attempt without UDP runs beside it, so only a network that blocks
    /// UDP takes all of it and nobody waits for it there.
    const UDP_PORT_WAIT: Duration = Duration::from_millis(400);

    async fn _start_inner(
        peer: String,
        key: String,
        token: String,
        conn_type: ConnType,
        interface: impl Interface,
        mut udp: (Option<Arc<UdpSocket>>, Option<Arc<Mutex<u16>>>),
        stop_udp_tx: Option<oneshot::Sender<()>>,
        mut rendezvous_server: String,
        servers: Vec<String>,
        contained: bool,
    ) -> ResultType<(
        (
            Stream,
            bool,
            PeerKeys,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
        bool,
    )> {
        let mut start = Instant::now();
        let mut socket = connect_tcp(&*rendezvous_server, CONNECT_TIMEOUT).await;
        debug_assert!(!servers.contains(&rendezvous_server));
        let rtt = start.elapsed();
        log::debug!("TCP connection establishment time used: {:?}", rtt);
        if socket.is_err() && !servers.is_empty() {
            log::info!("try the other servers: {:?}", servers);
            for server in servers {
                let server = check_port(server, RENDEZVOUS_PORT);
                socket = connect_tcp(&*server, CONNECT_TIMEOUT).await;
                if socket.is_ok() {
                    rendezvous_server = server;
                    break;
                }
            }
            crate::refresh_rendezvous_server();
        } else if !contained {
            crate::refresh_rendezvous_server();
        }
        log::info!("rendezvous server: {}", rendezvous_server);
        let mut socket = socket?;
        let my_addr = socket.local_addr();
        let mut signed_id_pk = Vec::new();
        let mut relay_server = "".to_owned();
        let mut peer_addr = Config::get_any_listen_addr(true);
        let mut peer_nat_type = NatType::UNKNOWN_NAT;
        let my_nat_type = crate::get_nat_type(100).await;
        let mut is_local = false;
        let mut feedback = 0;
        // A secret of an earlier attempt is spent; only this one's counts
        interface.get_lch().write().unwrap().nd_caller_secret.clear();
        use hbb_common::protobuf::Enum;
        let nat_type = if interface.is_force_relay() {
            NatType::SYMMETRIC
        } else {
            NatType::from_i32(my_nat_type).unwrap_or(NatType::UNKNOWN_NAT)
        };

        let switch_code = interface.get_switch_code();
        if !key.is_empty() && (!token.is_empty() || !switch_code.is_empty()) {
            secure_tcp(&mut socket, &key)
                .await
                .map_err(|e| anyhow!("Failed to secure tcp: {}", e))?;
        } else if let Some(udp) = udp.1.as_ref() {
            let tm = Instant::now();
            loop {
                let port = *udp.lock().unwrap();
                if port > 0 {
                    break;
                }
                if tm.elapsed() > Self::UDP_PORT_WAIT {
                    break;
                }
                hbb_common::sleep(0.001).await;
            }
        }
        // Stop UDP NAT test task if still running
        stop_udp_tx.map(|tx| tx.send(()));
        let mut msg_out = RendezvousMessage::new();
        let mut ipv6 = if crate::should_offer_ipv6() && !interface.is_force_relay() {
            if let Some((socket, addr)) = crate::get_ipv6_socket().await {
                (Some(socket), Some(addr))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let udp_nat_port = udp.1.map(|x| *x.lock().unwrap()).unwrap_or(0);
        let punch_type = if udp_nat_port > 0 { "UDP" } else { "TCP" };
        msg_out.set_punch_hole_request(PunchHoleRequest {
            id: peer.to_owned(),
            token: token.to_owned(),
            nat_type: nat_type.into(),
            licence_key: key.to_owned(),
            conn_type: conn_type.into(),
            version: crate::common::PROTOCOL_VERSION.to_owned(),
            udp_port: udp_nat_port as _,
            force_relay: interface.is_force_relay(),
            socket_addr_v6: ipv6.1.unwrap_or_default(),
            switch_code,
            ..Default::default()
        });
        for i in 1..=3 {
            log::info!(
                "#{} {} punch attempt with {}, id: {}",
                i,
                punch_type,
                my_addr,
                peer
            );
            socket.send(&msg_out).await?;
            // below timeout should not bigger than hbbs's connection timeout.
            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(i * 3000)).await
            {
                match msg_in.union {
                    Some(rendezvous_message::Union::PunchHoleResponse(ph)) => {
                        if ph.socket_addr.is_empty() {
                            if !ph.other_failure.is_empty() {
                                bail!(punch_hole_refusal(
                                    &ph.other_failure,
                                    signed_in_to_neodesk()
                                )
                                .to_owned());
                            }
                            match ph.failure.enum_value() {
                                Ok(punch_hole_response::Failure::ID_NOT_EXIST) => {
                                    bail!("ID does not exist");
                                }
                                Ok(punch_hole_response::Failure::OFFLINE) => {
                                    bail!("Remote desktop is offline");
                                }
                                Ok(punch_hole_response::Failure::LICENSE_MISMATCH) => {
                                    bail!("Key mismatch");
                                }
                                Ok(punch_hole_response::Failure::LICENSE_OVERUSE) => {
                                    bail!("Key overuse");
                                }
                                _ => bail!("other punch hole failure"),
                            }
                        } else {
                            peer_nat_type = ph.nat_type();
                            is_local = ph.is_local();
                            signed_id_pk = ph.pk.into();
                            relay_server = ph.relay_server;
                            peer_addr = AddrMangle::decode(&ph.socket_addr);
                            feedback = ph.feedback;
                            let s = udp.0.take();
                            if ph.is_udp && s.is_some() {
                                if let Some(s) = s {
                                    allow_err!(s.connect(peer_addr).await);
                                    udp.0 = Some(s);
                                }
                            }
                            let s = ipv6.0.take();
                            if !ph.socket_addr_v6.is_empty() && s.is_some() {
                                let addr = AddrMangle::decode(&ph.socket_addr_v6);
                                if addr.port() > 0 {
                                    if let Some(s) = s {
                                        allow_err!(s.connect(addr).await);
                                        ipv6.0 = Some(s);
                                    }
                                }
                            }
                            log::info!("{} Hole Punched {} = {}", punch_type, peer, peer_addr);
                            break;
                        }
                    }
                    Some(rendezvous_message::Union::RelayResponse(rr)) => {
                        log::info!(
                            "relay requested from peer, time used: {:?}, relay_server: {}",
                            start.elapsed(),
                            rr.relay_server
                        );
                        start = Instant::now();
                        let mut connect_futures = Vec::new();
                        if let Some(s) = ipv6.0 {
                            let addr = AddrMangle::decode(&rr.socket_addr_v6);
                            if addr.port() > 0 {
                                if s.connect(addr).await.is_ok() {
                                    connect_futures
                                        .push(udp_nat_connect(s, "IPv6", CONNECT_TIMEOUT).boxed());
                                }
                            }
                        }
                        signed_id_pk = rr.pk().into();
                        interface.get_lch().write().unwrap().note_relay_response(&rr);
                        let fut = Self::create_relay(
                            &peer,
                            rr.uuid,
                            rr.relay_server,
                            &key,
                            conn_type,
                            my_addr.is_ipv4(),
                        );
                        connect_futures.push(
                            async move {
                                let conn = fut.await?;
                                Ok((conn, None, if use_ws() { "WebSocket" } else { "Relay" }))
                            }
                            .boxed(),
                        );
                        // Run all connection attempts concurrently, return the first successful one
                        let (conn, kcp, typ) = match select_ok(connect_futures).await {
                            Ok(conn) => (Ok(conn.0 .0), conn.0 .1, conn.0 .2),

                            Err(e) => (Err(e), None, ""),
                        };
                        let mut conn = conn?;
                        feedback = rr.feedback;
                        log::info!("{:?} used to establish {typ} connection", start.elapsed());
                        let pk =
                            Self::secure_connection(&peer, signed_id_pk, &key, &mut conn).await?;
                        return Ok((
                            (conn, typ == "IPv6", pk, kcp, typ),
                            (feedback, rendezvous_server),
                            false,
                        ));
                    }
                    _ => {
                        log::error!("Unexpected protobuf msg received: {:?}", msg_in);
                    }
                }
            }
        }
        drop(socket);
        if peer_addr.port() == 0 {
            bail!("Failed to connect via rendezvous server");
        }
        let time_used = start.elapsed().as_millis() as u64;
        log::info!(
            "{} ms used to {} punch hole, relay_server: {}, {}",
            time_used,
            punch_type,
            relay_server,
            if is_local {
                "is_local: true".to_owned()
            } else {
                format!("nat_type: {:?}", peer_nat_type)
            }
        );
        Ok((
            Self::connect(
                my_addr,
                peer_addr,
                &peer,
                signed_id_pk,
                &relay_server,
                &rendezvous_server,
                time_used,
                peer_nat_type,
                my_nat_type,
                is_local,
                &key,
                &token,
                conn_type,
                interface,
                udp.0,
                ipv6.0,
                punch_type,
            )
            .await?,
            (feedback, rendezvous_server),
            true,
        ))
    }

    /// Connect to the peer.
    async fn connect(
        local_addr: SocketAddr,
        peer: SocketAddr,
        peer_id: &str,
        signed_id_pk: Vec<u8>,
        relay_server: &str,
        rendezvous_server: &str,
        punch_time_used: u64,
        peer_nat_type: NatType,
        my_nat_type: i32,
        is_local: bool,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
        udp_socket_nat: Option<Arc<UdpSocket>>,
        udp_socket_v6: Option<Arc<UdpSocket>>,
        punch_type: &str,
    ) -> ResultType<(
        Stream,
        bool,
        PeerKeys,
        Option<KcpStream>,
        &'static str,
    )> {
        let direct_failures = interface.get_lch().read().unwrap().direct_failures;
        let mut connect_timeout = 0;
        const MIN: u64 = 1000;
        // Enough for a slow line. A long punch mostly means that the server got no
        // answer from the device, and then only the relay is left.
        const MAX: u64 = 3000;
        if is_local || peer_nat_type == NatType::SYMMETRIC {
            connect_timeout = MIN;
        } else {
            if relay_server.is_empty() {
                connect_timeout = CONNECT_TIMEOUT;
            } else {
                if peer_nat_type == NatType::ASYMMETRIC {
                    let mut my_nat_type = my_nat_type;
                    if my_nat_type == NatType::UNKNOWN_NAT as i32 {
                        my_nat_type = crate::get_nat_type(100).await;
                    }
                    if my_nat_type == NatType::ASYMMETRIC as i32 {
                        connect_timeout = CONNECT_TIMEOUT;
                        if direct_failures > 0 {
                            connect_timeout = punch_time_used * 6;
                        }
                    } else if my_nat_type == NatType::SYMMETRIC as i32 {
                        connect_timeout = MIN;
                    }
                }
                if connect_timeout == 0 {
                    let n = if direct_failures > 0 { 3 } else { 6 };
                    connect_timeout = (punch_time_used * (n as u64)).min(MAX);
                }
            }
            if connect_timeout < MIN {
                connect_timeout = MIN;
            }
        }
        log::info!("peer address: {}, timeout: {}", peer, connect_timeout);
        let start = std::time::Instant::now();

        let mut connect_futures = Vec::new();
        let fut = connect_tcp_local(peer, Some(local_addr), connect_timeout);
        connect_futures.push(
            async move {
                let conn = fut.await?;
                Ok((conn, None, "TCP"))
            }
            .boxed(),
        );
        if let Some(udp_socket_nat) = udp_socket_nat {
            connect_futures.push(udp_nat_connect(udp_socket_nat, "UDP", connect_timeout).boxed());
        }
        if let Some(udp_socket_v6) = udp_socket_v6 {
            connect_futures.push(udp_nat_connect(udp_socket_v6, "IPv6", connect_timeout).boxed());
        }
        // Run all connection attempts concurrently, return the first successful one
        let (mut conn, kcp, mut typ) = match select_ok(connect_futures).await {
            Ok(conn) => (Ok(conn.0 .0), conn.0 .1, conn.0 .2),
            Err(e) => (Err(e), None, ""),
        };

        let mut direct = !conn.is_err();
        if interface.is_force_relay() || conn.is_err() {
            if !relay_server.is_empty() {
                let switch_code = interface.get_switch_code();
                conn = Self::request_relay(
                    peer_id,
                    relay_server.to_owned(),
                    rendezvous_server,
                    !signed_id_pk.is_empty(),
                    key,
                    token,
                    conn_type,
                    &switch_code,
                )
                .await
                .map(|(conn, rr)| {
                    interface.get_lch().write().unwrap().note_relay_response(&rr);
                    conn
                });
                if let Err(e) = conn {
                    // this direct is mainly used by on_establish_connection_error, so we update it here before bail
                    interface.update_direct(Some(false));
                    bail!("Failed to connect via relay server: {}", e);
                }
                typ = "Relay";
                direct = false;
            } else {
                bail!("Failed to make direct connection to remote desktop");
            }
        }
        let mut conn = conn?;
        log::info!(
            "{:?} used to establish {typ} connection with {} punch",
            start.elapsed(),
            punch_type
        );
        let res = Self::secure_connection(peer_id, signed_id_pk, key, &mut conn).await;
        let pk: PeerKeys = match res {
            Ok(pk) => pk,
            Err(e) => {
                // this direct is mainly used by on_establish_connection_error, so we update it here before bail
                interface.update_direct(Some(direct));
                bail!(e);
            }
        };
        log::debug!("{} punch secure_connection ok", punch_type);
        Ok((conn, direct, pk, kcp, typ))
    }

    /// Establish secure connection with the server.
    ///
    /// With a server key in the settings every gap ends the connection, as in NeoDesk Viewer
    /// (neodeskapp/neodesk#786): the server must send the device's identity key signed for
    /// this ID, and the device must sign its session key with that identity. RustDesk instead
    /// goes on unencrypted when the device's signature doesn't match ("pk mismatch, fall back
    /// to non-secure") and asks the operator first, so someone on the way who changes one byte
    /// gets the session in the clear. RustDesk's fallback is there for a device whose key the
    /// server hasn't taken yet: the empty PublicKey it sends makes the device register its key
    /// again. That message still goes out before the connection ends, so such a device on a
    /// RustDesk server connects at the next attempt, encrypted.
    ///
    /// Without a server key nothing can be checked: the connection goes on unencrypted and
    /// the operator is asked first, as in RustDesk. NeoDesk Desktop has no built-in key.
    async fn secure_connection(
        peer_id: &str,
        signed_id_pk: Vec<u8>,
        key: &str,
        conn: &mut Stream,
    ) -> ResultType<PeerKeys> {
        if key.is_empty() {
            log::warn!("No server key in the settings: the device can't be checked, and the connection won't be encrypted");
            // send an empty message out in case server is setting up secure and waiting for first message
            conn.send(&Message::new()).await?;
            return Ok(PeerKeys::default());
        }
        let sign_pk = match peer_identity_key(peer_id, &signed_id_pk, key) {
            Ok(pk) => pk,
            Err(refusal) => {
                log::error!("{}", refusal);
                bail!(refusal);
            }
        };
        let option_pk = Some(sign_pk.0.to_vec());
        let bytes = match timeout(READ_TIMEOUT, conn.next()).await? {
            Some(res) => res?,
            None => bail!("Reset by the peer"),
        };
        let si = match Message::parse_from_bytes(&bytes).ok().and_then(|m| m.union) {
            Some(message::Union::SignedId(si)) => si,
            _ => {
                log::error!("{}", HANDSHAKE_NO_SIGNED_ID);
                bail!(HANDSHAKE_NO_SIGNED_ID);
            }
        };
        let Ok((id, their_pk_b, kx_version, kem_pk)) =
            crate::common::decode_id_pk_kx(&si.id, &sign_pk)
        else {
            log::error!("{}", HANDSHAKE_SIGNATURE_MISMATCH);
            // RustDesk's "update your key" message, so a device whose key changed registers it
            // again; the connection ends all the same (see above).
            let mut msg_out = Message::new();
            msg_out.set_public_key(PublicKey::new());
            allow_err!(timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await);
            bail!(HANDSHAKE_SIGNATURE_MISMATCH);
        };
        if id != peer_id {
            log::error!("{}", HANDSHAKE_OTHER_ID);
            bail!(HANDSHAKE_OTHER_ID);
        }
        // The highest version both speak. The peer's offer is inside its
        // signed identity, and the pick goes into the transcript, so a
        // change to either in transit leaves the two sides unable to read
        // each other rather than on an older version.
        // "Handshake failed" keeps the window from trying again
        // ([`check_if_retry`]): the device would sign the same again
        let unusable = |err| anyhow!("Handshake failed: the key of the other computer is not usable: {err}");
        let picked = kx2::offered(kx_version, &kem_pk).map_err(unusable)?;
        // The server's minimum (kx_minimum.rs): a device that offers only
        // older versions gets no session key
        if let Some(refusal) = crate::kx_minimum::refusal(picked) {
            log::error!("{refusal}");
            bail!(refusal);
        }
        if picked == kx2::VERSION {
            // Nothing of an older version goes out beside it
            let (ciphertext, keys) =
                kx2::initiate(&kem_pk, kx2::signed_bytes(&si.id)).map_err(unusable)?;
            let mut msg_out = Message::new();
            msg_out.set_public_key(PublicKey {
                nd_kem_ct: ciphertext.into(),
                ..Default::default()
            });
            let caller_handshake = msg_out.write_to_bytes().unwrap_or_default();
            timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
            conn.set_session_keys(keys)?;
            log::info!("Peer connection secured with key exchange version {picked}");
            return Ok(PeerKeys {
                identity: option_pk,
                device_handshake: si.id.to_vec(),
                caller_handshake,
            });
        }
        let (asymmetric_value, symmetric_value, key) = create_symmetric_key_msg(their_pk_b);
        let mut msg_out = Message::new();
        msg_out.set_public_key(PublicKey {
            asymmetric_value: asymmetric_value.clone(),
            symmetric_value,
            kx_version: picked,
            ..Default::default()
        });
        let caller_handshake = msg_out.write_to_bytes().unwrap_or_default();
        timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
        conn.set_negotiated_key(
            key,
            true,
            &hbb_common::tcp::KxTranscript {
                initiator_pk: &asymmetric_value,
                responder_pk: &their_pk_b,
                advertised: kx_version,
                picked,
            },
        )?;
        log::info!(
            "Peer connection secured with key exchange version {} (peer offered {})",
            picked,
            kx_version
        );
        Ok(PeerKeys {
            identity: option_pk,
            device_handshake: si.id.to_vec(),
            caller_handshake,
        })
    }

    /// Request a relay connection to the server.
    async fn request_relay(
        peer: &str,
        relay_server: String,
        rendezvous_server: &str,
        secure: bool,
        key: &str,
        token: &str,
        conn_type: ConnType,
        switch_code: &str,
    ) -> ResultType<(Stream, RelayResponse)> {
        let mut succeed = false;
        let mut uuid = "".to_owned();
        let mut response = RelayResponse::new();
        let mut ipv4 = true;

        for i in 1..=3 {
            // use different socket due to current hbbs implementation requiring different nat address for each attempt
            let mut socket = connect_tcp(rendezvous_server, CONNECT_TIMEOUT)
                .await
                .with_context(|| "Failed to connect to rendezvous server")?;

            if !key.is_empty() && (!token.is_empty() || !switch_code.is_empty()) {
                secure_tcp(&mut socket, key).await?;
            }

            ipv4 = socket.local_addr().is_ipv4();
            let mut msg_out = RendezvousMessage::new();
            uuid = Uuid::new_v4().to_string();
            log::info!(
                "#{} request relay attempt, id: {}, uuid: {}, relay_server: {}, secure: {}",
                i,
                peer,
                uuid,
                relay_server,
                secure,
            );
            msg_out.set_request_relay(RequestRelay {
                id: peer.to_owned(),
                token: token.to_owned(),
                uuid: uuid.clone(),
                relay_server: relay_server.clone(),
                secure,
                switch_code: switch_code.to_owned(),
                ..Default::default()
            });
            socket.send(&msg_out).await?;

            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(CONNECT_TIMEOUT)).await
            {
                if let Some(rendezvous_message::Union::RelayResponse(rs)) = msg_in.union {
                    if !rs.refuse_reason.is_empty() {
                        bail!(punch_hole_refusal(&rs.refuse_reason, signed_in_to_neodesk())
                            .to_owned());
                    }
                    response = rs;
                    succeed = true;
                    break;
                }
            }
        }
        if !succeed {
            bail!("Timeout");
        }
        let conn = Self::create_relay(peer, uuid, relay_server, key, conn_type, ipv4).await?;
        Ok((conn, response))
    }

    /// Create a relay connection to the server.
    async fn create_relay(
        peer: &str,
        uuid: String,
        relay_server: String,
        key: &str,
        conn_type: ConnType,
        ipv4: bool,
    ) -> ResultType<Stream> {
        crate::common::check_relay_uuid(&uuid)?;
        // The proxy's address family does not constrain the relay target.
        let relay_server = check_port(relay_server, RELAY_PORT);
        let use_ws_proxy = Config::is_proxy() && is_ws_endpoint(&check_ws(&relay_server));
        let mut conn = connect_tcp(
            ipv4_to_ipv6(relay_server, ipv4 || use_ws_proxy),
            CONNECT_TIMEOUT,
        )
        .await
        .with_context(|| "Failed to connect to relay server")?;
        let mut msg_out = RendezvousMessage::new();
        msg_out.set_request_relay(RequestRelay {
            licence_key: key.to_owned(),
            id: peer.to_owned(),
            uuid,
            conn_type: conn_type.into(),
            ..Default::default()
        });
        conn.send(&msg_out).await?;
        Ok(conn)
    }

    #[inline]
    #[cfg(feature = "flutter")]
    #[cfg(not(target_os = "ios"))]
    pub fn set_is_text_clipboard_required(b: bool) {
        CLIPBOARD_STATE.lock().unwrap().is_text_required = b;
    }

    #[inline]
    #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
    pub fn set_is_file_clipboard_required(b: bool) {
        CLIPBOARD_STATE.lock().unwrap().is_file_required = b;
    }

    #[cfg(not(target_os = "ios"))]
    fn try_stop_clipboard() {
        // Disconnected Flutter sessions may keep UI handlers alive, so only connected sessions
        // should block clipboard cleanup.
        #[cfg(feature = "flutter")]
        if crate::flutter::sessions::has_connected_sessions_running(ConnType::DEFAULT_CONN) {
            return;
        }
        #[cfg(not(target_os = "android"))]
        clipboard_listener::unsubscribe(Self::CLIENT_CLIPBOARD_NAME);
        CLIPBOARD_STATE.lock().unwrap().running = false;
        #[cfg(all(feature = "unix-file-copy-paste", target_os = "linux"))]
        if let Err(e) = crate::clipboard::try_empty_clipboard_files_sync(
            crate::clipboard::ClipboardSide::Client,
            0,
        ) {
            log::error!("Failed to empty client clipboard files: {}", e);
        }
        #[cfg(all(feature = "unix-file-copy-paste", target_os = "linux"))]
        clipboard::platform::unix::fuse::uninit_fuse_context(true);
    }

    // `try_start_clipboard` is called by all session when connection is established. (When handling peer info).
    // This function only create one thread with a loop, the loop is shared by all sessions.
    // After all sessions are end, the loop exists.
    //
    // If clipboard update is detected, the text will be sent to all sessions by `send_clipboard_msg`.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_clipboard(
        _client_clip_ctx: Option<ClientClipboardContext>,
    ) -> Option<UnboundedReceiver<()>> {
        let mut clipboard_lock = CLIPBOARD_STATE.lock().unwrap();
        if clipboard_lock.running {
            return None;
        }

        let (tx_cb_result, rx_cb_result) = mpsc::channel();
        if let Err(e) =
            clipboard_listener::subscribe(Self::CLIENT_CLIPBOARD_NAME.to_owned(), tx_cb_result)
        {
            log::error!("Failed to subscribe clipboard listener: {}", e);
            return None;
        }

        clipboard_lock.running = true;
        let (tx_started, rx_started) = unbounded_channel();

        log::info!("Start client clipboard loop");
        std::thread::spawn(move || {
            let mut handler = ClientClipboardHandler {
                ctx: None,
                #[cfg(not(feature = "flutter"))]
                client_clip_ctx: _client_clip_ctx,
            };

            tx_started.send(()).ok();
            loop {
                if !CLIPBOARD_STATE.lock().unwrap().running {
                    break;
                }
                match rx_cb_result.recv_timeout(Duration::from_millis(CLIPBOARD_INTERVAL)) {
                    Ok(CallbackResult::Next) => {
                        handler.check_clipboard();
                    }
                    Ok(CallbackResult::Stop) => {
                        log::debug!("Clipboard listener stopped");
                        break;
                    }
                    Ok(CallbackResult::StopWithError(err)) => {
                        log::error!("Clipboard listener stopped with error: {}", err);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        log::error!("Clipboard listener disconnected");
                        break;
                    }
                }
            }
            log::info!("Stop client clipboard loop");
            CLIPBOARD_STATE.lock().unwrap().running = false;
        });

        Some(rx_started)
    }

    #[cfg(target_os = "android")]
    fn try_start_clipboard(_p: Option<()>) -> Option<UnboundedReceiver<()>> {
        let mut clipboard_lock = CLIPBOARD_STATE.lock().unwrap();
        if clipboard_lock.running {
            return None;
        }
        clipboard_lock.running = true;

        log::info!("Start client clipboard loop");
        std::thread::spawn(move || {
            loop {
                if !CLIPBOARD_STATE.lock().unwrap().running {
                    break;
                }
                if !CLIPBOARD_STATE.lock().unwrap().is_text_required {
                    std::thread::sleep(Duration::from_millis(CLIPBOARD_INTERVAL));
                    continue;
                }

                if let Some(msg) = crate::clipboard::get_clipboards_msg(true) {
                    crate::flutter::send_clipboard_msg(msg, false);
                }

                std::thread::sleep(Duration::from_millis(CLIPBOARD_INTERVAL));
            }
            log::info!("Stop client clipboard loop");
            CLIPBOARD_STATE.lock().unwrap().running = false;
        });

        None
    }
}

#[cfg(not(target_os = "ios"))]
impl ClipboardState {
    fn new() -> Self {
        Self {
            #[cfg(feature = "flutter")]
            is_text_required: true,
            #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
            is_file_required: true,
            running: false,
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct ClientClipboardHandler {
    ctx: Option<crate::clipboard::ClipboardContext>,
    #[cfg(not(feature = "flutter"))]
    client_clip_ctx: Option<ClientClipboardContext>,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl ClientClipboardHandler {
    fn is_text_required(&self) -> bool {
        #[cfg(feature = "flutter")]
        {
            CLIPBOARD_STATE.lock().unwrap().is_text_required
        }
        #[cfg(not(feature = "flutter"))]
        {
            self.client_clip_ctx
                .as_ref()
                .map(|ctx| ctx.cfg.is_text_clipboard_required())
                .unwrap_or(false)
        }
    }

    #[cfg(feature = "unix-file-copy-paste")]
    fn is_file_required(&self) -> bool {
        #[cfg(feature = "flutter")]
        {
            CLIPBOARD_STATE.lock().unwrap().is_file_required
        }
        #[cfg(not(feature = "flutter"))]
        {
            self.client_clip_ctx
                .as_ref()
                .map(|ctx| ctx.cfg.is_file_clipboard_required())
                .unwrap_or(false)
        }
    }

    fn check_clipboard(&mut self) {
        if CLIPBOARD_STATE.lock().unwrap().running {
            #[cfg(feature = "unix-file-copy-paste")]
            if let Some(urls) = check_clipboard_files(&mut self.ctx, ClipboardSide::Client, false) {
                if !urls.is_empty() {
                    #[cfg(target_os = "macos")]
                    if crate::clipboard::is_file_url_set_by_rustdesk(&urls) {
                        return;
                    }
                    if self.is_file_required() {
                        match clipboard::platform::unix::serv_files::sync_files(&urls) {
                            Ok(()) => {
                                let msg = crate::clipboard_file::clip_2_msg(
                                    unix_file_clip::get_format_list(),
                                );
                                self.send_msg(msg, true);
                            }
                            Err(e) => {
                                log::error!("Failed to sync clipboard files: {}", e);
                            }
                        }
                        return;
                    }
                }
            }

            if let Some(msg) = check_clipboard(&mut self.ctx, ClipboardSide::Client, false) {
                if self.is_text_required() {
                    self.send_msg(msg, false);
                }
            }
        }
    }

    #[inline]
    #[cfg(feature = "flutter")]
    fn send_msg(&self, msg: Message, _is_file: bool) {
        crate::flutter::send_clipboard_msg(msg, _is_file);
    }

    #[cfg(not(feature = "flutter"))]
    fn send_msg(&self, msg: Message, _is_file: bool) {
        if let Some(ctx) = &self.client_clip_ctx {
            #[cfg(feature = "unix-file-copy-paste")]
            if _is_file {
                if ctx.is_file_supported {
                    let _ = ctx.tx.send(Data::Message(msg));
                }
                return;
            }

            let pi = ctx.cfg.lc.read().unwrap().peer_info.clone();
            if let Some(pi) = pi.as_ref() {
                if let Some(message::Union::MultiClipboards(multi_clipboards)) = &msg.union {
                    if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(
                        &pi.version,
                        &pi.platform,
                        multi_clipboards,
                    ) {
                        let _ = ctx.tx.send(Data::Message(msg_out));
                        return;
                    }
                }
            }
            let _ = ctx.tx.send(Data::Message(msg));
        }
    }
}

/// Audio handler for the [`Client`].
#[derive(Default)]
pub struct AudioHandler {
    audio_decoder: Option<(AudioDecoder, Vec<f32>)>,
    #[cfg(target_os = "linux")]
    simple: Option<psimple::Simple>,
    #[cfg(not(target_os = "linux"))]
    audio_buffer: AudioBuffer,
    sample_rate: (u32, u32),
    #[cfg(not(target_os = "linux"))]
    audio_stream: Option<Box<dyn StreamTrait>>,
    channels: u16,
    #[cfg(not(target_os = "linux"))]
    device_channel: u16,
    #[cfg(not(target_os = "linux"))]
    ready: Arc<std::sync::Mutex<bool>>,
}

#[cfg(not(target_os = "linux"))]
struct AudioBuffer(
    pub Arc<std::sync::Mutex<ringbuf::HeapRb<f32>>>,
    usize,
    [usize; 30],
);

#[cfg(not(target_os = "linux"))]
impl Default for AudioBuffer {
    fn default() -> Self {
        Self(
            Arc::new(std::sync::Mutex::new(
                ringbuf::HeapRb::<f32>::new(48000 * 2 * AUDIO_BUFFER_MS / 1000), // 48000hz, 2 channel
            )),
            48000 * 2,
            [0; 30],
        )
    }
}

#[cfg(not(target_os = "linux"))]
impl AudioBuffer {
    pub fn resize(&mut self, sample_rate: usize, channels: usize) {
        let capacity = sample_rate * channels * AUDIO_BUFFER_MS / 1000;
        let old_capacity = self.0.lock().unwrap().capacity();
        if capacity != old_capacity {
            *self.0.lock().unwrap() = ringbuf::HeapRb::<f32>::new(capacity);
            self.1 = sample_rate * channels;
            log::info!("Audio buffer resized from {old_capacity} to {capacity}");
        }
    }

    fn try_shrink(&mut self, having: usize) {
        extern crate chrono;
        use chrono::prelude::*;

        let mut i = (having * 10) / self.1;
        if i > 29 {
            i = 29;
        }
        self.2[i] += 1;

        #[allow(non_upper_case_globals)]
        static mut tms: i64 = 0;
        let dt = Local::now().timestamp_millis();
        unsafe {
            if tms == 0 {
                tms = dt;
                return;
            } else if dt < tms + 12000 {
                return;
            }
            tms = dt;
        }

        // the safer water mark to drop
        let mut zero = 0;
        // the water mark taking most of time
        let mut max = 0;
        for i in 0..30 {
            if self.2[i] == 0 && zero == i {
                zero += 1;
            }

            if self.2[i] > self.2[max] {
                self.2[max] = 0;
                max = i;
            } else {
                self.2[i] = 0;
            }
        }
        zero = zero * 2 / 3;

        // how many data can be dropped:
        // 1. will not drop if buffered data is less than 600ms
        // 2. choose based on min(zero, max)
        const N: usize = 4;
        self.2[max] = 0;
        if max < 6 {
            return;
        } else if max > zero * N {
            max = zero * N;
        }

        let mut lock = self.0.lock().unwrap();
        let cap = lock.capacity();
        let having = lock.occupied_len();
        let skip = (cap * max / (30 * N) + 1) & (!1);
        if (having > skip * 3) && (skip > 0) {
            lock.skip(skip);
            log::info!("skip {skip}, based {max} {zero}");
        }
    }

    /// append pcm to audio buffer, if buffered data
    /// exceeds AUDIO_BUFFER_MS,  only AUDIO_BUFFER_MS
    /// will be kept.
    fn append_pcm2(&self, buffer: &[f32]) -> usize {
        let mut lock = self.0.lock().unwrap();
        let cap = lock.capacity();
        if buffer.len() > cap {
            lock.push_slice_overwrite(buffer);
            return cap;
        }

        let having = lock.occupied_len() + buffer.len();
        if having > cap {
            lock.skip(having - cap);
        }
        lock.push_slice_overwrite(buffer);
        lock.occupied_len()
    }

    /// append pcm to audio buffer, trying to drop data
    /// when data is too much (per 12 seconds) based
    /// statistics.
    pub fn append_pcm(&mut self, buffer: &[f32]) {
        let having = self.append_pcm2(buffer);
        self.try_shrink(having);
    }
}

impl AudioHandler {
    #[cfg(target_os = "linux")]
    fn start_audio(&mut self, format0: AudioFormat) -> ResultType<()> {
        use psimple::Simple;
        use pulse::sample::{Format, Spec};
        use pulse::stream::Direction;

        let spec = Spec {
            format: Format::F32le,
            channels: format0.channels as _,
            rate: format0.sample_rate as _,
        };
        if !spec.is_valid() {
            bail!("Invalid audio format");
        }

        self.simple = Some(Simple::new(
            None,                   // Use the default server
            &crate::get_app_name(), // Our application’s name
            Direction::Playback,    // We want a playback stream
            None,                   // Use the default device
            "playback",             // Description of our stream
            &spec,                  // Our sample format
            None,                   // Use default channel map
            None,                   // Use default buffering attributes
        )?);
        self.sample_rate = (format0.sample_rate, format0.sample_rate);
        Ok(())
    }

    /// Start the audio playback.
    #[cfg(not(target_os = "linux"))]
    fn start_audio(&mut self, format0: AudioFormat) -> ResultType<()> {
        let device = AUDIO_HOST
            .default_output_device()
            .with_context(|| "Failed to get default output device")?;
        log::info!(
            "Using default output device: \"{}\"",
            device.name().unwrap_or("".to_owned())
        );
        let config = device.default_output_config().map_err(|e| anyhow!(e))?;
        let sample_format = config.sample_format();
        log::info!("Default output format: {:?}", config);
        log::info!("Remote input format: {:?}", format0);
        #[allow(unused_mut)]
        let mut config: StreamConfig = config.into();
        #[cfg(not(target_os = "ios"))]
        {
            // this makes ios audio output not work
            config.buffer_size = cpal::BufferSize::Fixed(64);
        }

        self.sample_rate = (format0.sample_rate, config.sample_rate.0);
        let mut build_output_stream = |config: StreamConfig| match sample_format {
            cpal::SampleFormat::I8 => self.build_output_stream::<i8>(&config, &device),
            cpal::SampleFormat::I16 => self.build_output_stream::<i16>(&config, &device),
            cpal::SampleFormat::I32 => self.build_output_stream::<i32>(&config, &device),
            cpal::SampleFormat::I64 => self.build_output_stream::<i64>(&config, &device),
            cpal::SampleFormat::U8 => self.build_output_stream::<u8>(&config, &device),
            cpal::SampleFormat::U16 => self.build_output_stream::<u16>(&config, &device),
            cpal::SampleFormat::U32 => self.build_output_stream::<u32>(&config, &device),
            cpal::SampleFormat::U64 => self.build_output_stream::<u64>(&config, &device),
            cpal::SampleFormat::F32 => self.build_output_stream::<f32>(&config, &device),
            cpal::SampleFormat::F64 => self.build_output_stream::<f64>(&config, &device),
            f => bail!("unsupported audio format: {:?}", f),
        };
        if config.channels > format0.channels as _ {
            let no_rechannel_config = StreamConfig {
                channels: format0.channels as _,
                ..config.clone()
            };
            if let Err(_) = build_output_stream(no_rechannel_config) {
                build_output_stream(config)?;
            }
        } else {
            build_output_stream(config)?;
        }

        Ok(())
    }

    /// Handle audio format and create an audio decoder.
    pub fn handle_format(&mut self, f: AudioFormat) {
        if !is_supported_audio_channel_count(f.channels) {
            log::error!("Unsupported audio channel count: {}", f.channels);
            return;
        }
        match AudioDecoder::new(f.sample_rate, if f.channels > 1 { Stereo } else { Mono }) {
            Ok(d) => {
                let buffer = vec![0.; f.sample_rate as usize * f.channels as usize];
                self.audio_decoder = Some((d, buffer));
                self.channels = f.channels as _;
                allow_err!(self.start_audio(f));
            }
            Err(err) => {
                log::error!("Failed to create audio decoder: {}", err);
            }
        }
    }

    /// Handle audio frame and play it.
    #[inline]
    pub fn handle_frame(&mut self, frame: AudioFrame) {
        #[cfg(not(target_os = "linux"))]
        if self.audio_stream.is_none() || !self.ready.lock().unwrap().clone() {
            return;
        }
        #[cfg(target_os = "linux")]
        if self.simple.is_none() {
            log::debug!("PulseAudio simple binding does not exists");
            return;
        }
        self.audio_decoder.as_mut().map(|(d, buffer)| {
            if let Ok(n) = d.decode_float(&frame.data, buffer, false) {
                let channels = self.channels;
                let n = n * (channels as usize);
                #[cfg(not(target_os = "linux"))]
                {
                    let sample_rate0 = self.sample_rate.0;
                    let sample_rate = self.sample_rate.1;
                    let mut buffer = buffer[0..n].to_owned();
                    if sample_rate != sample_rate0 {
                        buffer = crate::audio_resample(
                            &buffer[0..n],
                            sample_rate0,
                            sample_rate,
                            channels,
                        );
                    }
                    if self.channels != self.device_channel {
                        buffer = crate::audio_rechannel(
                            buffer,
                            sample_rate,
                            sample_rate,
                            self.channels,
                            self.device_channel,
                        );
                    }
                    self.audio_buffer.append_pcm(&buffer);
                }
                #[cfg(target_os = "linux")]
                {
                    let data_u8 =
                        unsafe { std::slice::from_raw_parts::<u8>(buffer.as_ptr() as _, n * 4) };
                    self.simple.as_mut().map(|x| x.write(data_u8));
                }
            }
        });
    }

    /// Build audio output stream for current device.
    #[cfg(not(target_os = "linux"))]
    fn build_output_stream<T: cpal::Sample + cpal::SizedSample + cpal::FromSample<f32>>(
        &mut self,
        config: &StreamConfig,
        device: &Device,
    ) -> ResultType<()> {
        self.device_channel = config.channels;
        let err_fn = move |err| {
            // too many errors, will improve later
            log::trace!("an error occurred on stream: {}", err);
        };
        self.audio_buffer
            .resize(config.sample_rate.0 as _, config.channels as _);
        let audio_buffer = self.audio_buffer.0.clone();
        let ready = self.ready.clone();
        let timeout = None;
        let stream = device.build_output_stream(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                if !*ready.lock().unwrap() {
                    *ready.lock().unwrap() = true;
                }

                let mut n = data.len();
                let mut lock = audio_buffer.lock().unwrap();
                let mut having = lock.occupied_len();
                // android two timestamps, one from zero, another not
                #[cfg(not(target_os = "android"))]
                if having < n {
                    let tms = info.timestamp();
                    let how_long = tms
                        .playback
                        .duration_since(&tms.callback)
                        .unwrap_or(Duration::from_millis(0));

                    // must long enough to fight back scheuler delay
                    if how_long > Duration::from_millis(6) && how_long < Duration::from_millis(3000)
                    {
                        drop(lock);
                        std::thread::sleep(how_long.div_f32(1.2));
                        lock = audio_buffer.lock().unwrap();
                        having = lock.occupied_len();
                    }

                    if having < n {
                        n = having;
                    }
                }
                #[cfg(target_os = "android")]
                if having < n {
                    n = having;
                }
                let mut elems = vec![0.0f32; n];
                if n > 0 {
                    lock.pop_slice(&mut elems);
                }
                drop(lock);

                let mut input = elems.into_iter();
                for sample in data.iter_mut() {
                    *sample = match input.next() {
                        Some(x) => T::from_sample(x),
                        _ => T::from_sample(0.),
                    };
                }
            },
            err_fn,
            timeout,
        )?;
        stream.play()?;
        self.audio_stream = Some(Box::new(stream));
        Ok(())
    }
}

fn is_supported_audio_channel_count(channels: u32) -> bool {
    (1..=2).contains(&channels)
}

#[cfg(test)]
mod audio_format_tests {
    use super::is_supported_audio_channel_count;

    #[test]
    fn only_mono_and_stereo_are_supported() {
        assert!(is_supported_audio_channel_count(1));
        assert!(is_supported_audio_channel_count(2));
        assert!(!is_supported_audio_channel_count(0));
        assert!(!is_supported_audio_channel_count(u32::MAX));
    }
}

/// Video handler for the [`Client`].
pub struct VideoHandler {
    decoder: Decoder,
    pub rgb: ImageRgb,
    pub texture: ImageTexture,
    recorder: Option<(Uuid, Recorder)>,
    record_error: Option<(Uuid, String)>,
    _display: usize, // useful for debug
    fail_counter: usize,
    first_frame: bool,
}

impl VideoHandler {
    #[cfg(feature = "flutter")]
    pub fn get_adapter_luid() -> Option<i64> {
        crate::flutter::get_adapter_luid()
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_adapter_luid() -> Option<i64> {
        None
    }

    /// Create a new video handler.
    pub fn new(format: CodecFormat, _display: usize) -> Self {
        let luid = Self::get_adapter_luid();
        log::info!("new video handler for display #{_display}, format: {format:?}, luid: {luid:?}");
        let rgba_format =
            if cfg!(feature = "flutter") && (cfg!(windows) || cfg!(target_os = "linux")) {
                ImageFormat::ABGR
            } else {
                ImageFormat::ARGB
            };
        VideoHandler {
            decoder: Decoder::new(format, luid),
            rgb: ImageRgb::new(rgba_format, crate::get_dst_align_rgba()),
            texture: Default::default(),
            recorder: Default::default(),
            record_error: None,
            _display,
            fail_counter: 0,
            first_frame: true,
        }
    }

    /// Handle a new video frame.
    #[inline]
    pub fn handle_frame(
        &mut self,
        vf: VideoFrame,
        pixelbuffer: &mut bool,
        chroma: &mut Option<Chroma>,
    ) -> ResultType<bool> {
        let format = CodecFormat::from(&vf);
        if format != self.decoder.format() {
            self.reset(Some(format));
        }
        match &vf.union {
            Some(frame) => {
                let res = self.decoder.handle_video_frame(
                    frame,
                    &mut self.rgb,
                    &mut self.texture,
                    pixelbuffer,
                    chroma,
                );
                if res.as_ref().is_ok_and(|x| *x) {
                    self.fail_counter = 0;
                } else {
                    if self.fail_counter < usize::MAX {
                        if self.first_frame && self.fail_counter < MAX_DECODE_FAIL_COUNTER {
                            log::error!("decode first frame failed");
                            self.fail_counter = MAX_DECODE_FAIL_COUNTER;
                        } else {
                            self.fail_counter += 1;
                        }
                        log::error!(
                            "Failed to handle video frame, fail counter: {}",
                            self.fail_counter
                        );
                    }
                }
                self.first_frame = false;
                if let Some((attempt, recorder)) = self.recorder.as_mut() {
                    let (w, h) = if *pixelbuffer {
                        (self.rgb.w, self.rgb.h)
                    } else {
                        (self.texture.w, self.texture.h)
                    };
                    if let Err(err) = recorder.write_frame(frame, w, h) {
                        log::error!("Recording display {}: {err}", self._display);
                        self.record_error = Some((*attempt, recorder.directory().to_owned()));
                        self.recorder = None;
                    }
                }
                res
            }
            _ => Ok(false),
        }
    }

    /// Reset the decoder, change format if it is Some
    pub fn reset(&mut self, format: Option<CodecFormat>) {
        log::info!(
            "reset video handler for display #{}, format: {format:?}",
            self._display
        );
        #[cfg(target_os = "macos")]
        self.rgb.set_align(crate::get_dst_align_rgba());
        let luid = Self::get_adapter_luid();
        let format = format.unwrap_or(self.decoder.format());
        self.decoder = Decoder::new(format, luid);
        self.fail_counter = 0;
        self.first_frame = true;
    }

    /// Start or stop screen record.
    fn record_screen(&mut self, attempt: Option<Uuid>, id: String, camera: bool) {
        self.recorder = None;
        self.record_error = None;
        if let Some(attempt) = attempt {
            let dir = crate::ui_interface::video_save_directory(false);
            match Recorder::new(RecorderContext {
                server: false,
                id,
                dir: dir.clone(),
                display_idx: self._display,
                camera,
                tx: None,
                open: None,
            }) {
                Ok(recorder) => self.recorder = Some((attempt, recorder)),
                Err(err) => {
                    log::error!("Starting recording: {err}");
                    self.record_error = Some((attempt, dir));
                }
            }
        }
    }
}

// The source of sent password
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum PasswordSource {
    PersonalAb(Vec<u8>),
    SharedAb(String),
    Undefined,
}

impl Default for PasswordSource {
    fn default() -> Self {
        PasswordSource::Undefined
    }
}

impl PasswordSource {
    // Whether the password is personal ab password
    pub fn is_personal_ab(&self, password: &[u8]) -> bool {
        if password.is_empty() {
            return false;
        }
        match self {
            PasswordSource::PersonalAb(p) => p == password,
            _ => false,
        }
    }

    // Whether the password is shared ab password
    pub fn is_shared_ab(&self, password: &[u8], hash: &Hash) -> bool {
        if password.is_empty() {
            return false;
        }
        match self {
            PasswordSource::SharedAb(p) => Self::equal(p, password, hash),
            _ => false,
        }
    }

    //  Whether the password equals to the connected password
    fn equal(password: &str, connected_password: &[u8], hash: &Hash) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(password);
        hasher.update(&hash.salt);
        let res = hasher.finalize();
        connected_password[..] == res[..]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConnToken {
    password: Vec<u8>,
    password_source: PasswordSource,
    session_id: u64,
}

/// What someone typed to reach a computer: `<id>[/r][@<server>[?key=<key>]]`.
#[derive(Debug, Default, PartialEq)]
pub struct TypedId {
    /// `<id>` or `<id>@<server>`, the name its session and settings go by.
    pub id: String,
    /// The ID, the server and its key, when it is at another server.
    other_server: Option<(String, String, String)>,
    /// `/r`: only through a relay.
    relay: bool,
}

impl TypedId {
    pub fn parse(typed: &str) -> Self {
        let mut parts = typed.split('@');
        let first = parts.next().unwrap_or_default();
        let real_id = crate::ui_interface::handle_relay_id(first).to_owned();
        let relay = real_id != first;
        let mut server_and_args = parts.next().unwrap_or_default().split('?');
        let server = server_and_args.next().unwrap_or_default();
        // NeoDesk: ignore @public; keep peer id and use configured Network server only.
        if server.is_empty() || server == PUBLIC_SERVER {
            return Self { id: real_id, other_server: None, relay };
        }
        let key = server_and_args
            .next()
            .unwrap_or_default()
            .split('&')
            .filter_map(|arg| arg.split_once('='))
            .filter(|(name, _)| name.to_lowercase() == "key")
            .last()
            .map_or("", |(_, key)| key);
        Self {
            id: format!("{real_id}@{server}"),
            other_server: Some((real_id, server.to_owned(), key.to_owned())),
            relay,
        }
    }
}

/// Login config handler for [`Client`].
#[derive(Clone, Default)]
pub struct LoginConfigHandler {
    id: String,
    pub conn_type: ConnType,
    pub is_terminal_admin: bool,
    hash: Hash,
    password: Vec<u8>, // remember password for reconnect
    pub remember: bool,
    login_method: login_method::LoginMethod,
    config: PeerConfig,
    pub port_forward: (String, i32),
    /// Whether this login asks for one session for all of the tunnel's
    /// connections (port_forward_mux.rs).
    pub port_forward_multiplex: bool,
    /// The logins of this window's tunnels.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub tunnel_logins: Arc<crate::port_forward::TunnelLogins>,
    pub version: i64,
    features: Option<Features>,
    pub session_id: u64, // used for local <-> server communication
    pub supported_encoding: SupportedEncoding,
    restarting_remote_device: bool,
    // Start time of the restart grace window. On Windows the peer may briefly
    // reconnect before the real reboot disconnect.
    restart_remote_device_at: Option<Instant>,
    pub force_relay: bool,
    pub direct: Option<bool>,
    pub received: bool,
    switch_uuid: Option<String>,
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    switch_back_allowed: bool,
    /// The uuid this session started with, when the sides were switched.
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub switched_with: Option<Uuid>,
    pub save_ab_password_to_recent: bool, // true: connected with ab password
    pub other_server: Option<(String, String, String)>,
    pub custom_fps: Arc<Mutex<Option<usize>>>,
    pub last_auto_fps: Option<usize>,
    pub adapter_luid: Option<i64>,
    pub mark_unsupported: Vec<CodecFormat>,
    pub selected_windows_session_id: Option<u32>,
    pub peer_info: Option<PeerInfo>,
    password_source: PasswordSource, // where the sent password comes from
    /// The password sent last is the one this session logged in with
    /// before, sent again when it reconnects. When the other computer turns
    /// it down, its password changed meanwhile (a one-time password changes
    /// after each session): nobody typed a wrong one.
    password_from_last_login: bool,
    /// The password sent last, also after the other computer turned it down.
    sent_password: Vec<u8>,
    /// The password the other computer turned down last. A remembered one
    /// isn't sent a second time: after 7 wrong ones in a minute the device
    /// takes none for a while.
    refused_password: Vec<u8>,
    /// [`handle_hash`] knew no password and asked the person for one.
    pub asked_for_password: bool,
    shared_password: Option<String>, // Store the shared password
    pub enable_trusted_devices: bool,
    pub record_state: bool,
    /// Whether the first-display record state has been applied for this
    /// session yet. Stays on `self` (reused across `reconnect`), so the
    /// auto-record option is applied once, the first time a display is
    /// actually shown, even after earlier failed connection attempts; later
    /// first-display events (a real reconnect) keep what the viewer had.
    pub record_state_applied: bool,
    pub record_permission: bool,
    /// The one-time caller secret signal sent with the relay response of
    /// this connection (NeoDesk, A279); the login request carries it to the
    /// controlled side, which proves with it who connected.
    pub nd_caller_secret: String,
    /// This session's handshake and the device's identity key, for the
    /// trusted-device v2 proof the login request carries (trusted_device.rs).
    pub nd_peer_keys: PeerKeys,
    /// The trust secret made when the person ticked "Trust this device",
    /// kept until the login succeeds and then stored in the device's config
    /// (handle_peer_info); dropped if the device refused the code.
    pub nd_pending_trust: Option<Vec<u8>>,
    /// The person ticked "Trust this device" in this window's 2FA dialog. For a
    /// tunnel the window has no session of its own, so the connection that
    /// sends the code reads this and makes the key (port_forward.rs). Runtime
    /// only, never saved.
    pub nd_trust_requested: bool,
    /// The trust public key this session sent with its login proof, if any.
    /// A REQUIRE_2FA forgets the stored secret only when it was this key the
    /// device refused and the disk still holds it, so a window with a stale
    /// copy can't delete a newer secret another window stored (#1298).
    pub nd_sent_trust_key: Option<Vec<u8>>,
}

impl Deref for LoginConfigHandler {
    type Target = PeerConfig;

    fn deref(&self) -> &Self::Target {
        &self.config
    }
}

impl LoginConfigHandler {
    /// The state of one connection through a tunnel to `target`. Several of
    /// them log in at the same time, each with its own target, challenge and
    /// caller secret; [`Self::take_login`] brings a login back.
    pub fn for_tunnel_connection(&self, target: (String, i32)) -> Self {
        Self {
            port_forward: target,
            hash: Default::default(),
            nd_caller_secret: String::new(),
            // A tunnel connection has its own handshake, set after it connects
            nd_peer_keys: PeerKeys::default(),
            nd_pending_trust: None,
            nd_sent_trust_key: None,
            sent_password: Vec::new(),
            asked_for_password: false,
            direct: None,
            received: false,
            ..self.clone()
        }
    }

    /// Takes over what the login of a tunnel's connection found out, so the
    /// next one logs in the same way without asking.
    pub fn take_login(&mut self, connection: &Self) {
        self.hash = connection.hash.clone();
        self.take_password(connection);
        self.version = connection.version;
        self.features = connection.features.clone();
        self.supported_encoding = connection.supported_encoding.clone();
        self.peer_info = connection.peer_info.clone();
        self.direct = connection.direct;
        self.received = connection.received;
        // The connection saved the device's name and password there
        self.config = self.load_config();
    }

    /// Takes over the password of `newer`, and where it came from.
    pub fn take_password(&mut self, newer: &Self) {
        self.password = newer.password.clone();
        self.password_source = newer.password_source.clone();
        self.password_from_last_login = newer.password_from_last_login;
        self.shared_password = newer.shared_password.clone();
        self.refused_password = newer.refused_password.clone();
        self.remember = newer.remember;
    }

    /// Notes that the other computer turned down the password sent last.
    fn note_refused_password(&mut self) {
        self.password.clear();
        self.refused_password = self.sent_password.clone();
    }

    /// `password`, or none when the other computer turned it down already.
    fn unless_refused(&self, password: Vec<u8>) -> Vec<u8> {
        if password == self.refused_password {
            Vec::new()
        } else {
            password
        }
    }

    /// Whether another connection logged in with a newer password than the one
    /// `connection` sent.
    pub fn has_newer_password(&self, connection: &Self) -> bool {
        !self.password.is_empty() && self.password != connection.sent_password
    }

    /// Drops the password the device turned down for `connection`, so no other
    /// connection sends it again. A newer password stays: another connection
    /// may have logged in with it meanwhile.
    pub fn forget_refused_password(&mut self, connection: &Self) {
        if !connection.password.is_empty() || connection.sent_password.is_empty() {
            return;
        }
        if self.password == connection.sent_password {
            self.password.clear();
        }
        self.refused_password = connection.sent_password.clone();
        // Used once, as the first password
        self.shared_password = None;
    }

    /// Keeps the hashed `password` that goes out with the login, and whether
    /// it is `last`, the one this session logged in with before.
    fn note_sent_password(&mut self, password: Vec<u8>, last: &[u8]) {
        self.password_from_last_login = !password.is_empty() && password == last;
        self.sent_password = password.clone();
        self.password = password;
    }

    /// Keeps the caller secret of the relay response signal sent for this
    /// connection; a response without one clears it.
    pub fn note_relay_response(&mut self, rr: &RelayResponse) {
        self.nd_caller_secret = rr.nd_caller_secret.trim().to_owned();
    }

    /// The peer connection ended its handshake encrypted (`secured`) or not.
    /// The caller secret travels only encrypted: on a connection without a
    /// key it goes, and the login carries none.
    pub fn note_stream_secured(&mut self, secured: bool) {
        if !secured && !self.nd_caller_secret.is_empty() {
            log::warn!("The connection is not encrypted: the login carries no caller secret");
            self.nd_caller_secret.clear();
        }
    }

    /// Initialize the login config handler.
    ///
    /// # Arguments
    ///
    /// * `id` - id of peer
    /// * `conn_type` - Connection type enum.
    pub fn initialize(
        &mut self,
        id: String,
        conn_type: ConnType,
        switch_uuid: Option<String>,
        mut force_relay: bool,
        adapter_luid: Option<i64>,
        shared_password: Option<String>,
        conn_token: Option<String>,
        login_method: &str,
    ) {
        if id.split('@').nth(1).and_then(|server| server.split('?').next()) == Some(PUBLIC_SERVER) {
            log::error!(
                "Public RustDesk servers are disabled in NeoDesk. Configure your NeoDesk server in Network settings."
            );
        }
        let typed = TypedId::parse(&id);
        force_relay |= typed.relay;
        if typed.other_server.is_some() {
            self.other_server = typed.other_server;
        }

        self.id = typed.id;
        self.conn_type = conn_type;
        self.login_method = Default::default();
        if !login_method.is_empty() && !self.set_login_method(login_method) {
            log::warn!("Failed to initialize login method: {}", login_method);
        }
        let config = self.load_config();
        self.remember = !config.password.is_empty();
        self.config = config;

        let conn_token = conn_token
            .map(|x| serde_json::from_str::<ConnToken>(&x).ok())
            .flatten();
        let mut sid = 0;
        if let Some(token) = conn_token {
            sid = token.session_id;
            self.password = token.password; // use as last password
            self.password_source = token.password_source;
        }
        if sid == 0 {
            sid = rand::random();
            if sid == 0 {
                // you won the lottery
                sid = 1;
            }
        }
        self.session_id = sid;
        self.supported_encoding = Default::default();
        self.clear_restarting_remote_device();
        self.force_relay =
            config::option2bool("force-always-relay", &self.get_option("force-always-relay"))
                || force_relay
                || use_ws()
                || Config::is_proxy();
        if let Some((real_id, server, key)) = &self.other_server {
            let other_server_key = self.get_option("other-server-key");
            if !other_server_key.is_empty() && key.is_empty() {
                self.other_server = Some((real_id.to_owned(), server.to_owned(), other_server_key));
            }
        }

        self.direct = None;
        self.received = false;
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.switch_back_allowed = false;
            self.switched_with = None;
        }
        self.switch_uuid = switch_uuid;
        self.adapter_luid = adapter_luid;
        self.selected_windows_session_id = None;
        self.shared_password = shared_password;
        self.record_state = false;
        self.record_state_applied = false;
        self.record_permission = true;

        // `std::env::remove_var("IS_TERMINAL_ADMIN");` is called in `session_add_sync()` - `flutter_ffi.rs`.
        let is_terminal_admin = conn_type == ConnType::TERMINAL
            && std::env::var("IS_TERMINAL_ADMIN").map_or(false, |v| v == "Y");
        self.is_terminal_admin = is_terminal_admin;
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn allow_switch_back_once(&mut self, switched_with: Uuid) {
        self.switch_back_allowed = true;
        self.switched_with = Some(switched_with);
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn consume_switch_back_permission(&mut self) -> bool {
        if self.switch_back_allowed {
            self.switch_back_allowed = false;
            true
        } else {
            false
        }
    }

    /// Check if the client should auto login.
    /// Return password if the client should auto login, otherwise return empty string.
    pub fn should_auto_login(&self) -> String {
        let l = self.lock_after_session_end.v;
        let a = !self.get_option("auto-login").is_empty();
        let p = self.get_option("os-password");
        if !p.is_empty() && l && a {
            p
        } else {
            "".to_owned()
        }
    }

    /// Load [`PeerConfig`].
    pub fn load_config(&self) -> PeerConfig {
        debug_assert!(self.id.len() > 0);
        PeerConfig::load(&self.id)
    }

    /// Save a [`PeerConfig`] into the handler.
    ///
    /// # Arguments
    ///
    /// * `config` - [`PeerConfig`] to save.
    pub fn save_config(&mut self, config: PeerConfig) {
        config.store(&self.id);
        self.config = config;
    }

    /// Set an option for handler's [`PeerConfig`].
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    /// * `v` - value of option
    pub fn set_option(&mut self, k: String, v: String) {
        let mut config = self.load_config();
        if v == self.get_option(&k) {
            return;
        }
        config.options.insert(k, v);
        self.save_config(config);
    }

    //to-do: too many dup code below.

    /// Save view style to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The view style to be saved.
    pub fn save_view_style(&mut self, value: String) {
        let mut config = self.load_config();
        config.view_style = value;
        self.save_config(config);
    }

    /// Save keyboard mode to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The view style to be saved.
    pub fn save_keyboard_mode(&mut self, value: String) {
        let mut config = self.load_config();
        config.keyboard_mode = value;
        self.save_config(config);
    }

    /// Save reverse mouse wheel ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The reverse mouse wheel ("", "Y").
    pub fn save_reverse_mouse_wheel(&mut self, value: String) {
        let mut config = self.load_config();
        config.reverse_mouse_wheel = value;
        self.save_config(config);
    }

    /// Save "displays_as_individual_windows" ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The "displays_as_individual_windows" value ("", "Y").
    pub fn save_displays_as_individual_windows(&mut self, value: String) {
        let mut config = self.load_config();
        config.displays_as_individual_windows = value;
        self.save_config(config);
    }

    /// Save "use_all_my_displays_for_the_remote_session" ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The "use_all_my_displays_for_the_remote_session" value ("", "Y").
    pub fn save_use_all_my_displays_for_the_remote_session(&mut self, value: String) {
        let mut config = self.load_config();
        config.use_all_my_displays_for_the_remote_session = value;
        self.save_config(config);
    }

    /// Save scroll style to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The scroll style to be saved.
    pub fn save_scroll_style(&mut self, value: String) {
        let mut config = self.load_config();
        config.scroll_style = value;
        self.save_config(config);
    }

    /// Save edge scroll edge thickness to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The edge thickness to be saved.
    pub fn save_edge_scroll_edge_thickness(&mut self, value: i32) {
        let mut config = self.load_config();
        config.edge_scroll_edge_thickness = value;
        self.save_config(config);
    }

    /// Set a ui config of flutter for handler's [`PeerConfig`].
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    /// * `v` - value of option
    pub fn save_ui_flutter(&mut self, k: String, v: String) {
        let mut config = self.load_config();
        if v.is_empty() {
            config.ui_flutter.remove(&k);
        } else {
            config.ui_flutter.insert(k, v);
        }
        self.save_config(config);
    }

    pub fn set_direct_failure(&mut self, value: i32) {
        let mut config = self.load_config();
        config.direct_failures = value;
        self.save_config(config);
    }

    /// Get a ui config of flutter for handler's [`PeerConfig`].
    /// Return String if the option is found, otherwise return "".
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    pub fn get_ui_flutter(&self, k: &str) -> String {
        if let Some(v) = self.config.ui_flutter.get(k) {
            v.clone()
        } else {
            "".to_owned()
        }
    }

    /// Toggle an option in the handler.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the option to toggle.
    ///
    // It's Ok to check the option empty in this function.
    // `toggle_option()` is only called in a session.
    // Custom client advanced settings will not effect this function.
    pub fn toggle_option(&mut self, name: String) -> Option<Message> {
        let mut option = OptionMessage::default();
        let mut config = self.load_config();
        if name == "show-remote-cursor" {
            config.show_remote_cursor.v = !config.show_remote_cursor.v;
            option.show_remote_cursor = (if config.show_remote_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "follow-remote-cursor" {
            config.follow_remote_cursor.v = !config.follow_remote_cursor.v;
            option.follow_remote_cursor = (if config.follow_remote_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "follow-remote-window" {
            config.follow_remote_window.v = !config.follow_remote_window.v;
            option.follow_remote_window = (if config.follow_remote_window.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "disable-audio" {
            config.disable_audio.v = !config.disable_audio.v;
            option.disable_audio = (if config.disable_audio.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "disable-clipboard" {
            config.disable_clipboard.v = !config.disable_clipboard.v;
            option.disable_clipboard = (if config.disable_clipboard.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "lock-after-session-end" {
            config.lock_after_session_end.v = !config.lock_after_session_end.v;
            option.lock_after_session_end = (if config.lock_after_session_end.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == keys::OPTION_TERMINAL_PERSISTENT {
            config.terminal_persistent.v = !config.terminal_persistent.v;
            option.terminal_persistent = (if config.terminal_persistent.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "privacy-mode" {
            // try toggle privacy mode
            option.privacy_mode = (if config.privacy_mode.v {
                BoolOption::No
            } else {
                BoolOption::Yes
            })
            .into();
        } else if name == "enable-file-copy-paste" {
            config.enable_file_copy_paste.v = !config.enable_file_copy_paste.v;
            option.enable_file_transfer = (if config.enable_file_copy_paste.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "block-input" {
            option.block_input = BoolOption::Yes.into();
        } else if name == "unblock-input" {
            option.block_input = BoolOption::No.into();
        } else if name == "show-quality-monitor" {
            config.show_quality_monitor.v = !config.show_quality_monitor.v;
        } else if name == "allow_swap_key" {
            config.allow_swap_key.v = !config.allow_swap_key.v;
        } else if name == "view-only" {
            config.view_only.v = !config.view_only.v;
            let f = |b: bool| {
                if b {
                    BoolOption::Yes.into()
                } else {
                    BoolOption::No.into()
                }
            };
            if config.view_only.v {
                option.disable_keyboard = f(true);
                option.disable_clipboard = f(true);
                option.show_remote_cursor = f(true);
                option.enable_file_transfer = f(false);
                option.lock_after_session_end = f(false);
            } else {
                option.disable_keyboard = f(false);
                option.disable_clipboard = f(self.get_toggle_option("disable-clipboard"));
                option.show_remote_cursor = f(self.get_toggle_option("show-remote-cursor"));
                option.enable_file_transfer = f(self.config.enable_file_copy_paste.v);
                option.lock_after_session_end = f(self.config.lock_after_session_end.v);
                if config.show_my_cursor.v {
                    config.show_my_cursor.v = false;
                    option.show_my_cursor = BoolOption::No.into();
                }
            }
        } else if name == "show-my-cursor" {
            config.show_my_cursor.v = !config.show_my_cursor.v;
            option.show_my_cursor = if config.show_my_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            }
            .into();
        } else {
            // Change and save the config just loaded from disk, not this
            // session's copy, so a stale one doesn't write over a newer secret
            // another window stored, e.g. the trusted-device key (#1298).
            let is_set = config
                .options
                .get(&name)
                .map(|o| !o.is_empty())
                .unwrap_or(false);
            if is_set {
                config.options.remove(&name);
            } else {
                config.options.insert(name, "Y".to_owned());
            }
            self.save_config(config);
            return None;
        }

        #[cfg(feature = "unix-file-copy-paste")]
        if option.enable_file_transfer.enum_value() == Ok(BoolOption::No) {
            crate::clipboard::try_empty_clipboard_files(crate::clipboard::ClipboardSide::Client, 0);
        }

        if !name.contains("block-input") {
            self.save_config(config);
        }
        let mut misc = Misc::new();
        misc.set_option(option);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        Some(msg_out)
    }

    /// Get [`PeerConfig`] of the current [`LoginConfigHandler`].
    ///
    /// # Arguments
    pub fn get_config(&mut self) -> &mut PeerConfig {
        &mut self.config
    }

    /// Get [`OptionMessage`] of the current [`LoginConfigHandler`].
    /// Return `None` if there's no option, for example, when the session is only for file transfer.
    ///
    /// # Arguments
    ///
    /// * `ignore_default` - If `true`, ignore the default value of the option.
    fn get_option_message(&self, ignore_default: bool) -> Option<OptionMessage> {
        if self.conn_type.eq(&ConnType::PORT_FORWARD)
            || self.conn_type.eq(&ConnType::RDP)
            || self.conn_type.eq(&ConnType::FILE_TRANSFER)
        {
            return None;
        }
        let mut msg = OptionMessage::new();
        if self.conn_type.eq(&ConnType::TERMINAL) {
            if self.get_toggle_option(keys::OPTION_TERMINAL_PERSISTENT) {
                msg.terminal_persistent = BoolOption::Yes.into();
                return Some(msg);
            } else {
                return None;
            }
        }
        let q = self.image_quality.clone();
        if let Some(q) = self.get_image_quality_enum(&q, ignore_default) {
            msg.image_quality = q.into();
        } else if q == "custom" {
            let config = self.load_config();
            let allow_more = !crate::using_public_server() || self.direct == Some(true);
            let quality = if config.custom_image_quality.is_empty() {
                50
            } else {
                let mut quality = config.custom_image_quality[0];
                if !allow_more && quality > 100 {
                    quality = 50;
                }
                quality
            };
            msg.custom_image_quality = quality << 8;
            #[cfg(feature = "flutter")]
            if let Some(custom_fps) = self.options.get("custom-fps") {
                let mut custom_fps = custom_fps.parse().unwrap_or(30);
                if !allow_more && custom_fps > 30 {
                    custom_fps = 30;
                }
                msg.custom_fps = custom_fps;
                *self.custom_fps.lock().unwrap() = Some(custom_fps as _);
            }
        }
        #[cfg(feature = "flutter")]
        if let Some(fps_mode) = self.options.get(keys::OPTION_FPS_MODE) {
            let mut fps = match fps_mode.as_str() {
                "60" | "adaptive" => 60,
                _ => 30,
            };
            if !crate::using_public_server() || self.direct == Some(true) {
                msg.custom_fps = fps;
            } else {
                fps = 30;
                msg.custom_fps = fps;
            }
            *self.custom_fps.lock().unwrap() = Some(fps as _);
        }
        let view_only = self.get_toggle_option("view-only");
        if view_only {
            msg.disable_keyboard = BoolOption::Yes.into();
        }
        if view_only || self.get_toggle_option("show-remote-cursor") {
            msg.show_remote_cursor = BoolOption::Yes.into();
        }
        if view_only && self.get_toggle_option("show-my-cursor") {
            msg.show_my_cursor = BoolOption::Yes.into();
        }
        if self.get_toggle_option("follow-remote-cursor") {
            msg.follow_remote_cursor = BoolOption::Yes.into();
        }
        if self.get_toggle_option("follow-remote-window") {
            msg.follow_remote_window = BoolOption::Yes.into();
        }
        if !view_only && self.get_toggle_option("lock-after-session-end") {
            msg.lock_after_session_end = BoolOption::Yes.into();
        }
        if self.get_toggle_option("disable-audio") {
            msg.disable_audio = BoolOption::Yes.into();
        }
        if !view_only && self.get_toggle_option(keys::OPTION_ENABLE_FILE_COPY_PASTE) {
            msg.enable_file_transfer = BoolOption::Yes.into();
        }
        if view_only || self.get_toggle_option("disable-clipboard") {
            msg.disable_clipboard = BoolOption::Yes.into();
        }
        msg.supported_decoding = MessageField::some(self.get_supported_decoding());
        Some(msg)
    }

    pub fn get_supported_decoding(&self) -> SupportedDecoding {
        Decoder::supported_decodings(
            Some(&self.id),
            use_texture_render(),
            self.adapter_luid,
            &self.mark_unsupported,
        )
    }

    /// Parse the image quality option.
    /// Return [`ImageQuality`] if the option is valid, otherwise return `None`.
    ///
    /// # Arguments
    ///
    /// * `q` - The image quality option.
    /// * `ignore_default` - Ignore the default value.
    fn get_image_quality_enum(&self, q: &str, ignore_default: bool) -> Option<ImageQuality> {
        if q == "low" {
            Some(ImageQuality::Low)
        } else if q == "best" {
            Some(ImageQuality::Best)
        } else if q == "balanced" {
            if ignore_default {
                None
            } else {
                Some(ImageQuality::Balanced)
            }
        } else {
            None
        }
    }

    /// Get the status of a toggle option.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the toggle option.
    ///
    // It's Ok to check the option empty in this function.
    // `get_toggle_option()` is only called in a session.
    // Custom client advanced settings will not effect this function.
    pub fn get_toggle_option(&self, name: &str) -> bool {
        if name == "show-remote-cursor" {
            self.config.show_remote_cursor.v
        } else if name == "lock-after-session-end" {
            self.config.lock_after_session_end.v
        } else if name == keys::OPTION_TERMINAL_PERSISTENT {
            self.config.terminal_persistent.v
        } else if name == "privacy-mode" {
            self.config.privacy_mode.v
        } else if name == keys::OPTION_ENABLE_FILE_COPY_PASTE {
            self.config.enable_file_copy_paste.v
        } else if name == "disable-audio" {
            self.config.disable_audio.v
        } else if name == "disable-clipboard" {
            self.config.disable_clipboard.v
        } else if name == "show-quality-monitor" {
            self.config.show_quality_monitor.v
        } else if name == "allow_swap_key" {
            self.config.allow_swap_key.v
        } else if name == "view-only" {
            self.config.view_only.v
        } else if name == "show-my-cursor" {
            self.config.show_my_cursor.v
        } else if name == "follow-remote-cursor" {
            self.config.follow_remote_cursor.v
        } else if name == "follow-remote-window" {
            self.config.follow_remote_window.v
        } else {
            !self.get_option(name).is_empty()
        }
    }

    pub fn is_privacy_mode_supported(&self) -> bool {
        if let Some(features) = &self.features {
            features.privacy_mode
        } else {
            false
        }
    }

    /// Create a [`Message`] for refreshing video.
    pub fn refresh() -> Message {
        let mut misc = Misc::new();
        misc.set_refresh_video(true);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    /// Create a [`Message`] for refreshing video.
    pub fn refresh_display(display: usize) -> Message {
        let mut misc = Misc::new();
        misc.set_refresh_video_display(display as _);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    /// Create a [`Message`] for saving custom image quality.
    ///
    /// # Arguments
    ///
    /// * `bitrate` - The given bitrate.
    /// * `quantizer` - The given quantizer.
    pub fn save_custom_image_quality(&mut self, image_quality: i32) -> Message {
        let mut misc = Misc::new();
        misc.set_option(OptionMessage {
            custom_image_quality: image_quality << 8,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        let mut config = self.load_config();
        config.image_quality = "custom".to_owned();
        config.custom_image_quality = vec![image_quality as _];
        self.save_config(config);
        msg_out
    }

    /// Save the given image quality to the config.
    /// Return a [`Message`] that contains image quality, or `None` if the image quality is not valid.
    /// # Arguments
    ///
    /// * `value` - The image quality.
    pub fn save_image_quality(&mut self, value: String) -> Option<Message> {
        let mut res = None;
        if let Some(q) = self.get_image_quality_enum(&value, false) {
            let mut misc = Misc::new();
            misc.set_option(OptionMessage {
                image_quality: q.into(),
                ..Default::default()
            });
            let mut msg_out = Message::new();
            msg_out.set_misc(misc);
            res = Some(msg_out);
        }
        let mut config = self.load_config();
        config.image_quality = value;
        self.save_config(config);
        res
    }

    pub fn save_trackpad_speed(&mut self, speed: i32) {
        let mut config = self.load_config();
        config.trackpad_speed = speed;
        self.save_config(config);
    }

    /// Create a [`Message`] for saving custom fps.
    ///
    /// # Arguments
    ///
    /// * `fps` - The given fps.
    /// * `save_config` - Save the config.
    pub fn set_custom_fps(&mut self, fps: i32, save_config: bool) -> Message {
        let mut misc = Misc::new();
        misc.set_option(OptionMessage {
            custom_fps: fps,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        if save_config {
            let mut config = self.load_config();
            config
                .options
                .insert("custom-fps".to_owned(), fps.to_string());
            self.save_config(config);
        }
        *self.custom_fps.lock().unwrap() = Some(fps as _);
        msg_out
    }

    pub fn get_fps_mode(&self) -> String {
        match self.get_option(keys::OPTION_FPS_MODE).as_str() {
            "60" => "60".to_owned(),
            "adaptive" => "adaptive".to_owned(),
            _ => "30".to_owned(),
        }
    }

    pub fn set_fps_mode(&mut self, mode: String) -> Message {
        let mode = match mode.as_str() {
            "60" => "60",
            "adaptive" => "adaptive",
            _ => "30",
        };
        self.set_option(keys::OPTION_FPS_MODE.to_owned(), mode.to_owned());
        self.last_auto_fps = None;
        let fps = if mode == "30" { 30 } else { 60 };
        self.set_custom_fps(fps, true)
    }

    pub fn get_option(&self, k: &str) -> String {
        if let Some(v) = self.config.options.get(k) {
            v.clone()
        } else {
            "".to_owned()
        }
    }

    #[inline]
    pub fn get_custom_resolution(&self, display: i32) -> Option<(i32, i32)> {
        self.config
            .custom_resolutions
            .get(&display.to_string())
            .map(|r| (r.w, r.h))
    }

    #[inline]
    pub fn set_custom_resolution(&mut self, display: i32, wh: Option<(i32, i32)>) {
        let display = display.to_string();
        let mut config = self.load_config();
        match wh {
            Some((w, h)) => {
                config
                    .custom_resolutions
                    .insert(display, Resolution { w, h });
            }
            None => {
                config.custom_resolutions.remove(&display);
            }
        }
        self.save_config(config);
    }

    /// Get user name.
    /// Return the name of the given peer. If the peer has no name, return the name in the config.
    ///
    /// # Arguments
    ///
    /// * `pi` - peer info.
    pub fn get_username(&self, pi: &PeerInfo) -> String {
        return if pi.username.is_empty() {
            self.info.username.clone()
        } else {
            pi.username.clone()
        };
    }

    /// Keeps the trusted-device key the person made (the pending secret) in the
    /// device's own config, now that the login succeeded. Its own function so a
    /// file transfer to a device nobody is signed in on can keep the key
    /// without running the whole handle_peer_info, which would save an empty
    /// user name over the known one (#1298).
    pub fn nd_commit_pending_trust(&mut self) {
        if let Some(secret) = self.nd_pending_trust.take() {
            self.nd_store_trust_secret(&secret);
        }
    }

    /// Handle peer info.
    ///
    /// # Arguments
    ///
    /// * `pi` - The peer info.
    pub fn handle_peer_info(&mut self, pi: &PeerInfo) {
        // The login succeeded: keep the trusted-device key the person made, in
        // the device's own config (#1298), only now, not before the code.
        self.nd_commit_pending_trust();
        // Logged in: the device may have its old password back
        self.refused_password.clear();
        if !pi.version.is_empty() {
            self.version = hbb_common::get_version_number(&pi.version);
        }
        self.features = pi.features.clone().into_option();
        let serde = PeerInfoSerde {
            username: pi.username.clone(),
            hostname: pi.hostname.clone(),
            platform: pi.platform.clone(),
        };
        let mut config = self.load_config();
        config.info = serde;
        let password = self.password.clone();
        let password0 = config.password.clone();
        let remember = self.remember;
        let hash = self.hash.clone();
        if remember && !self.skips_saved_password() {
            // remember is true: use PeerConfig password or ui login
            // not sync shared password to recent
            if !password.is_empty()
                && password != password0
                && !self.password_source.is_shared_ab(&password, &hash)
            {
                config.password = password.clone();
                log::debug!("remember password of {}", self.id);
            }
        } else if !self.skips_saved_password() {
            if self.password_source.is_personal_ab(&password) {
                // sync personal ab password to recent automatically
                config.password = password.clone();
                log::debug!("save ab password of {} to recent", self.id);
            } else if !password0.is_empty() {
                config.password = Default::default();
                log::debug!("remove password of {}", self.id);
            }
        }
        if let Some((_, b, c)) = self.other_server.as_ref() {
            if b != PUBLIC_SERVER {
                config
                    .options
                    .insert("other-server-key".to_owned(), c.clone());
            }
        }
        if self.force_relay {
            config
                .options
                .insert("force-always-relay".to_owned(), "Y".to_owned());
        }
        #[cfg(feature = "flutter")]
        {
            // sync connected password to personal ab automatically if it is not shared password
            if !self.skips_saved_password()
                && !config.password.is_empty()
                && !self.password_source.is_shared_ab(&password, &hash)
                && !self.password_source.is_personal_ab(&password)
            {
                let hash = base64::encode(config.password.clone(), base64::Variant::Original);
                let evt: HashMap<&str, String> = HashMap::from([
                    ("name", "sync_peer_hash_password_to_personal_ab".to_string()),
                    ("id", self.id.clone()),
                    ("hash", hash),
                ]);
                let evt = serde_json::ser::to_string(&evt).unwrap_or("".to_owned());
                crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, evt);
            }
        }
        if config.keyboard_mode.is_empty() {
            if is_keyboard_mode_supported(
                &KeyboardMode::Map,
                get_version_number(&pi.version),
                &pi.platform,
            ) {
                config.keyboard_mode = KeyboardMode::Map.to_string();
            } else {
                config.keyboard_mode = KeyboardMode::Legacy.to_string();
            }
        } else {
            let keyboard_modes =
                crate::get_supported_keyboard_modes(get_version_number(&pi.version), &pi.platform);
            let current_mode = &KeyboardMode::from_str(&config.keyboard_mode).unwrap_or_default();
            if !keyboard_modes.contains(current_mode) {
                config.keyboard_mode = KeyboardMode::Legacy.to_string();
            }
        }
        // no matter if change, for update file time
        self.save_config(config);
        self.supported_encoding = pi.encoding.clone().unwrap_or_default();
        log::info!("peer info supported_encoding:{:?}", self.supported_encoding);
    }

    pub fn get_remote_dir(&self) -> String {
        serde_json::from_str::<HashMap<String, String>>(&self.get_option("remote_dir"))
            .unwrap_or_default()
            .remove(&self.info.username)
            .unwrap_or_default()
    }

    pub fn get_all_remote_dir(&self, path: String) -> String {
        let d = self.get_option("remote_dir");
        let user = self.info.username.clone();
        let mut x = serde_json::from_str::<HashMap<String, String>>(&d).unwrap_or_default();
        if path.is_empty() {
            x.remove(&user);
        } else {
            x.insert(user, path);
        }
        serde_json::to_string::<HashMap<String, String>>(&x).unwrap_or_default()
    }

    /// The device's bare ID (without any @server #428 may add), which the
    /// device signs its own trusted-device binding with.
    fn nd_bare_id(&self) -> String {
        self.other_server
            .as_ref()
            .map(|(id, _, _)| id.clone())
            .unwrap_or_else(|| self.id.clone())
    }

    /// The trust secret this app keeps for this device, in the device's own
    /// config (encrypted like the saved password there; it goes when the
    /// person removes the device). None when there is none (#1298).
    fn nd_trust_secret(&self) -> Option<Vec<u8>> {
        use hbb_common::base64::Engine;
        // Read the secret from disk for each login, not this window's copy,
        // which may be stale or have none while another window stored one.
        let config = self.load_config();
        let text = config.options.get("nd-trusted-secret")?;
        hbb_common::base64::engine::general_purpose::STANDARD.decode(text).ok()
    }

    /// For "trust this device": makes a fresh key on this session (only when it
    /// is encrypted), stashes the secret as pending (kept in the device's own
    /// config in handle_peer_info, once the login succeeds) and returns the
    /// public key to send. Empty over an unencrypted session (#1298).
    pub fn nd_make_trust_key(&mut self) -> bytes::Bytes {
        if self.nd_peer_keys.identity.is_none() || self.nd_peer_keys.device_handshake.is_empty() {
            return bytes::Bytes::new();
        }
        let (public, secret) = crate::trusted_device::gen_keypair();
        self.nd_pending_trust = Some(secret);
        public.into()
    }

    /// Keeps the trust secret in the device's own config, only after the login
    /// succeeded, so a key the device refused is never kept. Reads the config
    /// from disk first, not this connection's copy, so a tunnel connection that
    /// started before the box was ticked can't write a stale config over it.
    fn nd_store_trust_secret(&mut self, secret: &[u8]) {
        use hbb_common::base64::Engine;
        let text = hbb_common::base64::engine::general_purpose::STANDARD.encode(secret);
        let mut config = self.load_config();
        config.options.insert("nd-trusted-secret".to_owned(), text);
        self.save_config(config);
    }

    /// Forgets the trust secret only when the device refused the very key this
    /// session proved with and the disk still holds it. So a window that
    /// reconnected from a stale copy, or one the device asked for the code for
    /// another reason (trusted devices off, an unencrypted session), does not
    /// delete a newer secret another window stored (#1298).
    pub(crate) fn nd_forget_trust_secret(&mut self) {
        use hbb_common::base64::Engine;
        let Some(sent) = self.nd_sent_trust_key.clone() else {
            return; // no proof was sent, so there is nothing of ours to drop
        };
        let mut config = self.load_config();
        let still_ours = config
            .options
            .get("nd-trusted-secret")
            .and_then(|t| {
                hbb_common::base64::engine::general_purpose::STANDARD
                    .decode(t)
                    .ok()
            })
            .and_then(|s| crate::trusted_device::public_of(&s))
            .map_or(false, |public| public == sent);
        if still_ours {
            config.options.remove("nd-trusted-secret");
            self.save_config(config);
        }
    }

    /// The trust key and the proof for a device this app trusts itself for: a
    /// signature over this session's binding (trusted_device.rs). Empty when
    /// the device is not trusted or the session is not encrypted. The secret
    /// is found in the device's own config and the ID is the bare one, so
    /// another server or a reinstall (another identity key) gets no proof.
    fn nd_trusted_login(&self) -> (bytes::Bytes, bytes::Bytes) {
        let none = (bytes::Bytes::new(), bytes::Bytes::new());
        let Some(identity) = self.nd_peer_keys.identity.as_ref() else {
            return none;
        };
        if self.nd_peer_keys.device_handshake.is_empty() {
            return none; // an unencrypted session proves nothing
        }
        let Some(secret) = self.nd_trust_secret() else {
            return none;
        };
        let Some(public) = crate::trusted_device::public_of(&secret) else {
            return none;
        };
        let bare = self.nd_bare_id();
        let binding = crate::trusted_device::Binding {
            device_id: bare.as_str(),
            device_identity_key: identity,
            caller_trusted_key: &public,
            device_handshake: &self.nd_peer_keys.device_handshake,
            caller_handshake: &self.nd_peer_keys.caller_handshake,
        };
        match crate::trusted_device::prove(&secret, &binding) {
            Some(proof) => (public.into(), proof.into()),
            None => none,
        }
    }

    /// Create a [`Message`] for login.
    fn create_login_msg(
        &self,
        os_username: String,
        os_password: String,
        password: Vec<u8>,
    ) -> Message {
        let my_id = Config::get_id();
        let (my_id, pure_id) = if let Some((id, _, _)) = self.other_server.as_ref() {
            let server = Config::get_rendezvous_server();
            (format!("{my_id}@{server}"), id.clone())
        } else {
            (my_id, self.id.clone())
        };
        let mut avatar = get_builtin_option(keys::OPTION_AVATAR);
        if avatar.is_empty() {
            avatar = serde_json::from_str::<serde_json::Value>(&LocalConfig::get_option(
                "user_info",
            ))
            .ok()
            .and_then(|x| {
                x.get("avatar")
                    .and_then(|x| x.as_str())
                    .map(|x| x.trim().to_owned())
            })
            .unwrap_or_default();
        }
        avatar = resolve_avatar_url(avatar);
        let mut display_name = get_builtin_option(keys::OPTION_DISPLAY_NAME);
        if display_name.is_empty() {
            display_name =
                serde_json::from_str::<serde_json::Value>(&LocalConfig::get_option("user_info"))
                    .map(|x| {
                        x.get("display_name")
                            .and_then(|x| x.as_str())
                            .map(|x| x.trim())
                            .filter(|x| !x.is_empty())
                            .or_else(|| x.get("name").and_then(|x| x.as_str()))
                            .map(|x| x.to_owned())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
        }
        if display_name.is_empty() {
            display_name = crate::username();
        }
        let display_name = display_name
            .split_whitespace()
            .map(|word| {
                word.chars()
                    .enumerate()
                    .map(|(i, c)| {
                        if i == 0 {
                            c.to_uppercase().to_string()
                        } else {
                            c.to_string()
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        #[cfg(not(target_os = "android"))]
        let my_platform = hbb_common::whoami::platform().to_string();
        #[cfg(target_os = "android")]
        let my_platform = "Android".into();
        // A trusted device proves itself by signing this session with its own
        // key (neodeskapp/neodesk#1298).
        let (nd_trusted_key, nd_trusted_proof) = self.nd_trusted_login();
        let os_login: MessageField<OSLogin> = if self.conn_type == ConnType::TERMINAL {
            Some(OSLogin {
                username: os_username,
                password: os_password,
                ..Default::default()
            })
            .into()
        } else {
            Default::default()
        };
        let mut lr = LoginRequest {
            username: pure_id,
            password: password.into(),
            my_id,
            my_name: display_name,
            my_platform,
            option: self.get_option_message(true).into(),
            session_id: self.session_id,
            version: crate::common::PROTOCOL_VERSION.to_owned(),
            os_login,
            nd_trusted_key,
            nd_trusted_proof,
            avatar,
            nd_caller_secret: self.nd_caller_secret.clone(),
            ..Default::default()
        };
        if self.skips_saved_password() {
            lr.password.clear();
        }
        match self.conn_type {
            ConnType::FILE_TRANSFER => lr.set_file_transfer(FileTransfer {
                dir: self.get_remote_dir(),
                show_hidden: !self.get_option("remote_show_hidden").is_empty(),
                ..Default::default()
            }),
            ConnType::VIEW_CAMERA => lr.set_view_camera(Default::default()),
            ConnType::PORT_FORWARD | ConnType::RDP => lr.set_port_forward(PortForward {
                host: self.port_forward.0.clone(),
                port: self.port_forward.1,
                nd_frames: true,
                multiplex: self.port_forward_multiplex,
                ..Default::default()
            }),
            ConnType::TERMINAL => {
                let mut terminal = Terminal::new();
                terminal.service_id = self.get_option(self.get_key_terminal_service_id());
                lr.set_terminal(terminal);
            }
            _ => {}
        }

        let mut msg_out = Message::new();
        msg_out.set_login_request(lr);
        msg_out
    }

    pub fn update_supported_decodings(&self) -> Message {
        let decoding = scrap::codec::Decoder::supported_decodings(
            Some(&self.id),
            use_texture_render(),
            self.adapter_luid,
            &self.mark_unsupported,
        );
        let mut misc = Misc::new();
        misc.set_option(OptionMessage {
            supported_decoding: hbb_common::protobuf::MessageField::some(decoding),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    pub fn restart_remote_device(&self) -> Message {
        let mut misc = Misc::new();
        misc.set_restart_remote_device(true);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    pub fn mark_restarting_remote_device(&mut self) {
        self.restarting_remote_device = true;
        self.restart_remote_device_at = Some(Instant::now());
    }

    pub fn clear_restarting_remote_device(&mut self) {
        self.restarting_remote_device = false;
        self.restart_remote_device_at = None;
    }

    pub fn is_restarting_remote_device(&self) -> bool {
        if !self.restarting_remote_device {
            return false;
        }
        // Keep this flag alive for a short grace window instead of clearing it on
        // connection_ready or the first peer bytes. During OS restart the peer can
        // briefly reconnect before the real reboot disconnect, and clearing it too
        // early would let the next disconnect escape the restart flow and fall back
        // to the normal error dialog / manual reconnect path.
        self.restart_remote_device_at
            .map(|started_at| started_at.elapsed() < RESTART_REMOTE_DEVICE_GRACE)
            .unwrap_or(false)
    }

    pub fn get_conn_token(&self) -> Option<String> {
        if self.password.is_empty() {
            return None;
        }
        serde_json::to_string(&ConnToken {
            password: self.password.clone(),
            password_source: self.password_source.clone(),
            session_id: self.session_id,
        })
        .ok()
    }

    pub fn get_id(&self) -> &str {
        &self.id
    }

    pub fn get_key_terminal_service_id(&self) -> &'static str {
        if self.is_terminal_admin {
            "terminal-admin-service-id"
        } else {
            "terminal-service-id"
        }
    }
}

/// Media data.
pub enum MediaData {
    VideoQueue,
    VideoFrame(Box<VideoFrame>),
    AudioFrame(Box<AudioFrame>),
    AudioFormat(AudioFormat),
    Reset,
    RecordScreen(Option<Uuid>),
}

pub type MediaSender = mpsc::Sender<MediaData>;

/// Start video thread.
///
/// # Arguments
///
/// * `video_callback` - The callback for video frame. Being called when a video frame is ready.
pub fn start_video_thread<F, T>(
    session: Session<T>,
    video_receiver: mpsc::Receiver<MediaData>,
    video_queue: Arc<RwLock<ArrayQueue<VideoFrame>>>,
    fps: Arc<RwLock<Option<usize>>>,
    chroma: Arc<RwLock<Option<Chroma>>>,
    discard_queue: Arc<RwLock<bool>>,
    video_callback: F,
) where
    F: 'static + FnMut(usize, &mut scrap::ImageRgb, *mut c_void, bool) + Send,
    T: InvokeUiSession,
{
    let mut video_callback = video_callback;
    let mut last_chroma = None;
    let is_view_camera = session.is_view_camera();

    std::thread::spawn(move || {
        #[cfg(windows)]
        sync_cpu_usage();
        get_hwcodec_config();
        let mut video_handler = None;
        let mut record_attempt = None;
        let mut count = 0;
        let mut duration = std::time::Duration::ZERO;
        let mut skip_beginning = 0;
        loop {
            if let Ok(data) = video_receiver.recv() {
                match data {
                    MediaData::VideoFrame(_) | MediaData::VideoQueue => {
                        let vf = match data {
                            MediaData::VideoFrame(vf) => {
                                *discard_queue.write().unwrap() = false;
                                *vf
                            }
                            MediaData::VideoQueue => {
                                if let Some(vf) = video_queue.read().unwrap().pop() {
                                    if discard_queue.read().unwrap().clone() {
                                        continue;
                                    }
                                    vf
                                } else {
                                    continue;
                                }
                            }
                            _ => {
                                // unreachable!();
                                continue;
                            }
                        };
                        let display = vf.display as usize;
                        let start = std::time::Instant::now();
                        let format = CodecFormat::from(&vf);
                        if video_handler.is_none() {
                            let mut handler = VideoHandler::new(format, display);
                            let id = session.lc.read().unwrap().id.clone();
                            handler.record_screen(record_attempt, id, is_view_camera);
                            video_handler = Some(handler);
                        }
                        if let Some(handler) = video_handler.as_mut() {
                            let mut pixelbuffer = true;
                            let mut tmp_chroma = None;
                            let format_changed = handler.decoder.format() != format;
                            match handler.handle_frame(vf, &mut pixelbuffer, &mut tmp_chroma) {
                                Ok(true) => {
                                    video_callback(
                                        display,
                                        &mut handler.rgb,
                                        handler.texture.texture,
                                        pixelbuffer,
                                    );

                                    // chroma
                                    if tmp_chroma.is_some() && last_chroma != tmp_chroma {
                                        last_chroma = tmp_chroma;
                                        *chroma.write().unwrap() = tmp_chroma;
                                    }

                                    // fps calculation
                                    fps_calculate(
                                        &mut skip_beginning,
                                        &fps,
                                        format_changed,
                                        start.elapsed(),
                                        &mut count,
                                        &mut duration,
                                    );
                                }
                                Err(e) => {
                                    // This is a simple workaround.
                                    //
                                    // I only see the following error:
                                    // FailedCall("errcode=1 scrap::common::vpxcodec:libs\\scrap\\src\\common\\vpxcodec.rs:433:9")
                                    // When switching from all displays to one display, the error occurs.
                                    // eg:
                                    // 1. Connect to a device with two displays (A and B).
                                    // 2. Switch to display A. The error occurs.
                                    // 3. If the error does not occur. Switch from A to display B. The error occurs.
                                    //
                                    // to-do: fix the error
                                    log::error!("handle video frame error, {}", e);
                                    session.refresh_video(display as _);
                                }
                                _ => {}
                            }
                        }

                        // check invalid decoders
                        let mut should_update_supported = false;
                        if let Some(handler) = video_handler.as_mut() {
                            if !handler.decoder.valid()
                                || handler.fail_counter >= MAX_DECODE_FAIL_COUNTER
                            {
                                let mut lc = session.lc.write().unwrap();
                                let format = handler.decoder.format();
                                if !lc.mark_unsupported.contains(&format) {
                                    lc.mark_unsupported.push(format);
                                    should_update_supported = true;
                                    log::info!("mark {format:?} decoder as unsupported, valid:{}, fail_counter:{}, all unsupported:{:?}", handler.decoder.valid(), handler.fail_counter, lc.mark_unsupported);
                                }
                            }
                        }
                        if should_update_supported {
                            session.send(Data::Message(
                                session.lc.read().unwrap().update_supported_decodings(),
                            ));
                        }
                    }
                    MediaData::Reset => {
                        if let Some(handler) = video_handler.as_mut() {
                            handler.reset(None);
                        }
                    }
                    MediaData::RecordScreen(attempt) => {
                        record_attempt = attempt;
                        if let Some(handler) = video_handler.as_mut() {
                            let id = session.lc.read().unwrap().id.clone();
                            handler.record_screen(attempt, id, is_view_camera);
                        }
                    }
                    _ => {}
                }
                if let Some(handler) = video_handler.as_mut() {
                    if let Some((attempt, dir)) = handler.record_error.take() {
                        session.send(Data::RecordFailed(attempt, handler._display, dir));
                    }
                }
            } else {
                break;
            }
        }
        log::info!("Video decoder loop exits");
    });
}

/// Start an audio thread
/// Return a audio [`MediaSender`]
pub fn start_audio_thread() -> MediaSender {
    let (audio_sender, audio_receiver) = mpsc::channel::<MediaData>();
    std::thread::spawn(move || {
        let mut audio_handler = AudioHandler::default();
        loop {
            if let Ok(data) = audio_receiver.recv() {
                match data {
                    MediaData::AudioFrame(af) => {
                        audio_handler.handle_frame(*af);
                    }
                    MediaData::AudioFormat(f) => {
                        log::debug!("recved audio format, sample rate={}", f.sample_rate);
                        audio_handler.handle_format(f);
                    }
                    _ => {}
                }
            } else {
                break;
            }
        }
        log::info!("Audio decoder loop exits");
    });
    audio_sender
}

#[inline]
fn fps_calculate(
    skip_beginning: &mut usize,
    fps: &Arc<RwLock<Option<usize>>>,
    format_changed: bool,
    elapsed: std::time::Duration,
    count: &mut usize,
    duration: &mut std::time::Duration,
) {
    if format_changed {
        *count = 0;
        *duration = std::time::Duration::ZERO;
        *skip_beginning = 0;
    }
    // // The first frame will be very slow
    if *skip_beginning < 3 {
        *skip_beginning += 1;
        return;
    }
    *duration += elapsed;
    *count += 1;
    let ms = duration.as_millis();
    if *count % 10 == 0 && ms > 0 {
        *fps.write().unwrap() = Some((*count as usize) * 1000 / (ms as usize));
    }
    // Clear to get real-time fps
    if *count >= 30 {
        *count = 0;
        *duration = Duration::ZERO;
    }
}

fn get_hwcodec_config() {
    // for sciter and unilink
    #[cfg(feature = "hwcodec")]
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let start = std::time::Instant::now();
            if let Err(e) = crate::ipc::get_hwcodec_config_from_server() {
                log::error!(
                    "Failed to get hwcodec config: {e:?}, elapsed: {:?}",
                    start.elapsed()
                );
            } else {
                log::info!("{:?} used to get hwcodec config", start.elapsed());
            }
        });
    }
}

#[cfg(windows)]
fn sync_cpu_usage() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let t = std::thread::spawn(do_sync_cpu_usage);
        t.join().ok();
    });
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn do_sync_cpu_usage() {
    use crate::ipc::{connect, Data};
    let start = std::time::Instant::now();
    match connect(50, "").await {
        Ok(mut conn) => {
            if conn.send(&&Data::SyncWinCpuUsage(None)).await.is_ok() {
                if let Ok(Some(data)) = conn.next_timeout(50).await {
                    match data {
                        Data::SyncWinCpuUsage(cpu_usage) => {
                            hbb_common::platform::windows::sync_cpu_usage(cpu_usage);
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
    log::info!("{:?} used to sync cpu usage", start.elapsed());
}

/// Handle latency test.
///
/// # Arguments
///
/// * `t` - The latency test message.
/// * `peer` - The peer.
pub async fn handle_test_delay(t: TestDelay, peer: &mut Stream) {
    if !t.from_client {
        let mut msg_out = Message::new();
        msg_out.set_test_delay(t);
        allow_err!(peer.send(&msg_out).await);
    }
}

/// Whether is track pad scrolling.
#[inline]
#[cfg(all(target_os = "macos", not(feature = "flutter")))]
fn check_scroll_on_mac(mask: i32, x: i32, y: i32) -> bool {
    // flutter version we set mask type bit to 4 when track pad scrolling.
    if mask & 7 == crate::input::MOUSE_TYPE_TRACKPAD {
        return true;
    }
    if mask & 3 != crate::input::MOUSE_TYPE_WHEEL {
        return false;
    }
    let btn = mask >> 3;
    if y == -1 {
        btn != 0xff88 && btn != -0x780000
    } else if y == 1 {
        btn != 0x78 && btn != 0x780000
    } else if x != 0 {
        // No mouse support horizontal scrolling.
        true
    } else {
        false
    }
}

/// Send mouse data.
///
/// # Arguments
///
/// * `mask` - Mouse event.
///     * mask = buttons << 3 | type
///     * type, 1: down, 2: up, 3: wheel, 4: trackpad
///     * buttons, 1: left, 2: right, 4: middle
/// * `x` - X coordinate.
/// * `y` - Y coordinate.
/// * `alt` - Whether the alt key is pressed.
/// * `ctrl` - Whether the ctrl key is pressed.
/// * `shift` - Whether the shift key is pressed.
/// * `command` - Whether the command key is pressed.
/// * `interface` - The interface for sending data.
#[inline]
pub fn send_mouse(
    mask: i32,
    x: i32,
    y: i32,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
    interface: &impl Interface,
) {
    let mut msg_out = Message::new();
    let mut mouse_event = MouseEvent {
        mask,
        x,
        y,
        ..Default::default()
    };
    if alt {
        mouse_event.modifiers.push(ControlKey::Alt.into());
    }
    if shift {
        mouse_event.modifiers.push(ControlKey::Shift.into());
    }
    if ctrl {
        mouse_event.modifiers.push(ControlKey::Control.into());
    }
    if command {
        mouse_event.modifiers.push(ControlKey::Meta.into());
    }
    #[cfg(all(target_os = "macos", not(feature = "flutter")))]
    if check_scroll_on_mac(mask, x, y) {
        let factor = 3;
        mouse_event.mask = crate::input::MOUSE_TYPE_TRACKPAD;
        mouse_event.x *= factor;
        mouse_event.y *= factor;
    }
    interface.swap_modifier_mouse(&mut mouse_event);
    msg_out.set_mouse_event(mouse_event);
    interface.send(Data::Message(msg_out));
}

#[inline]
pub fn send_pointer_device_event(
    mut evt: PointerDeviceEvent,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
    interface: &impl Interface,
) {
    let mut msg_out = Message::new();
    if alt {
        evt.modifiers.push(ControlKey::Alt.into());
    }
    if shift {
        evt.modifiers.push(ControlKey::Shift.into());
    }
    if ctrl {
        evt.modifiers.push(ControlKey::Control.into());
    }
    if command {
        evt.modifiers.push(ControlKey::Meta.into());
    }
    msg_out.set_pointer_device_event(evt);
    interface.send(Data::Message(msg_out));
}

/// Activate OS by sending mouse movement.
///
/// # Arguments
///
/// * `interface` - The interface for sending data.
/// * `send_left_click` - Whether to send a click event.
fn activate_os(interface: &impl Interface, send_left_click: bool) {
    let left_down = MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_DOWN;
    let left_up = MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_UP;
    let right_down = MOUSE_BUTTON_RIGHT << 3 | MOUSE_TYPE_DOWN;
    let right_up = MOUSE_BUTTON_RIGHT << 3 | MOUSE_TYPE_UP;
    send_mouse(left_up, 0, 0, false, false, false, false, interface);
    std::thread::sleep(Duration::from_millis(50));
    send_mouse(0, 0, 0, false, false, false, false, interface);
    std::thread::sleep(Duration::from_millis(50));
    send_mouse(0, 3, 3, false, false, false, false, interface);
    let (click_down, click_up) = if send_left_click {
        (left_down, left_up)
    } else {
        (right_down, right_up)
    };
    std::thread::sleep(Duration::from_millis(50));
    send_mouse(click_down, 0, 0, false, false, false, false, interface);
    send_mouse(click_up, 0, 0, false, false, false, false, interface);
    /*
    let mut key_event = KeyEvent::new();
    // do not use Esc, which has problem with Linux
    key_event.set_control_key(ControlKey::RightArrow);
    key_event.press = true;
    let mut msg_out = Message::new();
    msg_out.set_key_event(key_event.clone());
    interface.send(Data::Message(msg_out.clone()));
    */
}

/// Input the OS's password.
///
/// # Arguments
///
/// * `p` - The password.
/// * `activate` - Whether to activate OS.
/// * `interface` - The interface for sending data.
pub fn input_os_password(p: String, activate: bool, interface: impl Interface) {
    std::thread::spawn(move || {
        _input_os_password(p, activate, interface);
    });
}

/// Input the OS's password.
///
/// # Arguments
///
/// * `p` - The password.
/// * `activate` - Whether to activate OS.
/// * `interface` - The interface for sending data.
fn _input_os_password(p: String, activate: bool, interface: impl Interface) {
    let input_password = !p.is_empty();
    if activate {
        // Click event is used to bring up the password input box.
        activate_os(&interface, input_password);
        std::thread::sleep(Duration::from_millis(1200));
    }
    if !input_password {
        return;
    }
    let mut key_event = KeyEvent::new();
    key_event.mode = KeyboardMode::Legacy.into();
    key_event.press = true;
    let mut msg_out = Message::new();
    key_event.set_seq(p);
    msg_out.set_key_event(key_event.clone());
    interface.send(Data::Message(msg_out.clone()));
    key_event.set_control_key(ControlKey::Return);
    msg_out.set_key_event(key_event);
    interface.send(Data::Message(msg_out));
}

/// Types the saved OS password after the login, see auto_login.rs.
pub fn auto_login(p: String, pi: &PeerInfo, interface: impl Interface) {
    use crate::auto_login::{typed_by, TypedBy};
    match typed_by(pi) {
        TypedBy::Nobody => log::info!("Auto login skipped, the device is at an open desktop"),
        TypedBy::Caller => input_os_password(p, true, interface),
        TypedBy::Device => {
            std::thread::spawn(move || {
                activate_os(&interface, true);
                std::thread::sleep(Duration::from_millis(1200));
                let mut msg_out = Message::new();
                msg_out.set_os_login(OSLogin {
                    password: p,
                    ..Default::default()
                });
                interface.send(Data::Message(msg_out));
            });
        }
    }
}

#[derive(Copy, Clone)]
struct LoginErrorMsgBox {
    msgtype: &'static str,
    title: &'static str,
    text: &'static str,
    link: &'static str,
    try_again: bool,
}

lazy_static::lazy_static! {
    static ref LOGIN_ERROR_MAP: Arc<HashMap<&'static str, LoginErrorMsgBox>> = {
        let map = HashMap::from([(LOGIN_SCREEN_WAYLAND, LoginErrorMsgBox{
            msgtype: "error",
            title: "Login Error",
            text: "Login screen using Wayland is not supported",
            link: LINUX_LOGIN_SCREEN_DOCS_URL,
            try_again: true,
        }), (LOGIN_MSG_NO_PASSWORD_ACCESS, LoginErrorMsgBox{
            msgtype: "wait-remote-accept-nook",
            title: "Prompt",
            text: "Please wait for the remote side to accept your session request...",
            link: "",
            try_again: true,
        })]);
        Arc::new(map)
    };
}

/// Whether [`handle_login_error`] asks the person for something or lets them
/// wait, and the connection stays.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn login_error_asks(err: &str) -> bool {
    [LOGIN_MSG_PASSWORD_EMPTY, LOGIN_MSG_PASSWORD_WRONG, LOGIN_MSG_2FA_WRONG, REQUIRE_2FA].contains(&err)
        || LOGIN_ERROR_MAP.get(err).map_or(false, |msgbox| msgbox.try_again)
}

/// Handle login error.
/// Return true if the password is wrong, return false if there's an actual error.
pub fn handle_login_error(
    lc: Arc<RwLock<LoginConfigHandler>>,
    err: &str,
    interface: &impl Interface,
) -> bool {
    if err == LOGIN_MSG_PASSWORD_EMPTY {
        if lc.read().unwrap().skips_saved_password() {
            interface.msgbox("error", "Login Error", login_method::PASSWORD_ONLY, "");
            return false;
        }
        // The prompt is open already, and nobody has answered it yet
        if lc.read().unwrap().asked_for_password {
            return true;
        }
        lc.write().unwrap().password = Default::default();
        interface.msgbox("input-password", "Password Required", "", "");
        true
    } else if err == LOGIN_MSG_PASSWORD_WRONG {
        let changed = {
            let mut lc = lc.write().unwrap();
            lc.note_refused_password();
            std::mem::take(&mut lc.password_from_last_login)
        };
        if changed {
            // The session reconnected with the password it logged in with:
            // the other computer has a new one now.
            interface.msgbox(
                "re-input-password",
                "nd-password-changed-title",
                "nd-password-changed-text",
                "",
            );
        } else {
            interface.msgbox("re-input-password", err, "Do you want to enter again?", "");
        }
        true
    } else if err == LOGIN_MSG_2FA_WRONG || err == REQUIRE_2FA {
        // The caller forgets a stale trusted-device key only when the device's
        // answer says trusted devices is on (so it did check and refuse it).
        // That gating sits with the login handler, which reads the answer, not
        // here (neodeskapp/neodesk#1298).
        let enabled = lc.read().unwrap().get_option("trust-this-device") == "Y";
        if enabled {
            lc.write()
                .unwrap()
                .set_option("trust-this-device".to_string(), "".to_string());
        }
        interface.msgbox("input-2fa", err, "", "");
        true
    } else if LOGIN_ERROR_MAP.contains_key(err) {
        if let Some(msgbox_info) = LOGIN_ERROR_MAP.get(err) {
            interface.msgbox(
                msgbox_info.msgtype,
                msgbox_info.title,
                msgbox_info.text,
                msgbox_info.link,
            );
            msgbox_info.try_again
        } else {
            // unreachable!
            false
        }
    } else {
        if err.contains(SCRAP_X11_REQUIRED) {
            interface.msgbox("error", "Login Error", err, SCRAP_X11_REF_URL);
        } else {
            // A refusal under the recording rule "always" is no sign-in problem
            interface.msgbox("error", crate::nd_login_error::title(err), err, "");
        }
        false
    }
}

// "Switch sides" requires the incoming-only client to connect back to its
// controlling peer; verify the local pending uuid before opening the connection.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn is_switch_sides_back(conn_type: ConnType, interface: &impl Interface) -> bool {
    if conn_type != ConnType::DEFAULT_CONN {
        return false;
    }
    let (id, uuid) = {
        let lch = interface.get_lch();
        let lc = lch.read().unwrap();
        let Some(uuid) = lc.switch_uuid.as_deref() else {
            return false;
        };
        let Ok(uuid) = Uuid::parse_str(uuid) else {
            return false;
        };
        (lc.id.clone(), uuid)
    };
    if !request_local_switch_sides_uuid(
        &id,
        &uuid,
        crate::ipc::SwitchSidesUuidAction::Check,
    )
    .await
    {
        return false;
    }
    let lch = interface.get_lch();
    let lc = lch.read().unwrap();
    let current_uuid = lc
        .switch_uuid
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok());
    lc.id == id && current_uuid.as_ref() == Some(&uuid)
}

#[cfg(not(all(feature = "flutter", not(any(target_os = "android", target_os = "ios")))))]
async fn is_switch_sides_back(_conn_type: ConnType, _interface: &impl Interface) -> bool {
    false
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn request_local_switch_sides_uuid(
    id: &str,
    uuid: &Uuid,
    action: crate::ipc::SwitchSidesUuidAction,
) -> bool {
    let Ok(mut conn) = crate::ipc::connect(1000, "").await else {
        return false;
    };
    let uuid = uuid.to_string();
    if conn
        .send(&crate::ipc::Data::SwitchSidesUuid(
            uuid.clone(),
            id.to_owned(),
            action,
            None,
        ))
        .await
        .is_err()
    {
        return false;
    }
    match conn.next_timeout(1000).await {
        Ok(Some(crate::ipc::Data::SwitchSidesUuid(
            returned_uuid,
            returned_id,
            returned_action,
            Some(true),
        ))) => {
            returned_uuid == uuid && returned_id == id && returned_action == action
        }
        _ => false,
    }
}

/// Handle hash message sent by peer.
/// Hash will be used for login.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `hash` - Hash sent by peer.
/// * `interface` - [`Interface`] for sending data.
/// * `peer` - [`Stream`] for communicating with peer.
pub async fn handle_hash(
    lc: Arc<RwLock<LoginConfigHandler>>,
    password_preset: &str,
    hash: Hash,
    interface: &impl Interface,
    peer: &mut Stream,
) -> bool {
    lc.write().unwrap().hash = hash.clone();
    // Take care of password application order

    // switch_uuid
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let uuid = lc.write().unwrap().switch_uuid.take();
        if let Some(uuid) = uuid {
            if let Ok(uuid) = uuid::Uuid::from_str(&uuid) {
                let id = lc.read().unwrap().id.clone();
                if !request_local_switch_sides_uuid(
                    &id,
                    &uuid,
                    crate::ipc::SwitchSidesUuidAction::Consume,
                )
                .await
                {
                    log::warn!("Ignored untrusted switch_uuid");
                } else {
                    lc.write().unwrap().allow_switch_back_once(uuid);
                    send_switch_login_request(lc.clone(), peer, uuid).await;
                    lc.write().unwrap().password_source = Default::default();
                    return true;
                }
            }
        }
        // Incoming-only may connect out solely for a verified switch-back;
        // never fall through to password login, including on repeated hashes.
        if config::is_incoming_only() {
            interface.msgbox("error", "Connection Error", "Incoming only mode", "");
            let mut misc = Misc::new();
            misc.set_close_reason(
                "Connection not allowed in incoming-only mode".to_owned(),
            );
            let mut msg = Message::new();
            msg.set_misc(misc);
            allow_err!(peer.send(&msg).await);
            return false;
        }
    }
    // Request approval: no password goes out or is asked for (login_method.rs)
    if lc.read().unwrap().skips_saved_password() {
        login_method::ask_for_approval(lc, interface, peer).await;
        return true;
    }
    // last password
    let mut password = lc.read().unwrap().password.clone();
    let last_password = password.clone();
    // preset password
    if password.is_empty() {
        if !password_preset.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(password_preset);
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = Default::default();
        }
    }
    // shared password
    // Currently it's used only when click shared ab peer card
    let shared_password = lc.write().unwrap().shared_password.take();
    if let Some(shared_password) = shared_password {
        if !shared_password.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(shared_password.clone());
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = PasswordSource::SharedAb(shared_password);
        }
    }
    // peer config password
    if password.is_empty() {
        password = lc.read().unwrap().config.password.clone();
        if !password.is_empty() {
            lc.write().unwrap().password_source = Default::default();
        }
    }
    // personal ab password
    if password.is_empty() {
        try_get_password_from_personal_ab(lc.clone(), &mut password);
    }

    if password.is_empty() {
        let p = crate::ui_interface::get_builtin_option(keys::OPTION_DEFAULT_CONNECT_PASSWORD);
        if !p.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(p.clone());
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = PasswordSource::SharedAb(p); // reuse SharedAb here
        }
    }
    password = lc.read().unwrap().unless_refused(password);

    lc.write()
        .unwrap()
        .note_sent_password(password.clone(), &last_password);

    let is_terminal_admin = lc.read().unwrap().is_terminal_admin;
    let is_terminal = lc.read().unwrap().conn_type.eq(&ConnType::TERMINAL);
    if is_terminal && is_terminal_admin {
        if password.is_empty() {
            interface.msgbox("terminal-admin-login-password", "", "", "");
        } else {
            interface.msgbox("terminal-admin-login", "", "", "");
        }
        lc.write().unwrap().hash = hash;
        return true;
    }

    // No password of its own for the device: a desktop app signed in to the
    // server asks it for the answer from the password the console set, so
    // it never holds that password (nd_device_password.rs)
    #[cfg(not(target_os = "ios"))]
    if password.is_empty() {
        let id = lc.read().unwrap().id.clone();
        if let Some(answer) =
            crate::nd_device_password::server_answer(&id, &hash.salt, &hash.challenge).await
        {
            lc.write().unwrap().password_source = Default::default();
            send_login(lc.clone(), String::new(), String::new(), answer, peer).await;
            lc.write().unwrap().hash = hash;
            return true;
        }
    }

    let password = if password.is_empty() {
        // login without password, the remote side can click accept
        lc.write().unwrap().asked_for_password = true;
        interface.msgbox("input-password", "Password Required", "", "");
        Vec::new()
    } else {
        let mut hasher = Sha256::new();
        hasher.update(&password);
        hasher.update(&hash.challenge);
        hasher.finalize()[..].into()
    };

    send_login(lc.clone(), String::new(), String::new(), password, peer).await;
    lc.write().unwrap().hash = hash;
    true
}

#[inline]
fn try_get_password_from_personal_ab(lc: Arc<RwLock<LoginConfigHandler>>, password: &mut Vec<u8>) {
    let access_token = LocalConfig::get_option("access_token");
    let ab = config::Ab::load();
    if !access_token.is_empty() && access_token == ab.access_token {
        let id = lc.read().unwrap().id.clone();
        if let Some(ab) = ab.ab_entries.iter().find(|a| a.personal()) {
            if let Some(p) = ab
                .peers
                .iter()
                .find_map(|p| if p.id == id { Some(p) } else { None })
            {
                if let Ok(hash_password) = base64::decode(p.hash.clone(), base64::Variant::Original)
                {
                    if !hash_password.is_empty() {
                        *password = hash_password.clone();
                        lc.write().unwrap().password_source =
                            PasswordSource::PersonalAb(hash_password);
                    }
                }
            }
        }
    }
}

/// Send login message to peer.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `os_username` - OS username.
/// * `os_password` - OS password.
/// * `password` - Password.
/// * `peer` - [`Stream`] for communicating with peer.
async fn send_login(
    lc: Arc<RwLock<LoginConfigHandler>>,
    os_username: String,
    os_password: String,
    password: Vec<u8>,
    peer: &mut Stream,
) {
    let msg_out = lc
        .read()
        .unwrap()
        .create_login_msg(os_username, os_password, password);
    // Remember the trust key this login sent, so a REQUIRE_2FA forgets the
    // secret only when it was this key the device refused (#1298).
    {
        let lr = msg_out.login_request();
        let sent = (!lr.nd_trusted_proof.is_empty()).then(|| lr.nd_trusted_key.to_vec());
        lc.write().unwrap().nd_sent_trust_key = sent;
    }
    allow_err!(peer.send(&msg_out).await);
}

/// Handle login request made from ui.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `os_username` - OS username.
/// * `os_password` - OS password.
/// * `password` - Password.
/// * `remember` - Whether to remember password.
/// * `peer` - [`Stream`] for communicating with peer.
pub async fn handle_login_from_ui(
    lc: Arc<RwLock<LoginConfigHandler>>,
    os_username: String,
    os_password: String,
    password: String,
    remember: bool,
    peer: &mut Stream,
) {
    lc.write().unwrap().asked_for_password = false;
    if lc.read().unwrap().skips_saved_password() {
        send_login(lc.clone(), os_username, os_password, Vec::new(), peer).await;
        return;
    }
    let last_password = lc.read().unwrap().password.clone();
    let mut hash_password = if password.is_empty() {
        let mut password2 = last_password.clone();
        if password2.is_empty() {
            password2 = lc.read().unwrap().config.password.clone();
            if !password2.is_empty() {
                lc.write().unwrap().password_source = Default::default();
            }
        }
        password2
    } else {
        lc.write().unwrap().password_source = Default::default();
        let mut hasher = Sha256::new();
        hasher.update(password);
        hasher.update(&lc.read().unwrap().hash.salt);
        let res = hasher.finalize();
        lc.write().unwrap().remember = remember;
        res[..].into()
    };
    lc.write()
        .unwrap()
        .note_sent_password(hash_password.clone(), &last_password);
    let mut hasher2 = Sha256::new();
    hasher2.update(&hash_password[..]);
    hasher2.update(&lc.read().unwrap().hash.challenge);
    hash_password = hasher2.finalize()[..].to_vec();

    send_login(lc.clone(), os_username, os_password, hash_password, peer).await;
}

async fn send_switch_login_request(
    lc: Arc<RwLock<LoginConfigHandler>>,
    peer: &mut Stream,
    uuid: Uuid,
) {
    let mut msg_out = Message::new();
    msg_out.set_switch_sides_response(SwitchSidesResponse {
        uuid: Bytes::from(uuid.as_bytes().to_vec()),
        lr: hbb_common::protobuf::MessageField::some(
            lc.read()
                .unwrap()
                .create_login_msg("".to_owned(), "".to_owned(), vec![])
                .login_request()
                .to_owned(),
        ),
        ..Default::default()
    });
    allow_err!(peer.send(&msg_out).await);
}

/// Interface for client to send data and commands.
#[async_trait]
pub trait Interface: Send + Clone + 'static + Sized {
    /// Send message data to remote peer.
    fn send(&self, data: Data);
    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str);
    fn handle_login_error(&self, err: &str) -> bool;
    fn handle_peer_info(&self, pi: PeerInfo);
    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>);
    fn on_error(&self, err: &str) {
        self.msgbox("error", "Error", err, "");
    }
    async fn handle_hash(&self, pass: &str, hash: Hash, peer: &mut Stream) -> bool;
    async fn handle_login_from_ui(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
        peer: &mut Stream,
    );
    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream);

    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>>;

    fn get_id(&self) -> String {
        self.get_lch().read().unwrap().id.clone()
    }

    fn is_force_relay(&self) -> bool {
        self.get_lch().read().unwrap().force_relay
    }

    fn get_switch_code(&self) -> String {
        match self.get_lch().read().unwrap().switch_uuid.clone() {
            Some(u) if !u.is_empty() => {
                use hbb_common::sodiumoxide::crypto::hash::sha256;
                crate::encode64(sha256::hash(u.as_bytes()).0)
            }
            _ => String::new(),
        }
    }

    fn swap_modifier_mouse(&self, _msg: &mut hbb_common::protos::message::MouseEvent) {}

    fn update_direct(&self, direct: Option<bool>) {
        self.get_lch().write().unwrap().direct = direct;
    }

    fn update_received(&self, received: bool) {
        self.get_lch().write().unwrap().received = received;
    }

    fn on_establish_connection_error(&self, err: String) {
        let title = "Connection Error";
        let text = err.to_string();
        let lch = self.get_lch();
        let (is_restarting, direct, received) = {
            let lc = lch.read().unwrap();
            (lc.is_restarting_remote_device(), lc.direct, lc.received)
        };
        if is_restarting {
            log::info!("Restart remote device, suppress connection error: {err}");
            // Flutter treats this as a reconnect control event. The text is kept
            // for legacy UI and existing translation reuse.
            self.msgbox("restarting", "Restarting remote device", "Connection in progress. Please wait.", "");
            return;
        }

        let errno = errno::errno().0;
        // Log the words, not the text key, so a refusal reason reads plainly
        // on the command line and in the log (translate passes other text
        // through unchanged).
        log::error!("Connection closed: {}({errno})", crate::lang::translate(err.clone()));

        // A relay hint is a manual box; everything else takes the normal
        // Connection Error path, where check_if_retry marks a network error
        // reconnectable and the UI reconnects on its own.
        let hint = if cfg!(feature = "flutter") {
            relay_hint_type(direct, errno, &err, received)
        } else {
            None
        };
        match hint {
            Some(hint_type) => self.msgbox(hint_type, title, &text, ""),
            None => self.msgbox("error", title, &text, ""),
        }
    }
}

/// Data used by the client interface.
#[derive(Clone)]
pub enum Data {
    Close,
    RejectInsecureConnection,
    Login((String, String, String, bool)),
    Message(Message),
    SendFiles((i32, JobType, String, String, i32, bool, bool)),
    RemoveDirAll((i32, String, bool, bool)),
    ConfirmDeleteFiles((i32, i32)),
    SetNoConfirm(i32),
    RemoveDir((i32, String)),
    RemoveFile((i32, String, i32, bool)),
    CreateDir((i32, String, bool)),
    CancelJob(i32),
    RemovePortForward(i32),
    AddPortForward((i32, String, i32)),
    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    ToggleClipboardFile,
    NewRDP,
    SetConfirmOverrideFile((i32, i32, bool, bool, bool)),
    RestoreJobs(hbb_common::config::TransferSerde),
    AddJob((i32, JobType, String, String, i32, bool, bool)),
    ResumeJob((i32, bool)),
    RecordScreen(bool),
    RecordFailed(Uuid, usize, String),
    ElevateDirect,
    ElevateWithLogon(String, String),
    NewVoiceCall,
    CloseVoiceCall,
    ContinueInsecureConnection,
    ResetDecoder(Option<usize>),
    RenameFile((i32, String, String, bool)),
    /// The contents of a file to download were compared: the job, the
    /// file's number, the path it is written to and what was found there.
    FileContentChecked((i32, i32, String, hbb_common::fs::DigestCheckResult)),
    TakeScreenshot((i32, String)),
}

pub async fn confirm_insecure_connection(
    interface: &impl Interface,
    receiver: &mut UnboundedReceiver<Data>,
) -> bool {
    log::warn!("The connection is not encrypted: asking the operator before the session starts");
    interface.msgbox(
        "insecure-connection-nocancel-hasclose",
        "Insecure Connection",
        "conn-e2ee-unavailable-tip",
        "",
    );
    while let Some(data) = receiver.recv().await {
        match data {
            Data::ContinueInsecureConnection => return true,
            Data::RejectInsecureConnection => return false,
            Data::Close => return false,
            _ => {}
        }
    }
    false
}

/// Keycode for key events.
#[derive(Clone, Debug)]
pub enum Key {
    ControlKey(ControlKey),
    Chr(u32),
    _Raw(u32),
}

lazy_static::lazy_static! {
    pub static ref KEY_MAP: HashMap<&'static str, Key> =
    [
        ("VK_A", Key::Chr('a' as _)),
        ("VK_B", Key::Chr('b' as _)),
        ("VK_C", Key::Chr('c' as _)),
        ("VK_D", Key::Chr('d' as _)),
        ("VK_E", Key::Chr('e' as _)),
        ("VK_F", Key::Chr('f' as _)),
        ("VK_G", Key::Chr('g' as _)),
        ("VK_H", Key::Chr('h' as _)),
        ("VK_I", Key::Chr('i' as _)),
        ("VK_J", Key::Chr('j' as _)),
        ("VK_K", Key::Chr('k' as _)),
        ("VK_L", Key::Chr('l' as _)),
        ("VK_M", Key::Chr('m' as _)),
        ("VK_N", Key::Chr('n' as _)),
        ("VK_O", Key::Chr('o' as _)),
        ("VK_P", Key::Chr('p' as _)),
        ("VK_Q", Key::Chr('q' as _)),
        ("VK_R", Key::Chr('r' as _)),
        ("VK_S", Key::Chr('s' as _)),
        ("VK_T", Key::Chr('t' as _)),
        ("VK_U", Key::Chr('u' as _)),
        ("VK_V", Key::Chr('v' as _)),
        ("VK_W", Key::Chr('w' as _)),
        ("VK_X", Key::Chr('x' as _)),
        ("VK_Y", Key::Chr('y' as _)),
        ("VK_Z", Key::Chr('z' as _)),
        ("VK_0", Key::Chr('0' as _)),
        ("VK_1", Key::Chr('1' as _)),
        ("VK_2", Key::Chr('2' as _)),
        ("VK_3", Key::Chr('3' as _)),
        ("VK_4", Key::Chr('4' as _)),
        ("VK_5", Key::Chr('5' as _)),
        ("VK_6", Key::Chr('6' as _)),
        ("VK_7", Key::Chr('7' as _)),
        ("VK_8", Key::Chr('8' as _)),
        ("VK_9", Key::Chr('9' as _)),
        ("VK_COMMA", Key::Chr(',' as _)),
        ("VK_SLASH", Key::Chr('/' as _)),
        ("VK_SEMICOLON", Key::Chr(';' as _)),
        ("VK_QUOTE", Key::Chr('\'' as _)),
        ("VK_LBRACKET", Key::Chr('[' as _)),
        ("VK_RBRACKET", Key::Chr(']' as _)),
        ("VK_BACKSLASH", Key::Chr('\\' as _)),
        ("VK_MINUS", Key::Chr('-' as _)),
        ("VK_PLUS", Key::Chr('=' as _)), // it is =, but sciter return VK_PLUS
        ("VK_DIVIDE", Key::ControlKey(ControlKey::Divide)), // numpad
        ("VK_MULTIPLY", Key::ControlKey(ControlKey::Multiply)), // numpad
        ("VK_SUBTRACT", Key::ControlKey(ControlKey::Subtract)), // numpad
        ("VK_ADD", Key::ControlKey(ControlKey::Add)), // numpad
        ("VK_DECIMAL", Key::ControlKey(ControlKey::Decimal)), // numpad
        ("VK_F1", Key::ControlKey(ControlKey::F1)),
        ("VK_F2", Key::ControlKey(ControlKey::F2)),
        ("VK_F3", Key::ControlKey(ControlKey::F3)),
        ("VK_F4", Key::ControlKey(ControlKey::F4)),
        ("VK_F5", Key::ControlKey(ControlKey::F5)),
        ("VK_F6", Key::ControlKey(ControlKey::F6)),
        ("VK_F7", Key::ControlKey(ControlKey::F7)),
        ("VK_F8", Key::ControlKey(ControlKey::F8)),
        ("VK_F9", Key::ControlKey(ControlKey::F9)),
        ("VK_F10", Key::ControlKey(ControlKey::F10)),
        ("VK_F11", Key::ControlKey(ControlKey::F11)),
        ("VK_F12", Key::ControlKey(ControlKey::F12)),
        ("VK_ENTER", Key::ControlKey(ControlKey::Return)),
        ("VK_CANCEL", Key::ControlKey(ControlKey::Cancel)),
        ("VK_BACK", Key::ControlKey(ControlKey::Backspace)),
        ("VK_TAB", Key::ControlKey(ControlKey::Tab)),
        ("VK_CLEAR", Key::ControlKey(ControlKey::Clear)),
        ("VK_RETURN", Key::ControlKey(ControlKey::Return)),
        ("VK_SHIFT", Key::ControlKey(ControlKey::Shift)),
        ("VK_CONTROL", Key::ControlKey(ControlKey::Control)),
        ("VK_MENU", Key::ControlKey(ControlKey::Alt)),
        ("VK_PAUSE", Key::ControlKey(ControlKey::Pause)),
        ("VK_CAPITAL", Key::ControlKey(ControlKey::CapsLock)),
        ("VK_KANA", Key::ControlKey(ControlKey::Kana)),
        ("VK_HANGUL", Key::ControlKey(ControlKey::Hangul)),
        ("VK_JUNJA", Key::ControlKey(ControlKey::Junja)),
        ("VK_FINAL", Key::ControlKey(ControlKey::Final)),
        ("VK_HANJA", Key::ControlKey(ControlKey::Hanja)),
        ("VK_KANJI", Key::ControlKey(ControlKey::Kanji)),
        ("VK_ESCAPE", Key::ControlKey(ControlKey::Escape)),
        ("VK_CONVERT", Key::ControlKey(ControlKey::Convert)),
        ("VK_SPACE", Key::ControlKey(ControlKey::Space)),
        ("VK_PRIOR", Key::ControlKey(ControlKey::PageUp)),
        ("VK_NEXT", Key::ControlKey(ControlKey::PageDown)),
        ("VK_END", Key::ControlKey(ControlKey::End)),
        ("VK_HOME", Key::ControlKey(ControlKey::Home)),
        ("VK_LEFT", Key::ControlKey(ControlKey::LeftArrow)),
        ("VK_UP", Key::ControlKey(ControlKey::UpArrow)),
        ("VK_RIGHT", Key::ControlKey(ControlKey::RightArrow)),
        ("VK_DOWN", Key::ControlKey(ControlKey::DownArrow)),
        ("VK_SELECT", Key::ControlKey(ControlKey::Select)),
        ("VK_PRINT", Key::ControlKey(ControlKey::Print)),
        ("VK_EXECUTE", Key::ControlKey(ControlKey::Execute)),
        ("VK_SNAPSHOT", Key::ControlKey(ControlKey::Snapshot)),
        ("VK_SCROLL", Key::ControlKey(ControlKey::Scroll)),
        ("VK_INSERT", Key::ControlKey(ControlKey::Insert)),
        ("VK_DELETE", Key::ControlKey(ControlKey::Delete)),
        ("VK_HELP", Key::ControlKey(ControlKey::Help)),
        ("VK_SLEEP", Key::ControlKey(ControlKey::Sleep)),
        ("VK_SEPARATOR", Key::ControlKey(ControlKey::Separator)),
        ("VK_NUMPAD0", Key::ControlKey(ControlKey::Numpad0)),
        ("VK_NUMPAD1", Key::ControlKey(ControlKey::Numpad1)),
        ("VK_NUMPAD2", Key::ControlKey(ControlKey::Numpad2)),
        ("VK_NUMPAD3", Key::ControlKey(ControlKey::Numpad3)),
        ("VK_NUMPAD4", Key::ControlKey(ControlKey::Numpad4)),
        ("VK_NUMPAD5", Key::ControlKey(ControlKey::Numpad5)),
        ("VK_NUMPAD6", Key::ControlKey(ControlKey::Numpad6)),
        ("VK_NUMPAD7", Key::ControlKey(ControlKey::Numpad7)),
        ("VK_NUMPAD8", Key::ControlKey(ControlKey::Numpad8)),
        ("VK_NUMPAD9", Key::ControlKey(ControlKey::Numpad9)),
        ("Apps", Key::ControlKey(ControlKey::Apps)),
        ("Meta", Key::ControlKey(ControlKey::Meta)),
        ("RAlt", Key::ControlKey(ControlKey::RAlt)),
        ("RWin", Key::ControlKey(ControlKey::RWin)),
        ("RControl", Key::ControlKey(ControlKey::RControl)),
        ("RShift", Key::ControlKey(ControlKey::RShift)),
        ("CTRL_ALT_DEL", Key::ControlKey(ControlKey::CtrlAltDel)),
        ("LOCK_SCREEN", Key::ControlKey(ControlKey::LockScreen)),
    ].iter().cloned().collect();
}

/// The relay-hint message type for a failed direct connection, or `None` when
/// the error should reconnect by itself. `None` takes the normal Connection
/// Error path, where [`check_if_retry`] marks a network error reconnectable so
/// the UI reconnects on its own, under the same retry limit as a line break.
///
/// A peer reset (Windows error 10054, ECONNRESET 104 elsewhere) of a session
/// that was already carrying data is a network blip and reconnects by itself,
/// the same as a line break. A reset before any data arrived means the direct
/// path never worked, so the relay is worth suggesting, as does a secure-tcp
/// `deadline` (https://github.com/rustdesk/rustdesk-server-pro/discussions/325).
/// An intentional end or a refusal never reaches this: those arrive as a close
/// reason, not as a stream error, so they are not reconnectable regardless.
fn relay_hint_type(direct: Option<bool>, errno: i32, err: &str, received: bool) -> Option<&'static str> {
    if direct != Some(true) {
        return None;
    }
    let is_peer_reset = (cfg!(windows) && (errno == 10054 || err.contains("10054")))
        || (!cfg!(windows) && (errno == 104 || err.contains("104")));
    let is_deadline = !err.contains("Failed") && err.contains("deadline");
    if is_deadline || (is_peer_reset && !received) {
        Some(if received { "relay-hint" } else { "relay-hint2" })
    } else {
        None
    }
}

/// Check if the given message is an error and can be retried.
///
/// # Arguments
///
/// * `msgtype` - The message type.
/// * `title` - The title of the message.
/// * `text` - The text of the message.
#[inline]
pub fn check_if_retry(msgtype: &str, title: &str, text: &str, retry_for_relay: bool) -> bool {
    msgtype == "error"
        && title == "Connection Error"
        && ((text.contains("10054") || text.contains("104")) && retry_for_relay
            || (!text.to_lowercase().contains("offline")
                && !text.to_lowercase().contains("not exist")
                && (!text.to_lowercase().contains("handshake")
                    // https://github.com/snapview/tungstenite-rs/blob/e7e060a89a72cb08e31c25a6c7284dc1bd982e23/src/error.rs#L248
                    || text
                        .to_lowercase()
                        .contains("connection reset without closing handshake") && use_ws())
                && !text.to_lowercase().contains("failed")
                && !text.to_lowercase().contains("resolve")
                && !text.to_lowercase().contains("mismatch")
                && !text.to_lowercase().contains("manually")
                && !text.to_lowercase().contains("restricted")
                && !text.to_lowercase().contains("incoming only")
                && !text.to_lowercase().contains("not allowed")
                && text != PAUSED_TARGET_TEXT))
}

/// What the NeoDesk server sends as other_failure for a computer whose
/// person chose Stop accepting connections (signal refuseTargetPaused).
const PAUSED_TARGET_REFUSAL: &str = "The computer doesn't accept connections right now";

/// The text key the box shows for a paused computer; reconnecting by itself
/// can't help, its person has to accept connections again.
const PAUSED_TARGET_TEXT: &str = "nd-remote-paused";

/// What the NeoDesk server sends when the initiator's own address already
/// holds as many tunnel connections as the relay allows (signal
/// refuseAddressBusy). The exact text has to match the server's.
const ADDRESS_BUSY_REFUSAL: &str =
    "Too many connections from your network right now, please try again in a moment";

/// The text key the box shows when the address is at its connection limit.
/// The app keeps reconnecting on its own as it does for any closed
/// connection, at the same pace, and gets in once a place is free; the box
/// shows this text meanwhile so the person knows why it is waiting.
const ADDRESS_BUSY_TEXT: &str = "nd-tunnel-too-many-connections";

/// What the server sends as other_failure (or a relay's refuse_reason) when
/// it does not put the connection through. The exact text has to match the
/// server's. On its own it tells the person nothing, so the box shows a
/// NeoDesk message instead.
const NOT_AUTHORIZED_REFUSAL: &str = "Not authorized";

/// What the box shows for that refusal when this app's user is not signed in
/// to NeoDesk: signing in may let the connection through. A plain English
/// sentence used as its own text key, so a language without a translation
/// shows the English (translate returns the key unchanged).
const NOT_AUTHORIZED_SIGN_IN_TEXT: &str =
    "The server doesn't know who is calling. Sign in to NeoDesk and try again.";

/// What the box shows for that refusal when this app's user is already signed
/// in: only an administrator can change whether they reach this computer.
const NOT_AUTHORIZED_ADMIN_TEXT: &str =
    "You may not connect to this computer. Ask your administrator.";

/// Whether this app's user is signed in to NeoDesk. The Not authorized
/// refusal reads differently for a signed-in user than for one who still
/// has to sign in.
pub fn signed_in_to_neodesk() -> bool {
    !LocalConfig::get_option("access_token").is_empty()
}

/// The app's own words for a refusal the server named in a punch-hole's
/// other_failure or a relay's refuse_reason: a known marker becomes a text
/// key the box translates, any other text is shown as the server sent it (an
/// older server, or a reason this app doesn't know yet). Not authorized maps
/// to a NeoDesk message chosen by whether this app's user is signed in.
pub fn punch_hole_refusal(other_failure: &str, signed_in: bool) -> &str {
    match other_failure {
        PAUSED_TARGET_REFUSAL => PAUSED_TARGET_TEXT,
        ADDRESS_BUSY_REFUSAL => ADDRESS_BUSY_TEXT,
        NOT_AUTHORIZED_REFUSAL if signed_in => NOT_AUTHORIZED_ADMIN_TEXT,
        NOT_AUTHORIZED_REFUSAL => NOT_AUTHORIZED_SIGN_IN_TEXT,
        other => other,
    }
}

/// The message box type and title for the close reason the controlled side
/// sent. A person who ended the session there, at the computer or from the
/// web console, ended it on purpose: the box says the session ended. Every
/// other reason is a connection error.
/// Why the controller ended a connection whose device it couldn't check
/// (neodeskapp/neodesk#786). The texts are NeoDesk Viewer's.
const HANDSHAKE_NO_SERVER_KEY: &str =
    "Handshake failed: the server key in the settings can't be read, so the device cannot be checked";
const HANDSHAKE_NO_SIGNED_KEY: &str =
    "Handshake failed: the server sent no signed key for the device";
const HANDSHAKE_NOT_SIGNED_BY_SERVER: &str =
    "Handshake failed: the device key is not signed by this server";
const HANDSHAKE_NO_SIGNED_ID: &str = "Handshake failed: the device sent no signed identity";
const HANDSHAKE_SIGNATURE_MISMATCH: &str =
    "Handshake failed: the device signature does not match its key";
const HANDSHAKE_OTHER_ID: &str = "Handshake failed: the device answered for another ID";

/// The device's identity key as the server in the settings (`key`, not
/// empty) signed it for `peer_id`, or why there is none.
fn peer_identity_key(
    peer_id: &str,
    signed_id_pk: &[u8],
    key: &str,
) -> Result<sign::PublicKey, &'static str> {
    let rs_pk = get_rs_pk(key).ok_or(HANDSHAKE_NO_SERVER_KEY)?;
    if signed_id_pk.is_empty() {
        return Err(HANDSHAKE_NO_SIGNED_KEY);
    }
    let (id, pk) =
        decode_id_pk(signed_id_pk, &rs_pk).map_err(|_| HANDSHAKE_NOT_SIGNED_BY_SERVER)?;
    if id != peer_id {
        return Err(HANDSHAKE_OTHER_ID);
    }
    Ok(sign::PublicKey(pk))
}

/// The close reason of a session the controlled side ended because its
/// server switched unattended access off and the permanent password had let
/// the session in (neodeskapp/neodesk#1040; onboard/unattended_off.rs has
/// the same text).
pub const UNATTENDED_OFF_ENDED: &str = "Session ended: unattended access to this computer is not allowed any more.";

/// What the device says when it ends a tunnel's session because its
/// permanent password, which let the session in, is another one now.
pub const PASSWORD_CHANGED_ENDED: &str = "Session ended: the password of this computer changed.";

/// The text the box shows for a device's reason, a language key.
pub fn close_reason_text(reason: &str) -> &str {
    match reason {
        PASSWORD_CHANGED_ENDED => "nd-password-changed-title",
        _ => reason,
    }
}

pub fn close_reason_msgbox(reason: &str) -> (&'static str, &'static str) {
    match reason {
        "Closed manually by the peer" | "Closed manually by web console" | UNATTENDED_OFF_ENDED
        | PASSWORD_CHANGED_ENDED => {
            ("info-nocancel", "nd-session-ended")
        }
        _ => ("error", "Connection Error"),
    }
}

#[cfg(test)]
mod retry_tests {
    use super::{check_if_retry, close_reason_msgbox, punch_hole_refusal, relay_hint_type};

    /// A peer reset of a running direct session reconnects by itself, the same
    /// as a line break: it is no relay hint (`None`), so it takes the normal
    /// Connection Error path where `check_if_retry` marks it reconnectable. A
    /// reset before any data arrived (the direct path never worked) still
    /// suggests the relay, as does a secure-tcp deadline. An intentional end
    /// and a refusal are not reconnectable.
    #[test]
    fn a_peer_reset_of_a_running_session_reconnects_by_itself() {
        // The error a reset carries on this platform.
        #[cfg(windows)]
        let (reset_errno, reset_text) =
            (10054, "An existing connection was forcibly closed by the remote host. (os error 10054)");
        #[cfg(not(windows))]
        let (reset_errno, reset_text) = (104, "Connection reset by peer (os error 104)");

        // A running direct session that is reset: no hint, so it reconnects by
        // itself through the Connection Error path, the same as a line break.
        assert_eq!(relay_hint_type(Some(true), reset_errno, reset_text, true), None);
        assert!(check_if_retry("error", "Connection Error", reset_text, false));
        assert!(check_if_retry("error", "Connection Error", "Timeout", false));

        // A reset before any data arrived still suggests the relay, as does a
        // secure-tcp deadline; a relayed connection never hints.
        assert_eq!(
            relay_hint_type(Some(true), reset_errno, reset_text, false),
            Some("relay-hint2")
        );
        assert_eq!(relay_hint_type(Some(true), 0, "deadline", true), Some("relay-hint"));
        assert_eq!(relay_hint_type(Some(false), reset_errno, reset_text, true), None);

        // An intentional end and a refusal stay as they are: not reconnectable.
        let (msgtype, title) = close_reason_msgbox("Closed manually by the peer");
        assert!(!check_if_retry(msgtype, title, "Closed manually by the peer", false));
        let paused = punch_hole_refusal("The computer doesn't accept connections right now", false);
        assert!(!check_if_retry("error", "Connection Error", paused, false));
    }

    /// A computer whose person paused connections is named as paused, in
    /// the app's words, and the box offers no automatic reconnect (#512 of
    /// neodeskapp/neodesk). An unknown refusal keeps the server's text.
    #[test]
    fn a_paused_computer_is_named_as_paused() {
        let text = punch_hole_refusal("The computer doesn't accept connections right now", false);
        assert_eq!(text, "nd-remote-paused");
        assert!(!check_if_retry("error", "Connection Error", text, true));
        assert_eq!(punch_hole_refusal("something new", false), "something new");
    }

    /// A Not authorized refusal reads as a NeoDesk message that tells the
    /// person what to do, chosen by whether this app's user is signed in:
    /// sign in when they are not, ask an administrator when they are.
    #[test]
    fn not_authorized_tells_the_person_what_to_do() {
        assert_eq!(
            punch_hole_refusal("Not authorized", false),
            "The server doesn't know who is calling. Sign in to NeoDesk and try again."
        );
        assert_eq!(
            punch_hole_refusal("Not authorized", true),
            "You may not connect to this computer. Ask your administrator."
        );
    }

    /// An address at its connection limit is named in the app's words, and
    /// the app keeps reconnecting as it does for any closed connection, so a
    /// session gets back in once a place is free (neodeskapp/neodesk#1290).
    #[test]
    fn an_address_at_its_limit_is_named_and_retried() {
        let text = punch_hole_refusal(
            "Too many connections from your network right now, please try again in a moment",
            false,
        );
        assert_eq!(text, "nd-tunnel-too-many-connections");
        assert!(check_if_retry("error", "Connection Error", text, true));
    }

    #[test]
    fn a_changed_password_is_named_and_not_an_error() {
        let reason = super::PASSWORD_CHANGED_ENDED;
        assert_eq!(close_reason_msgbox(reason), ("info-nocancel", "nd-session-ended"));
        assert_eq!(super::close_reason_text(reason), "nd-password-changed-title");
        assert_eq!(super::close_reason_text("Closed manually by the peer"), "Closed manually by the peer");
    }

    #[test]
    fn incoming_only_error_is_not_retryable() {
        assert!(!check_if_retry(
            "error",
            "Connection Error",
            "Incoming only mode",
            false,
        ));
    }

    /// The controlled side ending the session is no error (#415 of
    /// neodeskapp/neodesk), and the box offers no reconnect.
    #[test]
    fn a_session_ended_on_the_other_side_is_no_error() {
        for reason in ["Closed manually by the peer", "Closed manually by web console", super::UNATTENDED_OFF_ENDED] {
            let (msgtype, title) = close_reason_msgbox(reason);
            assert_eq!((msgtype, title), ("info-nocancel", "nd-session-ended"));
            assert!(!check_if_retry(msgtype, title, reason, true));
        }
        for reason in ["Timeout", "Connection failed due to inactivity", "Connection not allowed"] {
            assert_eq!(close_reason_msgbox(reason), ("error", "Connection Error"));
        }
    }

    /// The caller's app knows the text the controlled side sends (#1040).
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_unattended_off_end_is_the_text_the_device_sends() {
        assert_eq!(super::UNATTENDED_OFF_ENDED, crate::onboard::unattended_off::ENDED_TEXT);
    }

    /// A stock RustDesk or older NeoDesk caller shows every close reason as
    /// a connection error and runs it through the same retry check: the
    /// end for unattended access off is final there too (#1040). A current
    /// caller shows the full sentence from its language file.
    #[test]
    fn an_older_caller_does_not_reconnect_after_the_unattended_off_end() {
        assert!(!check_if_retry("error", "Connection Error", super::UNATTENDED_OFF_ENDED, true));
        assert!(!check_if_retry("error", "Connection Error", super::UNATTENDED_OFF_ENDED, false));
        assert_eq!(
            crate::lang::translate_locale(super::UNATTENDED_OFF_ENDED.to_owned(), "en"),
            "This session ended: the IT of this computer switched unattended access off. Connect again with the one-time password, or wait for the person at the computer to accept."
        );
    }
}

pub async fn hc_connection(
    feedback: i32,
    rendezvous_server: String,
    token: &str,
) -> Option<tokio::sync::mpsc::UnboundedSender<()>> {
    if feedback == 0 || rendezvous_server.is_empty() || token.is_empty() {
        return None;
    }
    let (tx, rx) = unbounded_channel::<()>();
    let token = token.to_owned();
    tokio::spawn(async move {
        allow_err!(hc_connection_(rendezvous_server, rx, token).await);
    });
    Some(tx)
}

async fn hc_connection_(
    rendezvous_server: String,
    mut rx: UnboundedReceiver<()>,
    token: String,
) -> ResultType<()> {
    let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
    let mut last_recv_msg = Instant::now();
    let mut keep_alive = crate::DEFAULT_KEEP_ALIVE;

    let host = check_port(&rendezvous_server, RENDEZVOUS_PORT);
    let mut conn = connect_tcp(host.clone(), CONNECT_TIMEOUT).await?;
    let key = crate::get_key(true).await;
    crate::secure_tcp(&mut conn, &key).await?;
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_hc(HealthCheck {
        token,
        ..Default::default()
    });
    conn.send(&msg_out).await?;
    loop {
        tokio::select! {
            res = rx.recv() => {
                if res.is_none() {
                    log::debug!("HC connection is closed as controlling connection exits");
                    break;
                }
            }
            res = conn.next() => {
                last_recv_msg = Instant::now();
                let bytes = res.ok_or_else(|| anyhow!("Rendezvous connection is reset by the peer"))??;
                if bytes.is_empty() {
                    conn.send_bytes(bytes::Bytes::new()).await?;
                    continue; // heartbeat
                }
                let msg = RendezvousMessage::parse_from_bytes(&bytes)?;
                match msg.union {
                    Some(rendezvous_message::Union::RegisterPkResponse(rpr)) => {
                        if rpr.keep_alive > 0 {
                            keep_alive = rpr.keep_alive * 1000;
                            log::info!("keep_alive: {}ms", keep_alive);
                        }
                    }
                    _ => {}
                }
            }
            _  = timer.tick() => {
                // https://www.emqx.com/en/blog/mqtt-keep-alive
                if last_recv_msg.elapsed().as_millis() as u64 > keep_alive as u64 * 3 / 2 {
                    bail!("HC connection is timeout");
                }
            }
        }
    }
    Ok(())
}

pub mod peer_online {
    use hbb_common::{
        anyhow::bail,
        config::{Config, CONNECT_TIMEOUT, READ_TIMEOUT},
        log,
        rendezvous_proto::*,
        sleep,
        socket_client::connect_tcp,
        ResultType, Stream,
    };

    pub async fn query_online_states<F: FnOnce(Vec<String>, Vec<String>)>(ids: Vec<String>, f: F) {
        let test = false;
        if test {
            sleep(1.5).await;
            let mut onlines = ids;
            let offlines = onlines.drain((onlines.len() / 2)..).collect();
            f(onlines, offlines)
        } else {
            let query_timeout = std::time::Duration::from_millis(3_000);
            match query_online_states_(&ids, query_timeout).await {
                Ok((onlines, offlines)) => {
                    f(onlines, offlines);
                }
                Err(e) => {
                    log::debug!("query onlines, {}", &e);
                }
            }
        }
    }

    async fn create_online_stream() -> ResultType<Stream> {
        let (rendezvous_server, _servers, _contained) =
            crate::get_rendezvous_server(READ_TIMEOUT).await;
        let tmp: Vec<&str> = rendezvous_server.split(":").collect();
        if tmp.len() != 2 {
            bail!("Invalid server address: {}", rendezvous_server);
        }
        let port: u16 = tmp[1].parse()?;
        if port == 0 {
            bail!("Invalid server address: {}", rendezvous_server);
        }
        let online_server = format!("{}:{}", tmp[0], port - 1);
        connect_tcp(online_server, CONNECT_TIMEOUT).await
    }

    /// The online state of `ids` from the rendezvous server, as
    /// (online, offline). Unlike [`query_online_states`], a query that
    /// can't reach the server is an error, not "all offline".
    pub async fn query_online_states_checked(
        ids: &Vec<String>,
        timeout: std::time::Duration,
    ) -> ResultType<(Vec<String>, Vec<String>)> {
        query_online_states_inner(ids, timeout, true).await
    }

    async fn query_online_states_(
        ids: &Vec<String>,
        timeout: std::time::Duration,
    ) -> ResultType<(Vec<String>, Vec<String>)> {
        query_online_states_inner(ids, timeout, false).await
    }

    async fn query_online_states_inner(
        ids: &Vec<String>,
        timeout: std::time::Duration,
        checked: bool,
    ) -> ResultType<(Vec<String>, Vec<String>)> {
        let mut msg_out = RendezvousMessage::new();
        msg_out.set_online_request(OnlineRequest {
            id: Config::get_id(),
            peers: ids.clone(),
            ..Default::default()
        });

        let mut socket = match create_online_stream().await {
            Ok(s) => s,
            Err(e) => {
                log::debug!("Failed to create peers online stream, {e}");
                if checked {
                    bail!("no online stream: {e}");
                }
                return Ok((vec![], ids.clone()));
            }
        };
        // TODO: Use long connections to avoid socket creation
        // If we use a Arc<Mutex<Option<FramedStream>>> to hold and reuse the previous socket,
        // we may face the following error:
        // An established connection was aborted by the software in your host machine. (os error 10053)
        if let Err(e) = socket.send(&msg_out).await {
            log::debug!("Failed to send peers online states query, {e}");
            if checked {
                bail!("online query not sent: {e}");
            }
            return Ok((vec![], ids.clone()));
        }
        // Retry for 2 times to get the online response
        for _ in 0..2 {
            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(timeout.as_millis() as _))
                    .await
            {
                match msg_in.union {
                    Some(rendezvous_message::Union::OnlineResponse(online_response)) => {
                        let states = online_response.states;
                        if states.len() * 8 < ids.len() {
                            bail!("online response too short");
                        }
                        let mut onlines = Vec::new();
                        let mut offlines = Vec::new();
                        for i in 0..ids.len() {
                            // bytes index from left to right
                            let bit_value = 0x01 << (7 - i % 8);
                            if (states[i / 8] & bit_value) == bit_value {
                                onlines.push(ids[i].clone());
                            } else {
                                offlines.push(ids[i].clone());
                            }
                        }
                        return Ok((onlines, offlines));
                    }
                    _ => {
                        // ignore
                    }
                }
            } else {
                // TODO: Make sure socket closed?
                bail!("Online stream receives None");
            }
        }

        bail!("Failed to query online states, no online response");
    }

    #[cfg(test)]
    mod tests {
        use hbb_common::tokio;

        #[tokio::test]
        async fn test_query_onlines() {
            let _config = crate::ipc::device_key_tests::lock();
            super::query_online_states(
                vec![
                    "152183996".to_owned(),
                    "165782066".to_owned(),
                    "155323351".to_owned(),
                    "460952777".to_owned(),
                ],
                |onlines: Vec<String>, offlines: Vec<String>| {
                    println!("onlines: {:?}, offlines: {:?}", &onlines, &offlines);
                },
            )
            .await;
        }
    }
}

async fn test_udp_uat(
    udp_socket: Arc<UdpSocket>,
    server_addr: SocketAddr,
    udp_port: Arc<Mutex<u16>>,
    mut stop_udp_rx: oneshot::Receiver<()>,
) -> ResultType<()> {
    let (tx, mut rx) = oneshot::channel::<_>();
    let mut stun_done = false;
    tokio::spawn(async {
        if let Ok(v) = crate::test_nat_ipv4().await {
            tx.send(v).ok();
        }
    });

    let start = Instant::now();
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_test_nat_request(TestNatRequest {
        ..Default::default()
    });
    // Adaptive retry strategy that works within TCP RTT constraints
    // Start with aggressive sending, then back off
    let mut retry_interval = Duration::from_millis(20); // Start fast
    const MAX_INTERVAL: Duration = Duration::from_millis(200);
    let mut packets_sent = 0;

    // Send initial burst to improve reliability
    let data = msg_out.write_to_bytes()?;
    for _ in 0..2 {
        if let Err(e) = udp_socket.send_to(&data, server_addr).await {
            log::warn!("Failed to send initial UDP NAT test packet: {}", e);
        } else {
            packets_sent += 1;
        }
    }
    let mut last_send_time = Instant::now();
    let mut buf = [0u8; 1500];

    loop {
        tokio::select! {
            res = &mut rx, if !stun_done => {
                // Without an answer the ID server's may still come. The
                // channel must not be asked again: that panics
                stun_done = true;
                if let Ok((addr, server)) = res {
                    *udp_port.lock().unwrap() = addr.port();
                    log::debug!("UDP NAT test received response from {}: {}", addr, server);
                    break;
                }
            }
            _ = &mut stop_udp_rx => {
                log::debug!("UDP NAT test received stop signal after {} packets", packets_sent);
                break;
            }
            _ = hbb_common::sleep(retry_interval.as_secs_f32()) => {
                // Adaptive retry: send fewer packets as time goes on
                let elapsed = last_send_time.elapsed();

                if elapsed >= retry_interval {
                    // Send single packet (not double) to reduce network load
                    if let Err(e) = udp_socket.send_to(&data, server_addr).await {
                        log::warn!("Failed to send UDP NAT test retry packet: {}", e);
                    } else {
                        packets_sent += 1;
                    }

                    // Exponentially increase interval to reduce network pressure
                    retry_interval = std::cmp::min(
                        Duration::from_millis((retry_interval.as_millis() as f64 * 1.5) as u64),
                        MAX_INTERVAL
                    );
                    last_send_time = Instant::now();
                }
            }
            res = udp_socket.recv(&mut buf[..]) => {
                match res {
                    Ok(n) => {
                        match RendezvousMessage::parse_from_bytes(&buf[0..n]) {
                            Ok(msg_in) => {
                                if let Some(rendezvous_message::Union::TestNatResponse(response)) = msg_in.union {
                                    *udp_port.lock().unwrap() = response.port as u16;
                                    break;
                                }
                            }
                            Err(e) => {
                                log::warn!("Failed to parse UDP NAT test response: {}", e);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("UDP NAT test socket error: {}", e);
                    }
                }
            }
        }
    }

    let final_port = *udp_port.lock().unwrap();
    log::debug!(
        "UDP NAT test to {:?} finished: time={:?}, port={}, packets_sent={}, success={}",
        server_addr,
        start.elapsed(),
        final_port,
        packets_sent,
        final_port > 0
    );
    Ok(())
}

#[inline]
async fn udp_nat_connect(
    socket: Arc<UdpSocket>,
    typ: &'static str,
    ms_timeout: u64,
) -> ResultType<(Stream, Option<KcpStream>, &'static str)> {
    // One limit for both steps: the relay waits until every direct way failed
    let limit = Duration::from_millis(ms_timeout);
    let connect = async {
        crate::punch_udp(socket.clone(), false).await?;
        KcpStream::connect(socket, limit).await
    };
    let (kcp, stream) = tokio::time::timeout(limit, connect)
        .await
        .map_err(|_| anyhow!("no {typ} connection within {limit:?}"))
        .and_then(|res| res)
        .map_err(|err| {
            log::debug!("Failed to connect over {typ}: {err}");
            err
        })?;
    Ok((stream, Some(kcp), typ))
}

#[cfg(test)]
mod typed_id_tests {
    use super::TypedId;

    #[test]
    fn a_session_goes_by_the_id_and_the_server_only() {
        let parse = |typed| {
            let typed = TypedId::parse(typed);
            (typed.id, typed.other_server.map(|(id, server, key)| [id, server, key]), typed.relay)
        };
        let at = |key: &str| Some(["123".to_owned(), "desk.example:21116".to_owned(), key.to_owned()]);
        let name = "123@desk.example:21116".to_owned();
        assert_eq!(parse("123"), ("123".to_owned(), None, false));
        assert_eq!(parse("123/r"), ("123".to_owned(), None, true));
        assert_eq!(parse("123@public"), ("123".to_owned(), None, false));
        assert_eq!(parse("123@desk.example:21116"), (name.clone(), at(""), false));
        assert_eq!(parse("123/r@desk.example:21116?key=a/b+c="), (name.clone(), at("a/b+c="), true));
        // Its own name stays the same
        assert_eq!(parse(&name).0, name);
    }
}

#[cfg(test)]
mod password_changed_tests {
    use super::*;

    /// Keeps the message boxes it is asked to show.
    #[derive(Clone, Default)]
    pub(super) struct Boxes {
        pub(super) lc: Arc<RwLock<LoginConfigHandler>>,
        pub(super) shown: Arc<Mutex<Vec<(String, String, String)>>>,
    }

    #[async_trait]
    impl Interface for Boxes {
        fn send(&self, _data: Data) {}
        fn msgbox(&self, msgtype: &str, title: &str, text: &str, _link: &str) {
            self.shown
                .lock()
                .unwrap()
                .push((msgtype.to_owned(), title.to_owned(), text.to_owned()));
        }
        fn handle_login_error(&self, err: &str) -> bool {
            handle_login_error(self.lc.clone(), err, self)
        }
        fn handle_peer_info(&self, _pi: PeerInfo) {}
        fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}
        async fn handle_hash(&self, _pass: &str, _hash: Hash, _peer: &mut Stream) -> bool {
            true
        }
        async fn handle_login_from_ui(
            &self,
            _os_username: String,
            _os_password: String,
            _password: String,
            _remember: bool,
            _peer: &mut Stream,
        ) {
        }
        async fn handle_test_delay(&self, _t: TestDelay, _peer: &mut Stream) {}
        fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
            self.lc.clone()
        }
    }

    fn wrong_password_box(sent: &[u8], last: &[u8]) -> (String, String, String) {
        let ui = Boxes::default();
        ui.lc.write().unwrap().note_sent_password(sent.to_vec(), last);
        assert!(ui.handle_login_error(LOGIN_MSG_PASSWORD_WRONG));
        assert!(ui.lc.read().unwrap().password.is_empty());
        let shown = ui.shown.lock().unwrap();
        assert_eq!(shown.len(), 1);
        shown[0].clone()
    }

    /// A session that reconnects with the password it logged in with, after
    /// the other computer changed its one-time password, says the password
    /// changed there (#414 of neodeskapp/neodesk), not "Wrong password".
    #[test]
    fn a_reconnect_turned_down_says_the_password_changed() {
        let (msgtype, title, text) = wrong_password_box(b"hash of the old one", b"hash of the old one");
        assert_eq!(msgtype, "re-input-password");
        assert_eq!(title, "nd-password-changed-title");
        assert_eq!(text, "nd-password-changed-text");
    }

    /// A password someone typed, or one the session hadn't logged in with,
    /// is a wrong password as before.
    #[test]
    fn a_new_password_turned_down_is_a_wrong_password() {
        for (sent, last) in [(&b"typed"[..], &b""[..]), (b"typed", b"hash of the old one")] {
            let (msgtype, title, _) = wrong_password_box(sent, last);
            assert_eq!(msgtype, "re-input-password");
            assert_eq!(title, LOGIN_MSG_PASSWORD_WRONG);
        }
    }

    /// The flag holds for one answer: after it, the person types a password.
    #[test]
    fn the_changed_password_box_comes_once() {
        let ui = Boxes::default();
        ui.lc.write().unwrap().note_sent_password(b"old".to_vec(), b"old");
        ui.handle_login_error(LOGIN_MSG_PASSWORD_WRONG);
        ui.handle_login_error(LOGIN_MSG_PASSWORD_WRONG);
        let shown = ui.shown.lock().unwrap();
        assert_eq!(shown[0].1, "nd-password-changed-title");
        assert_eq!(shown[1].1, LOGIN_MSG_PASSWORD_WRONG);
    }
}

#[cfg(test)]
mod nd_caller_secret_tests {
    use super::*;

    /// Tunnels open at the same time log in at the same time: each asks for
    /// its own target, with the caller secret of its own relay response, and
    /// the login one of them made is there for the next.
    #[test]
    fn connections_of_two_tunnels_keep_their_own_target_and_secret() {
        let _config = crate::ipc::device_key_tests::lock();
        let mut session = LoginConfigHandler::default();
        session.id = "tunnel-state-test".to_owned();
        session.conn_type = ConnType::PORT_FORWARD;
        let mut web = session.for_tunnel_connection(("".to_owned(), 80));
        let mut database = session.for_tunnel_connection(("db".to_owned(), 5432));
        for (connection, secret) in [(&mut web, "secret-web"), (&mut database, "secret-database")] {
            let mut rr = RelayResponse::new();
            rr.nd_caller_secret = secret.to_owned();
            connection.note_relay_response(&rr);
        }
        let asks = |connection: &LoginConfigHandler| {
            let msg = connection.create_login_msg(String::new(), String::new(), Vec::new());
            let request = msg.login_request();
            (request.port_forward().host.clone(), request.port_forward().port, request.nd_caller_secret.clone())
        };
        assert_eq!(asks(&web), ("".to_owned(), 80, "secret-web".to_owned()));
        assert_eq!(asks(&database), ("db".to_owned(), 5432, "secret-database".to_owned()));

        web.note_sent_password(vec![7; 32], &[]);
        session.take_login(&web);
        let next = session.for_tunnel_connection(("db".to_owned(), 5432));
        assert_eq!(next.password, vec![7; 32]);
        assert_eq!(asks(&next), ("db".to_owned(), 5432, "".to_owned()));
    }

    /// The device got a new password. The person types it for one connection
    /// while an older one is still on its way with the old password: its
    /// refusal must not take the new one away, nor may a connection that ends
    /// before it sent any. The old one isn't sent again, also when the app had
    /// remembered it.
    #[test]
    fn a_late_refusal_keeps_the_password_typed_meanwhile() {
        let _config = crate::ipc::device_key_tests::lock();
        let (old, new) = (vec![1; 32], vec![2; 32]);
        let mut session = LoginConfigHandler::default();
        session.id = "tunnel-late-refusal-test".to_owned();
        session.password = old.clone();
        session.remember = true;
        let connection = |session: &LoginConfigHandler| session.for_tunnel_connection(("".to_owned(), 80));
        let refuse = |connection: &mut LoginConfigHandler| {
            connection.note_sent_password(old.clone(), &old);
            connection.note_refused_password();
        };
        let (mut late, mut first, mut ended) = (connection(&session), connection(&session), connection(&session));

        refuse(&mut first);
        assert!(!session.has_newer_password(&first));
        session.forget_refused_password(&first);
        assert!(!session.has_newer_password(&first));
        assert!(session.password.is_empty(), "the old password is sent again");
        assert!(connection(&session).unless_refused(old.clone()).is_empty(), "the remembered one is sent again");
        first.note_sent_password(new.clone(), &[]);
        first.handle_peer_info(&PeerInfo::new());
        session.take_login(&first);
        assert_eq!(session.unless_refused(old.clone()), old, "refused although it may be right again");

        refuse(&mut late);
        assert!(session.has_newer_password(&late), "the person is asked again for nothing");
        session.forget_refused_password(&late);
        ended.password.clear();
        session.forget_refused_password(&ended);
        assert_eq!(session.password, new);
        assert_eq!(session.unless_refused(new.clone()), new);
        assert!(session.remember);
    }

    /// The controller copies the caller secret of signal's relay response
    /// into its login request, and a later response without one clears it
    /// (A279).
    #[test]
    fn the_login_request_carries_the_relay_responses_caller_secret() {
        let _config = crate::ipc::device_key_tests::lock();
        let mut lc = LoginConfigHandler::default();
        let mut rr = RelayResponse::new();
        rr.nd_caller_secret = "q3Jx_9vT-2mYc8LwPz0aRk5NdE7uFhGsVbI4oA1eWnU".to_owned();
        lc.note_relay_response(&rr);
        let msg = lc.create_login_msg(String::new(), String::new(), Vec::new());
        assert_eq!(
            msg.login_request().nd_caller_secret,
            "q3Jx_9vT-2mYc8LwPz0aRk5NdE7uFhGsVbI4oA1eWnU"
        );
        lc.note_relay_response(&RelayResponse::new());
        let msg = lc.create_login_msg(String::new(), String::new(), Vec::new());
        assert_eq!(msg.login_request().nd_caller_secret, "");
    }

    /// A device the app trusts proves itself by signing this session's binding
    /// with its bare ID, so an account reached as "id@server" (#428) still
    /// matches the device's bare ID, and the proof is sent as the login's
    /// trust key and proof (#1298).
    #[test]
    fn the_trust_proof_signs_the_bare_id() {
        let _config = crate::ipc::device_key_tests::lock();
        let (public, secret) = crate::trusted_device::gen_keypair();
        let (device_identity, _) = sign::gen_keypair();
        let identity = device_identity.0.to_vec();

        let mut lc = LoginConfigHandler::default();
        lc.id = "123@desk.example:21116".to_owned();
        lc.other_server = Some((
            "123".to_owned(),
            "desk.example:21116".to_owned(),
            String::new(),
        ));
        lc.nd_peer_keys = PeerKeys {
            identity: Some(identity.clone()),
            device_handshake: vec![1, 2, 3],
            caller_handshake: vec![4, 5, 6],
        };
        // The login reads the secret from the device's config on disk.
        lc.nd_store_trust_secret(&secret);

        let msg = lc.create_login_msg(String::new(), String::new(), Vec::new());
        let lr = msg.login_request();
        assert_eq!(lr.nd_trusted_key, bytes::Bytes::from(public.clone()));
        assert!(!lr.nd_trusted_proof.is_empty());

        let (device_handshake, caller_handshake) = (vec![1u8, 2, 3], vec![4u8, 5, 6]);
        let bare = crate::trusted_device::Binding {
            device_id: "123",
            device_identity_key: &identity,
            caller_trusted_key: &public,
            device_handshake: &device_handshake,
            caller_handshake: &caller_handshake,
        };
        let with_server = crate::trusted_device::Binding {
            device_id: "123@desk.example:21116",
            ..bare
        };
        assert!(
            crate::trusted_device::verify(&public, &bare, &lr.nd_trusted_proof),
            "the device verifies the proof with its bare ID"
        );
        assert!(
            !crate::trusted_device::verify(&public, &with_server, &lr.nd_trusted_proof),
            "the id@server form must not match the signed bare ID"
        );
    }

    /// No proof travels over an unencrypted session, even with a secret stored
    /// (the handshake messages the binding needs are not there).
    #[test]
    fn no_trust_proof_without_encryption() {
        let _config = crate::ipc::device_key_tests::lock();
        let (_public, secret) = crate::trusted_device::gen_keypair();
        let (device_identity, _) = sign::gen_keypair();
        let mut lc = LoginConfigHandler::default();
        lc.id = "123".to_owned();
        // The login reads the secret from the device's config on disk.
        lc.nd_store_trust_secret(&secret);
        lc.nd_peer_keys = PeerKeys {
            identity: Some(device_identity.0.to_vec()),
            device_handshake: Vec::new(),
            caller_handshake: Vec::new(),
        };
        // No handshake messages: an unencrypted session proves nothing.
        let lr = lc
            .create_login_msg(String::new(), String::new(), Vec::new())
            .login_request()
            .clone();
        assert!(lr.nd_trusted_key.is_empty(), "no key over an unencrypted session");
        assert!(lr.nd_trusted_proof.is_empty(), "no proof over an unencrypted session");

        // The same stored secret proves once the session is encrypted, so the
        // gate above is the encryption, not a missing secret.
        lc.nd_peer_keys.device_handshake = vec![1, 2, 3];
        lc.nd_peer_keys.caller_handshake = vec![4, 5, 6];
        let lr = lc
            .create_login_msg(String::new(), String::new(), Vec::new())
            .login_request()
            .clone();
        assert!(!lr.nd_trusted_proof.is_empty(), "a proof over an encrypted session");
    }

    /// nd_make_trust_key (used for a tunnel, where the connection makes the
    /// key) gives a key only over an encrypted session and leaves a matching
    /// pending secret (#1298).
    #[test]
    fn nd_make_trust_key_only_over_an_encrypted_session() {
        let _config = crate::ipc::device_key_tests::lock();
        let mut lc = LoginConfigHandler::default();
        assert!(lc.nd_make_trust_key().is_empty(), "no key without a handshake");
        assert!(lc.nd_pending_trust.is_none(), "nothing pending without a handshake");

        let (device_identity, _) = sign::gen_keypair();
        lc.nd_peer_keys = PeerKeys {
            identity: Some(device_identity.0.to_vec()),
            device_handshake: vec![1, 2, 3],
            caller_handshake: vec![4, 5, 6],
        };
        let key = lc.nd_make_trust_key();
        assert!(!key.is_empty(), "a key over an encrypted session");
        let secret = lc.nd_pending_trust.clone().expect("the secret is pending");
        let public = crate::trusted_device::public_of(&secret).unwrap();
        assert_eq!(key, bytes::Bytes::from(public), "the pending secret matches the key sent");
    }

    /// Two windows to one device share the secret on disk. A window that
    /// reconnected from a stale copy, or that sent an old key, must not delete
    /// the newer secret another window stored; only the key the device actually
    /// refused and the disk still holds is dropped (neodeskapp/neodesk#1298).
    #[test]
    fn a_stale_window_does_not_delete_a_newer_trust_secret() {
        let _config = crate::ipc::device_key_tests::lock();
        use hbb_common::base64::Engine;
        let b64 = |s: &[u8]| {
            hbb_common::base64::engine::general_purpose::STANDARD.encode(s)
        };
        let mut a = LoginConfigHandler::default();
        a.id = "shared-trust-test".to_owned();
        let mut b = LoginConfigHandler::default();
        b.id = a.id.clone();
        // Start clean.
        let mut cfg = a.load_config();
        cfg.options.remove("nd-trusted-secret");
        a.save_config(cfg);

        // Window B stores its secret on the shared config.
        let (_pub_b, secret_b) = crate::trusted_device::gen_keypair();
        b.nd_store_trust_secret(&secret_b);

        // A sent no proof (a stale reconnect, trusted devices off, or an
        // unencrypted session): a REQUIRE_2FA keeps B's secret.
        a.nd_sent_trust_key = None;
        a.nd_forget_trust_secret();
        assert_eq!(
            a.load_config().options.get("nd-trusted-secret").cloned(),
            Some(b64(&secret_b)),
            "no proof was sent, so nothing is dropped"
        );

        // A sent its own old key, which B replaced: forgetting keeps B's newer
        // secret, since the disk no longer holds A's key.
        let (pub_a, _secret_a) = crate::trusted_device::gen_keypair();
        a.nd_sent_trust_key = Some(pub_a);
        a.nd_forget_trust_secret();
        assert_eq!(
            a.load_config().options.get("nd-trusted-secret").cloned(),
            Some(b64(&secret_b)),
            "a stale key does not delete the newer secret"
        );

        // Only the very key the device refused, still on disk, is dropped.
        a.nd_sent_trust_key = Some(crate::trusted_device::public_of(&secret_b).unwrap());
        a.nd_forget_trust_secret();
        assert!(
            !a.load_config().options.contains_key("nd-trusted-secret"),
            "the refused key the disk holds is dropped"
        );
    }

    /// On a peer connection without encryption the secret is not sent: its
    /// login would travel in clear (A279, second security review).
    #[test]
    fn an_unencrypted_connection_carries_no_caller_secret() {
        let _config = crate::ipc::device_key_tests::lock();
        let mut lc = LoginConfigHandler::default();
        let mut rr = RelayResponse::new();
        rr.nd_caller_secret = "q3Jx_9vT-2mYc8LwPz0aRk5NdE7uFhGsVbI4oA1eWnU".to_owned();
        lc.note_relay_response(&rr);
        lc.note_stream_secured(true);
        assert_ne!(lc.create_login_msg(String::new(), String::new(), Vec::new()).login_request().nd_caller_secret, "");
        lc.note_stream_secured(false);
        assert_eq!(lc.create_login_msg(String::new(), String::new(), Vec::new()).login_request().nd_caller_secret, "");
    }
}

/// The controller ends every connection whose device it can't check when a server key is set
/// (neodeskapp/neodesk#786). Before, a changed signed identity made it go on unencrypted.
#[cfg(test)]
mod signed_id_tests {
    use super::*;
    use hbb_common::{sodiumoxide::crypto::box_, tcp::FramedStream};

    const PEER_ID: &str = "123456789";

    fn id_pk(id: &str, pk: &[u8]) -> Vec<u8> {
        IdPk {
            id: id.to_owned(),
            pk: pk.to_vec().into(),
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    }

    fn signed_id(signed: Vec<u8>) -> Message {
        let mut msg = Message::new();
        msg.set_signed_id(SignedId {
            id: signed.into(),
            ..Default::default()
        });
        msg
    }

    /// A device on loopback that sends `first` and hands back the controller's next message,
    /// None when the controller closed without one.
    async fn device(first: Message) -> (String, tokio::sync::oneshot::Receiver<Option<Message>>) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, addr) = listener.accept().await.unwrap();
            let mut s = FramedStream::from(stream, addr);
            // The controller may already have ended the connection
            let _ = s.send(&first).await;
            let next = match timeout(3000, s.next()).await {
                Ok(Some(Ok(bytes))) => Message::parse_from_bytes(&bytes).ok(),
                _ => None,
            };
            tx.send(next).ok();
        });
        (host, rx)
    }

    struct Outcome {
        result: ResultType<Option<Vec<u8>>>,  // the device's identity key, for the test
        secured: bool,
        device_got: Option<Message>,
    }

    async fn connect(first: Message, signed_id_pk: Vec<u8>, key: &str) -> Outcome {
        let (host, got) = device(first).await;
        let mut conn = hbb_common::socket_client::connect_tcp(host, 3000)
            .await
            .unwrap();
        let result = Client::secure_connection(PEER_ID, signed_id_pk, key, &mut conn).await.map(|k| k.identity);
        let secured = conn.is_secured();
        drop(conn);
        Outcome {
            result,
            secured,
            device_got: got.await.unwrap(),
        }
    }

    /// A server key, a device identity key the server signed for PEER_ID, and what the device
    /// would sign its session key with.
    struct Setup {
        key: String,
        signed_id_pk: Vec<u8>,
        device_sk: sign::SecretKey,
        rs_sk: sign::SecretKey,
    }

    fn setup() -> Setup {
        let (rs_pk, rs_sk) = sign::gen_keypair();
        let (device_pk, device_sk) = sign::gen_keypair();
        Setup {
            key: crate::encode64(rs_pk.0),
            signed_id_pk: sign::sign(&id_pk(PEER_ID, &device_pk.0), &rs_sk),
            device_sk,
            rs_sk,
        }
    }

    fn session_key() -> Vec<u8> {
        box_::gen_keypair().0 .0.to_vec()
    }

    fn refused(o: &Outcome, why: &str) {
        match &o.result {
            Err(e) => assert_eq!(e.to_string(), why),
            Ok(pk) => panic!(
                "went on (pk {:?}, secured {}) instead of: {}",
                pk, o.secured, why
            ),
        }
        assert!(!o.secured);
    }

    #[tokio::test]
    async fn a_device_that_signs_with_its_key_gets_an_encrypted_connection() {
        let s = setup();
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        let o = connect(first, s.signed_id_pk, &s.key).await;
        assert!(o.result.unwrap().is_some() && o.secured);
        assert!(matches!(
            o.device_got.and_then(|m| m.union),
            Some(message::Union::PublicKey(pk)) if pk.asymmetric_value.len() == box_::PUBLICKEYBYTES
        ));
    }

    #[tokio::test]
    async fn a_changed_byte_in_the_signed_identity_ends_the_connection() {
        let s = setup();
        let mut signed = sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk);
        signed[0] ^= 1;
        let o = connect(signed_id(signed), s.signed_id_pk, &s.key).await;
        refused(&o, HANDSHAKE_SIGNATURE_MISMATCH);
        // RustDesk's "update your key" message still reaches the device
        assert!(matches!(
            o.device_got.and_then(|m| m.union),
            Some(message::Union::PublicKey(pk)) if pk.asymmetric_value.is_empty()
        ));
    }

    #[tokio::test]
    async fn an_identity_signed_by_another_key_ends_the_connection() {
        let s = setup();
        let (_, other_sk) = sign::gen_keypair();
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &other_sk));
        refused(
            &connect(first, s.signed_id_pk, &s.key).await,
            HANDSHAKE_SIGNATURE_MISMATCH,
        );
    }

    #[tokio::test]
    async fn a_device_that_answers_for_another_id_ends_the_connection() {
        let s = setup();
        let first = signed_id(sign::sign(
            &id_pk("987654321", &session_key()),
            &s.device_sk,
        ));
        let o = connect(first, s.signed_id_pk, &s.key).await;
        refused(&o, HANDSHAKE_OTHER_ID);
        assert!(o.device_got.is_none(), "no key went to the device");
    }

    #[tokio::test]
    async fn a_device_that_sends_no_signed_identity_ends_the_connection() {
        let s = setup();
        let mut first = Message::new();
        first.set_test_delay(TestDelay::default());
        refused(
            &connect(first, s.signed_id_pk, &s.key).await,
            HANDSHAKE_NO_SIGNED_ID,
        );
    }

    #[tokio::test]
    async fn no_signed_key_from_the_server_ends_the_connection() {
        let s = setup();
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        let o = connect(first, Vec::new(), &s.key).await;
        refused(&o, HANDSHAKE_NO_SIGNED_KEY);
        assert!(o.device_got.is_none());
    }

    #[tokio::test]
    async fn a_device_key_signed_by_another_server_ends_the_connection() {
        let s = setup();
        let (_, other_rs_sk) = sign::gen_keypair();
        let (device_pk, _) = sign::gen_keypair();
        let signed_id_pk = sign::sign(&id_pk(PEER_ID, &device_pk.0), &other_rs_sk);
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        refused(
            &connect(first, signed_id_pk, &s.key).await,
            HANDSHAKE_NOT_SIGNED_BY_SERVER,
        );
    }

    #[tokio::test]
    async fn a_device_key_the_server_signed_for_another_id_ends_the_connection() {
        let s = setup();
        let (device_pk, _) = sign::gen_keypair();
        let signed_id_pk = sign::sign(&id_pk("987654321", &device_pk.0), &s.rs_sk);
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        refused(
            &connect(first, signed_id_pk, &s.key).await,
            HANDSHAKE_OTHER_ID,
        );
    }

    #[tokio::test]
    async fn a_server_key_that_cant_be_read_ends_the_connection() {
        let s = setup();
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        refused(
            &connect(first, s.signed_id_pk, "not a key").await,
            HANDSHAKE_NO_SERVER_KEY,
        );
    }

    /// Without a server key nothing can be checked: RustDesk's way, unencrypted, and the
    /// operator is asked before the session starts (io_loop).
    #[tokio::test]
    async fn without_a_server_key_the_connection_goes_on_unencrypted() {
        let s = setup();
        let first = signed_id(sign::sign(&id_pk(PEER_ID, &session_key()), &s.device_sk));
        let o = connect(first, s.signed_id_pk, "").await;
        assert!(matches!(o.result, Ok(None)));
        assert!(!o.secured);
    }
}

/// Key exchange versions in the peer handshake (neodeskapp/neodesk#728): the controller against
/// a stand-in controlled peer that runs the version it is told, as hbb_common's does.
#[cfg(test)]
mod kx_tests {
    use super::*;
    use hbb_common::{
        sodiumoxide::crypto::box_,
        tcp::{Encrypt, FramedStream, KxTranscript, KX_VERSION_LATEST},
    };

    const PEER_ID: &str = "123456789";

    struct Seen {
        picked: u32,
        decrypted: bool,
    }

    fn test_delay(time: i64) -> Message {
        let mut msg = Message::new();
        msg.set_test_delay(TestDelay {
            time,
            ..Default::default()
        });
        msg
    }

    fn delay_in(bytes: &[u8]) -> Option<i64> {
        match Message::parse_from_bytes(bytes).ok()?.union? {
            message::Union::TestDelay(t) => Some(t.time),
            _ => None,
        }
    }

    /// A controlled peer on loopback that offers `advertised` in its signed identity and runs
    /// the key under `run`, or the controller's pick when `None`, then sends one message and
    /// reads one. Returns the host, its identity as the signal server signs it, and what it saw.
    async fn controlled_stub(
        advertised: u32,
        run: Option<u32>,
        rs_sk: sign::SecretKey,
    ) -> (String, Vec<u8>, tokio::sync::oneshot::Receiver<Seen>) {
        let (sign_pk, sign_sk) = sign::gen_keypair();
        let id_pk = |pk: &[u8], kx_version| {
            IdPk {
                id: PEER_ID.to_owned(),
                pk: pk.to_vec().into(),
                kx_version,
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap()
        };
        let signed_id_pk = sign::sign(&id_pk(&sign_pk.0, 0), &rs_sk);
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, addr) = listener.accept().await.unwrap();
            let mut s = FramedStream::from(stream, addr);
            let (our_pk_b, our_sk_b) = box_::gen_keypair();
            let mut msg = Message::new();
            msg.set_signed_id(SignedId {
                id: sign::sign(&id_pk(&our_pk_b.0, advertised), &sign_sk).into(),
                ..Default::default()
            });
            s.send(&msg).await.unwrap();
            let bytes = s.next().await.unwrap().unwrap();
            let Some(message::Union::PublicKey(pk)) =
                Message::parse_from_bytes(&bytes).unwrap().union
            else {
                panic!("expected the controller's public key");
            };
            let key =
                Encrypt::decode(&pk.symmetric_value, &pk.asymmetric_value, &our_sk_b).unwrap();
            let t = KxTranscript {
                initiator_pk: &pk.asymmetric_value,
                responder_pk: &our_pk_b.0,
                advertised,
                picked: run.unwrap_or(pk.kx_version),
            };
            if t.picked == 0 {
                s.set_key(key);
            } else {
                s.set_key_split(key, false, &t).unwrap();
            }
            s.send(&test_delay(2)).await.unwrap();
            let decrypted = matches!(s.next().await, Some(Ok(b)) if delay_in(&b) == Some(1));
            tx.send(Seen {
                picked: pk.kx_version,
                decrypted,
            })
            .ok();
        });
        (host, signed_id_pk, rx)
    }

    async fn handshake(advertised: u32, run: Option<u32>) -> (Seen, bool) {
        let (rs_pk, rs_sk) = sign::gen_keypair();
        let (host, signed_id_pk, seen) = controlled_stub(advertised, run, rs_sk).await;
        let mut conn = hbb_common::socket_client::connect_tcp(host, 3000)
            .await
            .unwrap();
        let pk =
            Client::secure_connection(PEER_ID, signed_id_pk, &crate::encode64(rs_pk.0), &mut conn)
                .await
                .unwrap();
        assert!(pk.identity.is_some() && conn.is_secured());
        conn.send(&test_delay(1)).await.unwrap();
        let decrypted = matches!(
            timeout(3000, conn.next()).await,
            Ok(Some(Ok(b))) if delay_in(&b) == Some(2)
        );
        (seen.await.unwrap(), decrypted)
    }

    #[tokio::test]
    async fn new_peers_pick_version_1_and_exchange_data_both_ways() {
        let (seen, decrypted) = handshake(KX_VERSION_LATEST, None).await;
        assert_eq!(seen.picked, 1);
        assert!(seen.decrypted && decrypted);
    }

    #[tokio::test]
    async fn a_peer_from_before_versions_gets_version_0() {
        let (seen, decrypted) = handshake(0, Some(0)).await;
        assert_eq!(seen.picked, 0);
        assert!(seen.decrypted && decrypted);
    }

    /// The app as controller against a device that offers version 2: the
    /// hybrid exchange runs and nothing of an older one goes out.
    #[tokio::test]
    async fn a_device_that_offers_version_2_gets_it() {
        let _min = crate::kx_minimum::test_minimum(2);
        let (rs_pk, rs_sk) = sign::gen_keypair();
        let (sign_pk, sign_sk) = sign::gen_keypair();
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let device = tokio::spawn(async move {
            let (socket, addr) = listener.accept().await.unwrap();
            let mut s = Stream::Tcp(FramedStream::from(socket, addr));
            let kem = hbb_common::hybrid::PrivateKey::generate().unwrap();
            let id_pk = IdPk {
                id: PEER_ID.to_owned(),
                pk: box_::gen_keypair().0.0.to_vec().into(),
                kx_version: KX_VERSION_LATEST,
                nd_kem_pk: kem.public_key().to_vec().into(),
                ..Default::default()
            };
            let signed = sign::sign(&id_pk.write_to_bytes().unwrap(), &sign_sk);
            let mut msg = Message::new();
            msg.set_signed_id(SignedId { id: signed.clone().into(), ..Default::default() });
            s.send(&msg).await.unwrap();
            let bytes = s.next_timeout(3000).await.unwrap().unwrap();
            let Some(message::Union::PublicKey(pk)) = Message::parse_from_bytes(&bytes).unwrap().union
            else {
                panic!("expected the controller's key");
            };
            assert!(pk.asymmetric_value.is_empty() && pk.symmetric_value.is_empty() && pk.kx_version == 0);
            let keys = kx2::respond(&kem, kx2::signed_bytes(&signed), &pk.nd_kem_ct).unwrap();
            s.set_session_keys(keys).unwrap();
            let got = s.next_timeout(3000).await.unwrap().unwrap();
            s.send(&test_delay(2)).await.unwrap();
            delay_in(&got)
        });
        let identity = sign::sign(
            &IdPk { id: PEER_ID.to_owned(), pk: sign_pk.0.to_vec().into(), ..Default::default() }
                .write_to_bytes()
                .unwrap(),
            &rs_sk,
        );
        let mut conn = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
        Client::secure_connection(PEER_ID, identity, &crate::encode64(rs_pk.0), &mut conn)
            .await
            .unwrap();
        conn.send(&test_delay(1)).await.unwrap();
        let back = conn.next_timeout(3000).await.unwrap().unwrap();
        assert_eq!((device.await.unwrap(), delay_in(&back)), (Some(1), Some(2)));
    }

    /// A device that signs a hybrid key nothing can be sealed to gets no
    /// answer, and no older version either.
    #[tokio::test]
    async fn an_unusable_hybrid_key_ends_the_connection() {
        let good = hbb_common::hybrid::PrivateKey::generate().unwrap().public_key().to_vec();
        let mut out_of_range = good.clone();
        out_of_range[..3].fill(0xff);
        let mut zeros = good.clone();
        zeros[1184..].fill(0);
        for (name, kem_pk) in [
            ("an ML-KEM coefficient out of range", out_of_range),
            ("an X25519 key of zeros", zeros),
            ("another length", good[1..].to_vec()),
        ] {
            let (rs_pk, rs_sk) = sign::gen_keypair();
            let (sign_pk, sign_sk) = sign::gen_keypair();
            let signed = |pk: Vec<u8>, kx_version: u32, kem_pk: Vec<u8>, key: &sign::SecretKey| {
                let id_pk = IdPk {
                    id: PEER_ID.to_owned(),
                    pk: pk.into(),
                    kx_version,
                    nd_kem_pk: kem_pk.into(),
                    ..Default::default()
                };
                sign::sign(&id_pk.write_to_bytes().unwrap(), key)
            };
            let identity = signed(sign_pk.0.to_vec(), 0, Vec::new(), &rs_sk);
            let offer = signed(box_::gen_keypair().0 .0.to_vec(), KX_VERSION_LATEST, kem_pk, &sign_sk);
            let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
            let host = listener.local_addr().unwrap().to_string();
            let device = tokio::spawn(async move {
                let (socket, addr) = listener.accept().await.unwrap();
                let mut s = FramedStream::from(socket, addr);
                let mut msg = Message::new();
                msg.set_signed_id(SignedId { id: offer.into(), ..Default::default() });
                s.send(&msg).await.unwrap();
                matches!(s.next().await, Some(Ok(_)))
            });
            let mut conn = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
            let result = Client::secure_connection(PEER_ID, identity, &crate::encode64(rs_pk.0), &mut conn).await;
            let err = result.unwrap_err().to_string();
            assert!(!check_if_retry("error", "Connection Error", &err, false), "{name} is tried again: {err}");
            assert!(!conn.is_secured(), "{name}");
            drop(conn);
            assert!(!device.await.unwrap(), "{name}: something went out");
        }
    }

    /// Direct access by IP address has no encryption. The person is
    /// asked at minimum 0, and a server that requires it leaves no choice.
    #[tokio::test]
    async fn a_minimum_above_0_starts_no_unencrypted_session() {
        for (minimum, starts) in [(0, true), (1, false), (2, false)] {
            let _min = crate::kx_minimum::test_minimum(minimum);
            let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
            let peer = listener.local_addr().unwrap().to_string();
            let ui = super::password_changed_tests::Boxes::default();
            ui.lc.write().unwrap().id = peer.clone();
            match Client::start(&peer, "", "", ConnType::DEFAULT_CONN, ui).await {
                Ok(((stream, ..), _)) => assert!(starts && !stream.is_secured(), "at {minimum}"),
                Err(err) => {
                    let err = err.to_string();
                    assert!(!starts && err == crate::kx_minimum::UNENCRYPTED_NOT_STARTED, "at {minimum}: {err}");
                }
            }
        }
    }

    // The server's minimum key exchange version (kx_minimum.rs), as controller
    #[tokio::test]
    async fn at_minimum_1_a_device_that_offers_only_version_0_gets_no_key() {
        let _min = crate::kx_minimum::test_minimum(1);
        let (rs_pk, rs_sk) = sign::gen_keypair();
        let (host, signed_id_pk, seen) = controlled_stub(0, Some(0), rs_sk).await;
        let mut conn = hbb_common::socket_client::connect_tcp(host, 3000)
            .await
            .unwrap();
        let err =
            Client::secure_connection(PEER_ID, signed_id_pk, &crate::encode64(rs_pk.0), &mut conn)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("key exchange version 0"), "{err}");
        assert!(!conn.is_secured());
        drop(conn);
        // The device never got a PublicKey
        assert!(seen.await.is_err());
    }

    #[tokio::test]
    async fn at_minimum_1_a_device_that_offers_version_1_connects() {
        let _min = crate::kx_minimum::test_minimum(1);
        let (seen, decrypted) = handshake(KX_VERSION_LATEST, None).await;
        assert_eq!(seen.picked, 1);
        assert!(seen.decrypted && decrypted);
    }

    #[tokio::test]
    async fn at_minimum_0_a_device_from_before_versions_still_connects() {
        let _min = crate::kx_minimum::test_minimum(0);
        let (seen, decrypted) = handshake(0, Some(0)).await;
        assert_eq!(seen.picked, 0);
        assert!(seen.decrypted && decrypted);
    }

    #[tokio::test]
    async fn a_pick_lowered_in_transit_decrypts_nothing() {
        // The controlled side runs 0 as a controller without versions would make it, so a
        // lowered pick shows as keys that disagree, never as a session at version 0.
        let (seen, decrypted) = handshake(KX_VERSION_LATEST, Some(0)).await;
        assert_eq!(seen.picked, 1);
        assert!(!seen.decrypted && !decrypted);
    }
}
