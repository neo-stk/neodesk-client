use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock, Weak},
    time::Duration,
};

use bytes::Bytes;

pub use connection::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::config::Config2;
use hbb_common::tcp::{self, new_listener};
use hbb_common::{
    hybrid, kx2,
    allow_err,
    anyhow::Context,
    bail,
    config::{keys::OPTION_2FA, Config, CONNECT_TIMEOUT, RELAY_PORT},
    log,
    message_proto::*,
    protobuf::{Enum, Message as _},
    rendezvous_proto::*,
    socket_client,
    sodiumoxide::crypto::{box_, sign},
    timeout, tokio,
    websocket::{check_ws, is_ws_endpoint},
    ResultType, Stream,
};
use scrap::camera;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use service::ServiceTmpl;
use service::{EmptyExtraFieldService, GenericService, Service, Subscriber};
use video_service::VideoSource;

use crate::ipc::Data;

pub mod audio_service;
#[cfg(target_os = "windows")]
pub mod terminal_helper;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod terminal_service;
// NeoDesk Headless: file sessions as the shell account (A283)
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod file_helper;
cfg_if::cfg_if! {
if #[cfg(not(target_os = "ios"))] {
mod clipboard_service;
#[cfg(target_os = "android")]
pub use clipboard_service::is_clipboard_service_ok;
#[cfg(target_os = "linux")]
pub(crate) mod wayland;
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) mod drm_capturer;
#[cfg(target_os = "linux")]
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod rdp_input;
#[cfg(target_os = "linux")]
pub mod dbus;
#[cfg(not(target_os = "android"))]
pub mod input_service;
} else {
mod clipboard_service {
pub const NAME: &'static str = "";
}
}
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod input_service {
    pub const NAME_CURSOR: &'static str = "";
    pub const NAME_POS: &'static str = "";
    pub const NAME_WINDOW_FOCUS: &'static str = "";
}

pub(crate) mod audit_outbox;
pub(crate) mod kept_records;
mod connection;
pub(crate) mod port_forward_mux;
mod idle_tracker;
pub(crate) mod ip_lists;
mod login_failure_check;
mod close_wait;
mod permission_switch;
mod login_turns;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[cfg_attr(not(feature = "flutter"), allow(dead_code))]
pub(crate) mod switch_sides;
#[cfg(target_os = "linux")]
pub(crate) mod terminal_desktop;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) mod nd_signin;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) mod nd_signin_host;
pub mod display_service;
#[cfg(windows)]
pub mod portable_service;
mod service;
mod video_qos;
pub mod video_service;

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub mod printer_service;

pub type Childs = Arc<Mutex<Vec<std::process::Child>>>;
type ConnMap = HashMap<i32, ConnInner>;

#[derive(Clone, Default)]
pub struct ConnectionMeta {
    pub control_permissions: Option<ControlPermissions>,
    pub controlled_context: Option<ControlledContext>,
    /// The relay session's UUID (RequestRelay.uuid) of a relayed
    /// connection; a saved sign-in names it (L469)
    pub relay_uuid: Option<String>,
    /// The servers the connection came through, for the device audit
    /// file; None for one straight to the device's own port
    pub audit_via: Option<hbb_common::audit::Via>,
    /// The connection came over KCP (rendezvous_mediator.rs): its last
    /// message needs a moment before the transport goes (server/close_wait.rs)
    pub is_kcp: bool,
    /// The bytes the device signed in the identity handshake (SignedId.id)
    /// of this session, new every session; the trusted-device v2 proof signs
    /// them, so a login can't carry to another session. Empty for an
    /// unencrypted connection.
    pub nd_signed_id: Vec<u8>,
    /// The caller's handshake reply (its PublicKey message) of this session,
    /// signed too, so the caller's part of the handshake is bound. Empty for
    /// an unencrypted connection.
    pub nd_caller_handshake: Vec<u8>,
    /// The caller's login tries take turns with those of others
    /// (server/login_turns.rs)
    pub nd_takes_turns: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const CONFIG_SYNC_INTERVAL_SECS: f32 = 0.3;
#[cfg(any(target_os = "macos", target_os = "linux"))]
// Include the legacy profile handover and a retry before the service
// restarts a session host that could not obtain the device identity.
const CONFIG_SYNC_INITIAL_WAIT_SECS: u64 = 8;

lazy_static::lazy_static! {
    pub static ref CHILD_PROCESS: Childs = Default::default();
    // A client server used to provide local services(audio, video, clipboard, etc.)
    // for all initiative connections.
    //
    // [Note]
    // ugly
    // Now we use this [`CLIENT_SERVER`] to do following operations:
    // - record local audio, and send to remote
    pub static ref CLIENT_SERVER: ServerPtr = new();
}

pub struct Server {
    connections: ConnMap,
    services: HashMap<String, Box<dyn Service>>,
    id_count: i32,
}

pub type ServerPtr = Arc<RwLock<Server>>;
pub type ServerPtrWeak = Weak<RwLock<Server>>;

/// This `--server` serves a Wayland login screen over DRM. There is no X server to reach, so the
/// file clipboard, which needs one, fails and restarts about every second for the whole session.
#[cfg(feature = "unix-file-copy-paste")]
fn serves_wayland_login_screen() -> bool {
    #[cfg(all(target_os = "linux", feature = "drm"))]
    {
        crate::platform::linux::drm_capture_enabled()
            && crate::platform::linux::is_login_screen_wayland_cached()
    }
    #[cfg(not(all(target_os = "linux", feature = "drm")))]
    {
        false
    }
}

pub fn new() -> ServerPtr {
    let mut server = Server {
        connections: HashMap::new(),
        services: HashMap::new(),
        id_count: hbb_common::rand::random::<i32>() % 1000 + 1000, // ensure positive
    };
    server.add_service(Box::new(audio_service::new()));
    #[cfg(not(target_os = "ios"))]
    {
        server.add_service(Box::new(display_service::new()));
        server.add_service(Box::new(clipboard_service::new(
            clipboard_service::NAME.to_owned(),
        )));
        #[cfg(feature = "unix-file-copy-paste")]
        if !serves_wayland_login_screen() {
            server.add_service(Box::new(clipboard_service::new(
                clipboard_service::FILE_NAME.to_owned(),
            )));
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if !display_service::capture_cursor_embedded() {
            server.add_service(Box::new(input_service::new_cursor()));
            server.add_service(Box::new(input_service::new_pos()));
            #[cfg(target_os = "linux")]
            if scrap::is_x11() {
                // wayland does not support multiple displays currently
                server.add_service(Box::new(input_service::new_window_focus()));
            }
            #[cfg(not(target_os = "linux"))]
            server.add_service(Box::new(input_service::new_window_focus()));
        }
    }
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    printer_service::start();
    // Terminal service is created per connection, not globally
    Arc::new(RwLock::new(server))
}

async fn accept_connection_(
    server: ServerPtr,
    socket: Stream,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
) -> ResultType<()> {
    let local_addr = socket.local_addr();
    drop(socket);
    // even we drop socket, below still may fail if not use reuse_addr,
    // there is TIME_WAIT before socket really released, so sometimes we
    // see "Only one usage of each socket address is normally permitted" on windows sometimes,
    let listener = new_listener(local_addr, true).await?;
    log::info!("Server listening on: {}", &listener.local_addr()?);
    if let Ok((stream, addr)) = timeout(CONNECT_TIMEOUT, listener.accept()).await? {
        // The peer is in: the place goes back before the session runs, as every punch's does.
        drop(slot);
        stream.set_nodelay(true).ok();
        let stream_addr = stream.local_addr()?;
        create_tcp_connection(
            server,
            Stream::from(stream, stream_addr),
            addr,
            secure,
            meta,
        )
        .await?;
    }
    Ok(())
}

pub async fn create_tcp_connection(
    server: ServerPtr,
    stream: Stream,
    addr: SocketAddr,
    secure: bool,
    mut meta: ConnectionMeta,
) -> ResultType<()> {
    let mut stream = stream;
    // The address the connection layer keys on, whitelist and admission alike.
    let addr = hbb_common::try_into_v4(addr);
    let id = server.write().unwrap().get_new_id();
    // Admitted before the identity handshake, so a peer that stalls in it, or after it without
    // logging in, holds its place the whole time; an address over its share is turned away.
    let admitted = if meta.nd_takes_turns {
        admit_in_turn(id, addr.ip())
    } else {
        admit_unauthorized(id, addr.ip())
    };
    let Some(unauthorized) = admitted else {
        bail!("too many unauthenticated connections from {}", addr.ip());
    };
    // Before the handshake, so its read is bounded too; lifted again at authorization.
    stream.set_max_packet_length(MAX_UNAUTHORIZED_MESSAGE);
    let (nd_signed_id, nd_caller_handshake) = tokio::select! {
        handshake = identity_handshake(&mut stream, secure) => handshake?,
        _ = unauthorized.evicted() => {
            bail!("evicted to make room for a newer unauthenticated connection");
        }
    };
    meta.nd_signed_id = nd_signed_id;
    meta.nd_caller_handshake = nd_caller_handshake;
    // The Companion, a Get help session and an installed app take encrypted
    // connections only: someone on the way could strip the encryption and
    // read the login and the session (neodeskapp/neodesk#786)
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::refuses_unencrypted(stream.is_secured()) {
        log::warn!(
            "Refused an unencrypted connection from {}: the Companion, a Get help session and an installed app take encrypted connections only",
            addr
        );
        tell_refused(
            &mut stream,
            crate::kx_minimum::UNENCRYPTED_REFUSED_REASON.to_owned(),
        )
        .await;
        bail!("unencrypted connection refused");
    }
    // Every other app follows the server's minimum (kx_minimum.rs): no
    // encryption is less than version 1
    refuse_unencrypted(&mut stream).await?;

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        if let Ok(task) = Command::new("/usr/bin/caffeinate")
            .arg("-u")
            .arg("-t 5")
            .spawn()
        {
            super::CHILD_PROCESS.lock().unwrap().push(task);
        }
        log::info!("wake up macos");
    }
    Connection::start(
        addr,
        stream,
        id,
        Arc::downgrade(&server),
        meta,
        unauthorized,
    )
    .await;
    Ok(())
}

/// Ends the connection when the controller's key exchange `version` is below
/// the server's minimum (kx_minimum.rs), and tells the controller why.
async fn refuse_below_minimum(stream: &mut Stream, version: u32) -> ResultType<()> {
    if let Some(refusal) = crate::kx_minimum::refusal(version) {
        log::warn!("Refused the controller: {refusal}");
        let told = crate::kx_minimum::controller_told(version, crate::kx_minimum::minimum());
        tell_refused(stream, told).await;
        bail!(refusal);
    }
    Ok(())
}

/// Ends an unencrypted connection when the server's minimum is above 0. The
/// controller's app may be the newest: it is the way it came that has no
/// encryption.
async fn refuse_unencrypted(stream: &mut Stream) -> ResultType<()> {
    if !stream.is_secured() && crate::kx_minimum::requires_encryption() {
        log::warn!("Refused an unencrypted connection: the server requires encryption");
        tell_refused(stream, crate::kx_minimum::UNENCRYPTED_REFUSED_REASON.to_owned()).await;
        bail!("unencrypted connection refused");
    }
    Ok(())
}

/// Tells the controller why its connection ends, so it shows a reason instead
/// of a reset connection. On a stream without a key the close reason goes out
/// in the clear, as everything else on it would have.
async fn tell_refused(stream: &mut Stream, reason: String) {
    let mut misc = Misc::new();
    misc.set_close_reason(reason);
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    allow_err!(timeout(CONNECT_TIMEOUT, stream.send(&msg_out)).await);
}

/// Our signed identity goes out and, when `secure`, the controller's reply keys `stream`.
/// Separate so it can be raced against the connection's eviction.
async fn identity_handshake(stream: &mut Stream, secure: bool) -> ResultType<(Vec<u8>, Vec<u8>)> {
    let (sk, pk) = Config::get_key_pair();
    let mut nd_signed_id = Vec::new();
    let mut nd_caller_handshake = Vec::new();
    if secure && pk.len() == sign::PUBLICKEYBYTES && sk.len() == sign::SECRETKEYBYTES {
        let mut sk_ = [0u8; sign::SECRETKEYBYTES];
        sk_[..].copy_from_slice(&sk);
        let sk = sign::SecretKey(sk_);
        let mut msg_out = Message::new();
        let (our_pk_b, our_sk_b) = box_::gen_keypair();
        // The newest key exchange version we speak, inside the signature so nothing in transit
        // can lower it; a controller from before versions ignores it and picks nothing, i.e. 0.
        let advertised = tcp::KX_VERSION_LATEST;
        // Version 2 is offered by a key of its own (hbb_common's kx2.rs)
        let kem = hybrid::PrivateKey::generate()?;
        let signed_id = sign::sign(
            &IdPk {
                id: Config::get_id(),
                pk: Bytes::from(our_pk_b.0.to_vec()),
                kx_version: advertised,
                nd_kem_pk: Bytes::from(kem.public_key().to_vec()),
                ..Default::default()
            }
            .write_to_bytes()?,
            &sk,
        );
        msg_out.set_signed_id(SignedId {
            id: signed_id.clone().into(),
            ..Default::default()
        });
        nd_signed_id = signed_id.clone();
        timeout(CONNECT_TIMEOUT, stream.send(&msg_out)).await??;
        match timeout(CONNECT_TIMEOUT, stream.next()).await? {
            Some(res) => {
                let bytes = res?;
                nd_caller_handshake = bytes.to_vec();
                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::PublicKey(pk)) = msg_in.union {
                        if !pk.nd_kem_ct.is_empty() {
                            if !pk.asymmetric_value.is_empty()
                                || !pk.symmetric_value.is_empty()
                                || pk.kx_version != 0
                            {
                                bail!("Handshake failed: the controller sent two kinds of key");
                            }
                            stream.set_session_keys(kx2::respond(
                                &kem,
                                kx2::signed_bytes(&signed_id),
                                &pk.nd_kem_ct,
                            )?)?;
                            log::info!(
                                "Controller connection secured with key exchange version {}",
                                kx2::VERSION
                            );
                            refuse_below_minimum(stream, kx2::VERSION).await?;
                        } else if pk.asymmetric_value.len() == box_::PUBLICKEYBYTES {
                            let key = tcp::Encrypt::decode(
                                &pk.symmetric_value,
                                &pk.asymmetric_value,
                                &our_sk_b,
                            )?;
                            if pk.kx_version > advertised {
                                bail!(
                                    "Handshake failed: key exchange version {} not offered, {} was",
                                    pk.kx_version,
                                    advertised
                                );
                            }
                            stream.set_negotiated_key(
                                key,
                                false,
                                &tcp::KxTranscript {
                                    initiator_pk: &pk.asymmetric_value,
                                    responder_pk: &our_pk_b.0,
                                    advertised,
                                    picked: pk.kx_version,
                                },
                            )?;
                            log::info!(
                                "Controller connection secured with key exchange version {}",
                                pk.kx_version
                            );
                            // The server's minimum (kx_minimum.rs): the
                            // controller hears why, under the key it picked
                            refuse_below_minimum(stream, pk.kx_version).await?;
                        } else if pk.asymmetric_value.is_empty()
                            && pk.symmetric_value.is_empty()
                            && pk.kx_version == 0
                        {
                            Config::set_key_confirmed(false);
                            log::info!("Force to update pk");
                        } else {
                            bail!("Handshake failed: invalid public sign key length from peer");
                        }
                    } else {
                        log::error!("Handshake failed: invalid message type");
                    }
                } else {
                    bail!("Handshake failed: invalid message format");
                }
            }
            None => {
                bail!("Failed to receive public key");
            }
        }
    }

    // Only a session that ended up encrypted has real handshake parts. An
    // answer that did not secure the stream (a force-update, an unexpected
    // message, an empty key) must leave them empty, so a trusted-device proof
    // needs a real encrypted session (neodeskapp/neodesk#1298).
    if !stream.is_secured() {
        return Ok((Vec::new(), Vec::new()));
    }
    Ok((nd_signed_id, nd_caller_handshake))
}

pub(crate) async fn accept_connection(
    server: ServerPtr,
    socket: Stream,
    peer_addr: SocketAddr,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
) {
    if let Err(err) = accept_connection_(server, socket, secure, meta, slot).await {
        log::warn!("Failed to accept connection from {}: {}", peer_addr, err);
    }
}

#[cfg(test)]
pub fn new_for_test() -> ServerPtr {
    new()
}

pub async fn create_relay_connection(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    meta: ConnectionMeta,
) {
    if let Err(err) = create_relay_connection_(
        server,
        relay_server,
        uuid.clone(),
        peer_addr,
        secure,
        ipv4,
        meta,
    )
    .await
    {
        log::error!(
            "Failed to create relay connection for {} with uuid {}: {}",
            peer_addr,
            uuid,
            err
        );
    }
}

async fn create_relay_connection_(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    meta: ConnectionMeta,
) -> ResultType<()> {
    let audit_relay = relay_server.clone();
    // The proxy's address family does not constrain the relay target.
    let relay_server = crate::check_port(relay_server, RELAY_PORT);
    let use_ws_proxy = Config::is_proxy() && is_ws_endpoint(&check_ws(&relay_server));
    let mut stream = socket_client::connect_tcp(
        socket_client::ipv4_to_ipv6(relay_server, ipv4 || use_ws_proxy),
        CONNECT_TIMEOUT,
    )
    .await?;
    let mut msg_out = RendezvousMessage::new();
    let licence_key = crate::get_key(true).await;
    msg_out.set_request_relay(RequestRelay {
        licence_key,
        uuid: uuid.clone(),
        ..Default::default()
    });
    stream.send(&msg_out).await?;
    let audit_via = Some(hbb_common::audit::Via {
        route: hbb_common::audit::Route::Relay,
        rendezvous: meta
            .audit_via
            .as_ref()
            .map(|v| v.rendezvous.clone())
            .unwrap_or_default(),
        relay: audit_relay,
    });
    let meta = ConnectionMeta {
        relay_uuid: Some(uuid),
        audit_via,
        ..meta
    };
    create_tcp_connection(server, stream, peer_addr, secure, meta).await?;
    Ok(())
}

impl Server {
    fn is_video_service_name(name: &str) -> bool {
        name.starts_with(VideoSource::Monitor.service_name_prefix())
            || name.starts_with(VideoSource::Camera.service_name_prefix())
    }

    pub fn try_add_primary_camera_service(&mut self) {
        if !camera::primary_camera_exists() {
            return;
        }
        let primary_camera_name =
            video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
        if !self.contains(&primary_camera_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Camera,
                camera::PRIMARY_CAMERA_IDX,
            )));
        }
    }

    pub fn try_add_monitor_service(&mut self, display_idx: usize) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        if !self.contains(&monitor_service_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Monitor,
                display_idx,
            )));
        }
    }

    pub fn add_camera_connection(&mut self, conn: ConnInner) {
        if camera::primary_camera_exists() {
            let primary_camera_name =
                video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
            if let Some(s) = self.services.get(&primary_camera_name) {
                s.on_subscribe(conn.clone());
            }
        }
        self.connections.insert(conn.id(), conn);
    }

    pub fn add_monitor_connection(
        &mut self,
        conn: ConnInner,
        noperms: &Vec<&'static str>,
        display_idx: usize,
    ) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        for s in self.services.values() {
            let name = s.name();
            if Self::is_video_service_name(&name) && name != monitor_service_name {
                continue;
            }
            if !noperms.contains(&(&name as _)) {
                s.on_subscribe(conn.clone());
            }
        }
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
        self.connections.insert(conn.id(), conn);
    }

    pub fn remove_connection(&mut self, conn: &ConnInner) {
        for s in self.services.values() {
            s.on_unsubscribe(conn.id());
        }
        self.connections.remove(&conn.id());
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
    }

    pub fn close_connections(&mut self) {
        let conn_inners: Vec<_> = self.connections.values_mut().collect();
        for c in conn_inners {
            let mut misc = Misc::new();
            misc.set_stop_service(true);
            let mut msg = Message::new();
            msg.set_misc(misc);
            c.send(Arc::new(msg));
        }
    }

    fn add_service(&mut self, service: Box<dyn Service>) {
        let name = service.name();
        self.services.insert(name, service);
    }

    pub fn contains(&self, name: &str) -> bool {
        self.services.contains_key(name)
    }

    pub fn subscribe(&mut self, name: &str, conn: ConnInner, sub: bool) {
        if let Some(s) = self.services.get(name) {
            if s.is_subed(conn.id()) == sub {
                return;
            }
            if sub {
                s.on_subscribe(conn.clone());
            } else {
                s.on_unsubscribe(conn.id());
            }
            #[cfg(target_os = "macos")]
            self.update_enable_retina();
        }
    }

    // get a new unique id
    pub fn get_new_id(&mut self) -> i32 {
        self.id_count += 1;
        self.id_count
    }

    pub fn set_video_service_opt(
        &self,
        display: Option<(VideoSource, usize)>,
        opt: &str,
        value: &str,
    ) {
        for (k, v) in self.services.iter() {
            if let Some((source, display)) = display {
                if k != &video_service::get_service_name(source, display) {
                    continue;
                }
            }

            if Self::is_video_service_name(k) {
                v.set_option(opt, value);
            }
        }
    }

    fn get_subbed_displays_count(&self, conn_id: i32) -> usize {
        self.services
            .keys()
            .filter(|k| {
                Self::is_video_service_name(k)
                    && self
                        .services
                        .get(*k)
                        .map(|s| s.is_subed(conn_id))
                        .unwrap_or(false)
            })
            .count()
    }

    fn capture_displays(
        &mut self,
        conn: ConnInner,
        source: VideoSource,
        displays: &[usize],
        include: bool,
        exclude: bool,
    ) {
        let displays = displays
            .iter()
            .map(|d| video_service::get_service_name(source, *d))
            .collect::<Vec<_>>();
        let keys = self.services.keys().cloned().collect::<Vec<_>>();
        for name in keys.iter() {
            if Self::is_video_service_name(&name) {
                if displays.contains(&name) {
                    if include {
                        self.subscribe(&name, conn.clone(), true);
                    }
                } else {
                    if exclude {
                        self.subscribe(&name, conn.clone(), false);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn update_enable_retina(&self) {
        let mut video_service_count = 0;
        for (name, service) in self.services.iter() {
            if Self::is_video_service_name(&name) && service.ok() {
                video_service_count += 1;
            }
        }
        *scrap::quartz::ENABLE_RETINA.lock().unwrap() = video_service_count < 2;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for s in self.services.values() {
            s.join();
        }
        #[cfg(target_os = "linux")]
        wayland::clear();
    }
}

pub fn check_zombie() {
    std::thread::spawn(|| loop {
        let mut lock = CHILD_PROCESS.lock().unwrap();
        let mut i = 0;
        while i != lock.len() {
            let c = &mut (*lock)[i];
            if let Ok(Some(_)) = c.try_wait() {
                lock.remove(i);
            } else {
                i += 1;
            }
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(100));
    });
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[tokio::main]
pub async fn start_server(_is_server: bool) {
    crate::RendezvousMediator::start_all().await;
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
/// * `no_server` - If `is_server` is false, whether to start a server if not found.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main]
pub async fn start_server(is_server: bool, no_server: bool) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "linux")]
        {
            log::info!("DISPLAY={:?}", std::env::var("DISPLAY"));
            log::info!("XAUTHORITY={:?}", std::env::var("XAUTHORITY"));
        }
        #[cfg(windows)]
        hbb_common::platform::windows::start_cpu_performance_monitor();
    });

    if is_server {
        crate::common::set_server_running(true);
        // The settings watcher of the device audit file, where this
        // process holds the settings (Windows, NeoDesk Headless)
        crate::device_audit::start(false);
        std::thread::spawn(move || {
            if let Err(err) = crate::ipc::start("") {
                log::error!("Failed to start ipc: {}", err);
                // The window of an installed Windows client never runs the
                // server, so it is not what holds the pipe: it stays open,
                // and the service starts this process again (L485)
                #[cfg(windows)]
                let take_over = crate::is_server() && !crate::platform::is_installed();
                #[cfg(not(windows))]
                let take_over = crate::is_server();
                if take_over {
                    log::error!("ipc is occupied by another process, try kill it");
                    std::thread::spawn(stop_main_window_process).join().ok();
                }
                std::process::exit(-1);
            }
        });
        // Warm the DRM availability cache before any client connects, so the first connection does
        // not race a cold `_drm` probe and ship an empty display list ("No displays" + retry).
        // X11 is skipped -- probing there makes the root service open DRM readers for a path this
        // session can never take -- but that decision belongs to `warm_availability`, which already
        // makes it, and NOT to this call site. Deciding it here is the same one-shot-at-startup
        // mistake the pre-warm had: `is_x11()` answers "x11" whenever loginctl cannot yet name the
        // seat0 session, which during a boot is exactly when this runs, and nothing revisits it --
        // so a Wayland host that came up slowly skipped the warm for the life of the process and
        // got back the cold-probe "No displays" symptom the warm exists to remove.
        #[cfg(all(target_os = "linux", feature = "drm"))]
        if let Err(err) = std::thread::Builder::new()
            .name("drm-warm".into())
            .spawn(drm_capturer::warm_availability)
        {
            // Same reason as the root service's startup threads: `thread::spawn` panics on EAGAIN
            // and that would abort `start_server`. Skipping the warm costs the first session the
            // cold probe, which is what happened before the warm existed.
            log::warn!("drm: could not spawn the availability warm ({err}); skipping it");
        }
        input_service::fix_key_down_timeout_loop();
        #[cfg(target_os = "linux")]
        if input_service::wayland_use_uinput() {
            allow_err!(input_service::setup_uinput(0, 1920, 0, 1080).await);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        wait_initial_config_sync().await;
        audit_outbox::start();
        #[cfg(target_os = "windows")]
        crate::platform::try_kill_broker();
        #[cfg(feature = "hwcodec")]
        scrap::hwcodec::start_check_process();
        crate::RendezvousMediator::start_all().await;
    } else {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                if conn.send(&Data::SyncConfig(None)).await.is_ok() {
                    if let Ok(Some(data)) = conn.next_timeout(1000).await {
                        match data {
                            // The answer carries none of the device's secrets;
                            // this process keeps its own where it has them (L442)
                            Data::SyncConfig(Some(configs)) => {
                                let (config, config2) = *configs;
                                if Config::set_from_other_process(config) {
                                    log::info!("config synced");
                                }
                                if Config2::set_from_other_process(config2) {
                                    log::info!("config2 synced");
                                }
                            }
                            _ => {}
                        }
                    }
                }
                // The window of an installed client takes the device's
                // secrets out of its profile once the service holds them (L442)
                #[cfg(windows)]
                crate::ipc::settle_device_secrets(&mut conn).await;
                #[cfg(feature = "hwcodec")]
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                crate::ipc::client_get_hwcodec_config_thread(0);
            }
            Err(err) => {
                log::info!("server not started: {err:?}, no_server: {no_server}");
                // Without the device's secrets (the window of an installed
                // client) this process waits for the service instead of
                // running the server itself (L442)
                if no_server || !Config::holds_secrets() {
                    hbb_common::sleep(1.0).await;
                    std::thread::spawn(|| start_server(false, true));
                } else {
                    log::info!("try start server");
                    std::thread::spawn(|| start_server(true, false));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_ipc_url_server() {
    log::debug!("Start an ipc server for listening to url schemes");
    match crate::ipc::new_listener("_url").await {
        Ok(mut incoming) => {
            while let Some(Ok(conn)) = incoming.next().await {
                let mut conn = crate::ipc::Connection::new(conn);
                if !crate::ipc::authorize_account_ipc_connection(&conn, "_url") {
                    continue;
                }
                match conn.next_timeout(1000).await {
                    Ok(Some(data)) => match data {
                        #[cfg(feature = "flutter")]
                        Data::UrlLink(url) => {
                            // The sender waits for this (send_url_scheme)
                            conn.send(&Data::UrlLink(String::new())).await.ok();
                            let mut m = HashMap::new();
                            m.insert("name", "on_url_scheme_received");
                            m.insert("url", url.as_str());
                            let event = serde_json::to_string(&m).unwrap_or("".to_owned());
                            match crate::flutter::push_global_event(
                                crate::flutter::APP_TYPE_MAIN,
                                event,
                            ) {
                                None => log::warn!("No main window app found!"),
                                Some(..) => {}
                            }
                        }
                        _ => {
                            log::warn!("An unexpected data was sent to the ipc url server.")
                        }
                    },
                    Err(err) => {
                        log::error!("{}", err);
                    }
                    _ => {}
                }
            }
        }
        Err(err) => {
            log::error!("{}", err);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn wait_initial_config_sync() {
    if crate::platform::is_root() {
        return;
    }

    // Non-server process should not block startup, but still keeps background sync/watch alive.
    if !crate::is_server() {
        tokio::spawn(async move {
            sync_and_watch_config_dir(None).await;
        });
        return;
    }

    let (sync_done_tx, mut sync_done_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        sync_and_watch_config_dir(Some(sync_done_tx)).await;
    });

    // Server process waits up to N seconds for initial root->local sync to reduce stale-start window.
    tokio::select! {
        _ = &mut sync_done_rx => {
        }
        _ = tokio::time::sleep(Duration::from_secs(CONFIG_SYNC_INITIAL_WAIT_SECS)) => {
            log::warn!(
                "timed out waiting {}s for initial config sync, continue startup and keep syncing in background",
                CONFIG_SYNC_INITIAL_WAIT_SECS
            );
        }
    }
    if Config::secrets_in_memory() && Config::get_key_pair().0.is_empty() {
        log::error!("The session host is waiting for its device key from the root service");
        std::process::exit(1);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn sync_and_watch_config_dir(sync_done_tx: Option<tokio::sync::oneshot::Sender<()>>) {
    let mut sync_done_tx = sync_done_tx;
    let private = Config::secrets_in_memory();
    let tries = if private { 30 } else { 3 };
    for _ in 0..tries {
        if let Ok(mut conn) = crate::ipc::connect_service(1000).await {
            let (mut password_left, mut two_factor_left) = (false, false);
            if private {
                if let Some(secrets) = Config::secrets_in_files() {
                    // A profile that still holds the device's key hands its
                    // ID and settings over first: a root service without a
                    // config of its own takes them with the key, so the
                    // config it answers with below keeps the server the
                    // computer belongs to (neodeskapp/neodesk#642)
                    if secrets.key_pair.is_some() {
                        let settings = Data::HandOverSecrets(crate::ipc::HandOver::Settings(
                            Box::new((Config::get(), Config2::get())),
                        ));
                        if conn.send(&settings).await.is_err() {
                            hbb_common::sleep(CONFIG_SYNC_INTERVAL_SECS).await;
                            continue;
                        }
                    }
                    let password = secrets.permanent_password.is_some();
                    let two_factor = secrets.options.contains_key(OPTION_2FA);
                    let handover =
                        Data::HandOverSecrets(crate::ipc::HandOver::Secrets(Box::new(secrets)));
                    let held = match conn.send(&handover).await {
                        Ok(()) => conn.next_timeout(2000).await,
                        Err(err) => Err(err),
                    };
                    let Ok(Some(Data::HandOverSecrets(crate::ipc::HandOver::Held(key)))) = held
                    else {
                        hbb_common::sleep(CONFIG_SYNC_INTERVAL_SECS).await;
                        continue;
                    };
                    password_left = password && key.is_empty();
                    two_factor_left = two_factor && key.is_empty();
                }
            }
            let request = if private {
                Data::SyncServiceConfig(None)
            } else {
                Data::SyncConfig(None)
            };
            if conn.send(&request).await.is_ok() {
                let ready = match conn.next_timeout(1000).await {
                    Ok(Some(Data::SyncServiceConfig(Some(configs)))) if private => {
                        let (config, config2) = *configs;
                        let _restart = crate::ipc::CheckIfRestart::new();
                        if Config::set_service_config(config, config2) {
                            Config::remove_secrets_from_files();
                            note_secrets_left(password_left, two_factor_left);
                            true
                        } else {
                            false
                        }
                    }
                    Ok(Some(Data::SyncConfig(Some(configs)))) if !private => {
                        let (config, config2) = *configs;
                        Config::set_from_other_process(config);
                        Config2::set_from_other_process(config2);
                        true
                    }
                    _ => false,
                };
                if ready {
                    if let Some(tx) = sync_done_tx.take() {
                        let _ = tx.send(());
                    }
                    if !private {
                        // Only the session host writes desktop changes to root.
                        return;
                    }
                    watch_session_config(conn).await;
                    return;
                }
            }
        }
        hbb_common::sleep(CONFIG_SYNC_INTERVAL_SECS).await;
    }
    if let Some(tx) = sync_done_tx.take() {
        let _ = tx.send(());
    }
    log::warn!("Could not sync config with the root service");
}

/// The person's local option that has the home page ask for what the root
/// service left of this profile: "show" for the permanent password, "show-2fa"
/// for the password and two-factor authentication, then "closed" for good
/// (desktop_home_page.dart).
#[cfg(any(target_os = "macos", target_os = "linux"))]
const PASSWORD_NOTICE: &str = "nd-password-notice";

/// The root service left the permanent password or the 2FA secret of this
/// profile, whose copies are gone now. Says so once, where the computer has
/// none.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn note_secrets_left(password: bool, two_factor: bool) {
    use hbb_common::config::LocalConfig;
    let password = password
        && !Config::has_permanent_password()
        && !Config::is_disable_change_permanent_password();
    let two_factor = two_factor && Config::get_option(OPTION_2FA).is_empty();
    let notice = match (password, two_factor) {
        (_, true) => "show-2fa",
        (true, false) => "show",
        (false, false) => return,
    };
    if LocalConfig::get_option_from_file(PASSWORD_NOTICE).is_empty() {
        LocalConfig::set_option(PASSWORD_NOTICE.to_owned(), notice.to_owned());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn watch_session_config(
    mut conn: crate::ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>,
) {
    let mut current = (Config::get(), Config2::get());
    loop {
        hbb_common::sleep(CONFIG_SYNC_INTERVAL_SECS).await;
        let next = (Config::get(), Config2::get());
        if next == current {
            continue;
        }
        // Keep retrying this change after a service restart. The session
        // host already has its key, so a temporary disconnect does not
        // reset the device or overwrite the change from an older snapshot.
        let request = Data::SyncConfig(Some(Box::new(next.clone())));
        loop {
            if conn.send(&request).await.is_ok()
                && matches!(
                    conn.next_timeout(1000).await,
                    Ok(Some(Data::SyncConfig(None)))
                )
            {
                current = next;
                break;
            }
            hbb_common::sleep(CONFIG_SYNC_INTERVAL_SECS).await;
            if let Ok(new) = crate::ipc::connect_service(1000).await {
                conn = new;
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn stop_main_window_process() {
    // this may also kill another --server process,
    // but --server usually can be auto restarted by --service, so it is ok
    if let Ok(mut conn) = crate::ipc::connect(1000, "").await {
        conn.send(&crate::ipc::Data::Close).await.ok();
    }
    #[cfg(windows)]
    {
        // in case above failure, e.g. zombie process
        if let Err(e) = crate::platform::try_kill_rustdesk_main_window_process() {
            log::error!("kill failed: {}", e);
        }
    }
}

/// The server's minimum key exchange version on the controlled side
/// (kx_minimum.rs): a controller that picks an older version is refused and
/// hears why, under the key it picked; at minimum 0 nothing changes.
#[cfg(test)]
mod kx_minimum_tests {
    use super::*;
    // The handshakes read the device key
    use crate::ipc::device_key_tests::lock;
    use hbb_common::{
        sodiumoxide::crypto::sign,
        tcp::{FramedStream, KxTranscript},
    };

    /// Runs `identity_handshake` against a controller stand-in that picks
    /// `picked`; returns the handshake's result and the close reason the
    /// controller read after it, if any.
    async fn controller_picks(picked: u32) -> (ResultType<()>, Option<String>) {
        let _key = lock();
        let listener = new_listener("127.0.0.1:0", false).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let controller = tokio::spawn(async move {
            let mut c = hbb_common::socket_client::connect_tcp(addr.to_string(), 3000)
                .await
                .unwrap();
            let bytes = c.next().await.unwrap().unwrap();
            let Some(message::Union::SignedId(si)) =
                Message::parse_from_bytes(&bytes).unwrap().union
            else {
                panic!("expected the device's signed identity");
            };
            // The stand-in reads the identity without checking its signature
            let id_pk = IdPk::parse_from_bytes(&si.id[sign::SIGNATUREBYTES..]).unwrap();
            let their: [u8; 32] = id_pk.pk[..].try_into().unwrap();
            let (asymmetric_value, symmetric_value, key) =
                crate::common::create_symmetric_key_msg(their);
            let mut msg = Message::new();
            msg.set_public_key(PublicKey {
                asymmetric_value: asymmetric_value.clone(),
                symmetric_value,
                kx_version: picked,
                ..Default::default()
            });
            c.send(&msg).await.unwrap();
            c.set_negotiated_key(
                key,
                true,
                &KxTranscript {
                    initiator_pk: &asymmetric_value,
                    responder_pk: &their,
                    advertised: id_pk.kx_version,
                    picked,
                },
            )
            .unwrap();
            match timeout(2000, c.next()).await {
                Ok(Some(Ok(b))) => match Message::parse_from_bytes(&b).ok().and_then(|m| m.union) {
                    Some(message::Union::Misc(misc)) => Some(misc.close_reason().to_owned()),
                    _ => None,
                },
                _ => None,
            }
        });
        let (socket, peer) = listener.accept().await.unwrap();
        let mut stream = Stream::Tcp(FramedStream::from(socket, peer));
        let result = identity_handshake(&mut stream, true).await.map(|_| ());
        drop(stream);
        (result, controller.await.unwrap())
    }

    #[tokio::test]
    async fn at_minimum_1_a_controller_that_picks_version_0_is_refused_and_told_why() {
        let _min = crate::kx_minimum::test_minimum(1);
        let (result, told) = controller_picks(0).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("key exchange version 0"), "{err}");
        // The controller hears that its own app is the old one
        assert_eq!(
            told.as_deref(),
            Some(crate::kx_minimum::controller_told(0, 1).as_str())
        );
        assert!(told.unwrap().starts_with("Your app is too old"));
    }

    #[tokio::test]
    async fn at_minimum_1_a_controller_that_picks_version_1_is_let_in() {
        let _min = crate::kx_minimum::test_minimum(1);
        let (result, told) = controller_picks(1).await;
        result.unwrap();
        assert_eq!(told, None);
    }

    /// The app's own controller side against its own controlled side, at
    /// minimum 2, and one that changes its answer.
    #[tokio::test]
    async fn two_apps_run_the_hybrid_exchange() {
        let _key = lock();
        let _min = crate::kx_minimum::test_minimum(2);
        for (change, works) in [(None, true), (Some(3usize), false)] {
            let listener = new_listener("127.0.0.1:0", false).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let controller = tokio::spawn(async move {
                let mut c = hbb_common::socket_client::connect_tcp(addr.to_string(), 3000)
                    .await
                    .unwrap();
                let bytes = c.next().await.unwrap().unwrap();
                let Some(message::Union::SignedId(si)) =
                    Message::parse_from_bytes(&bytes).unwrap().union
                else {
                    panic!("expected the device's signed identity");
                };
                let id_pk = IdPk::parse_from_bytes(kx2::signed_bytes(&si.id)).unwrap();
                // The number stays RustDesk's
                assert_eq!(id_pk.kx_version, 1);
                let (mut ciphertext, keys) =
                    kx2::initiate(&id_pk.nd_kem_pk, kx2::signed_bytes(&si.id)).unwrap();
                if let Some(at) = change {
                    ciphertext[at] ^= 1;
                }
                let mut msg = Message::new();
                msg.set_public_key(PublicKey {
                    nd_kem_ct: ciphertext.into(),
                    ..Default::default()
                });
                c.send(&msg).await.unwrap();
                c.set_session_keys(keys).unwrap();
                let mut hello = Message::new();
                hello.set_misc(Misc::new());
                c.send(&hello).await.unwrap();
                matches!(timeout(2000, c.next()).await, Ok(Some(Ok(_))))
            });
            let (socket, peer) = listener.accept().await.unwrap();
            let mut stream = Stream::Tcp(FramedStream::from(socket, peer));
            identity_handshake(&mut stream, true).await.unwrap();
            assert!(stream.is_secured());
            let opened = matches!(timeout(2000, stream.next()).await, Ok(Some(Ok(_))));
            stream.send(&Message::new()).await.ok();
            assert_eq!((opened, controller.await.unwrap()), (works, works), "{change:?}");
        }
    }

    #[tokio::test]
    async fn at_minimum_2_a_controller_that_picks_version_1_is_refused() {
        let _min = crate::kx_minimum::test_minimum(2);
        let (result, told) = controller_picks(1).await;
        assert!(result.unwrap_err().to_string().contains("key exchange version 1"));
        assert_eq!(told, Some(crate::kx_minimum::controller_told(1, 2)));
    }

    /// What `identity_handshake` makes of the controller's `answer`: its error,
    /// whether the connection is encrypted, and the trusted-device handshake
    /// parts it returns (empty unless the session is encrypted).
    async fn controller_answers(answer: PublicKey) -> (Option<String>, bool, (Vec<u8>, Vec<u8>)) {
        let _key = lock();
        let listener = new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let (controller, accepted) =
            tokio::join!(hbb_common::socket_client::connect_tcp(host, 3000), listener.accept());
        let (mut controller, (socket, peer)) = (controller.unwrap(), accepted.unwrap());
        let sent = tokio::spawn(async move {
            controller.next().await.unwrap().unwrap();
            let mut msg = Message::new();
            msg.set_public_key(answer);
            controller.send(&msg).await.unwrap();
            controller
        });
        let mut stream = Stream::Tcp(FramedStream::from(socket, peer));
        let result = identity_handshake(&mut stream, true).await;
        sent.await.unwrap();
        let parts = match &result {
            Ok(parts) => parts.clone(),
            Err(_) => (Vec::new(), Vec::new()),
        };
        (result.err().map(|err| err.to_string()), stream.is_secured(), parts)
    }

    /// hbb_common's `kx2::respond` sees the ciphertext only, so the fields of
    /// an older version beside it are refused here.
    #[tokio::test]
    async fn a_controller_that_sends_two_kinds_of_key_ends_the_connection() {
        let hybrid = || PublicKey {
            nd_kem_ct: vec![3; hybrid::CIPHERTEXT_SIZE].into(),
            ..Default::default()
        };
        for (name, answer) in [
            ("a key", PublicKey { asymmetric_value: vec![1; 32].into(), ..hybrid() }),
            ("a sealed key", PublicKey { symmetric_value: vec![2; 48].into(), ..hybrid() }),
            ("a version", PublicKey { kx_version: 1, ..hybrid() }),
        ] {
            let (err, secured, parts) = controller_answers(answer).await;
            assert!(err.as_deref().map_or(false, |err| err.contains("two kinds of key")), "{name}: {err:?}");
            assert!(!secured, "{name}");
            assert_eq!(parts, (Vec::new(), Vec::new()), "{name}: no handshake parts without encryption");
        }
        for length in [1, hybrid::CIPHERTEXT_SIZE - 1, hybrid::CIPHERTEXT_SIZE + 1] {
            let answer = PublicKey { nd_kem_ct: vec![3; length].into(), ..Default::default() };
            let (err, secured, _) = controller_answers(answer).await;
            assert!(err.is_some() && !secured, "{length} bytes");
        }
    }

    /// An empty PublicKey asks the device to register its key again, and the
    /// connection goes on without encryption. [`create_tcp_connection`] ends it
    /// at any minimum above 0. One that is only partly empty is no such thing.
    #[tokio::test]
    async fn an_empty_answer_leaves_the_connection_without_encryption() {
        // An empty answer does not encrypt the stream, so no trusted-device
        // handshake parts come back: a caller that filled them itself can't pass
        // the trust check on an unencrypted session (neodeskapp/neodesk#1298).
        let (err, secured, parts) = controller_answers(PublicKey::new()).await;
        assert_eq!((err, secured), (None, false));
        assert_eq!(parts, (Vec::new(), Vec::new()), "no handshake parts without encryption");
        for answer in [
            PublicKey { symmetric_value: vec![2; 48].into(), ..Default::default() },
            PublicKey { kx_version: 1, ..Default::default() },
        ] {
            let (err, secured, parts) = controller_answers(answer.clone()).await;
            assert!(err.is_some() && !secured, "{answer:?}");
            assert_eq!(parts, (Vec::new(), Vec::new()), "no handshake parts: {answer:?}");
        }
        for minimum in [1, 2] {
            assert!(crate::kx_minimum::refusal_under(0, minimum).is_some());
        }
    }

    #[tokio::test]
    async fn at_minimum_0_a_controller_from_before_versions_is_let_in() {
        let _min = crate::kx_minimum::test_minimum(0);
        let (result, told) = controller_picks(0).await;
        result.unwrap();
        assert_eq!(told, None);
    }
}
