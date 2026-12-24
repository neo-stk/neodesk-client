use std::{
    collections::VecDeque,
    sync::{Arc, RwLock},
};

use crate::client::*;
use crate::kcp_stream::KcpStream;
use crate::port_forward_mux::{Report, TunnelSession};
use crate::tunnel_frames::{Received, TunnelStream};
use hbb_common::{
    allow_err, bail,
    config::{LocalConfig, READ_TIMEOUT},
    futures::{stream::FuturesUnordered, SinkExt, StreamExt},
    log,
    message_proto::*,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    tcp, timeout,
    tokio::{
        self,
        net::TcpStream,
        sync::{mpsc, watch, Semaphore},
    },
    tokio_util::codec::{BytesCodec, Framed},
    ResultType, Stream,
};

fn run_rdp(port: u16, name: &str) {
    std::process::Command::new("cmdkey")
        .arg("/delete:localhost")
        .output()
        .ok();
    let username = std::env::var("rdp_username").unwrap_or_default();
    let password = std::env::var("rdp_password").unwrap_or_default();
    if !username.is_empty() || !password.is_empty() {
        let mut args = vec!["/generic:localhost".to_owned()];
        if !username.is_empty() {
            args.push(format!("/user:{}", username));
        }
        if !password.is_empty() {
            args.push(format!("/pass:{}", password));
        }
        std::process::Command::new("cmdkey")
            .args(&args)
            .output()
            .ok();
    }
    // Keep using /v instead of a generated .rdp file: mstsc then preserves the
    // user's Default.rdp settings and avoids unsigned-file warnings or policies.
    match std::process::Command::new("mstsc")
        .arg(format!("/v:localhost:{}", port))
        .spawn()
    {
        Ok(child) => {
            #[cfg(windows)]
            crate::platform::set_rdp_window_title(child, name.to_owned());
            #[cfg(not(windows))]
            let _ = (child, name);
        }
        Err(err) => log::warn!("Failed to launch mstsc: {}", err),
    }
}

// Show the peer identity with its hostname, using the ID when no alias exists.
fn rdp_display_name(lc: &Arc<RwLock<LoginConfigHandler>>, id: &str) -> String {
    let lc = lc.read().unwrap();
    let alias = lc
        .options
        .get("alias")
        .map(|s| s.trim())
        .unwrap_or_default();
    let hostname = lc.info.hostname.trim();
    let identity = if !alias.is_empty() { alias } else { id };
    if hostname.is_empty() || hostname == identity {
        identity.to_owned()
    } else {
        format!("{} ({})", identity, hostname)
    }
}

/// How setting up a connection through the tunnel ended.
enum Setup {
    /// Logged in: the connection, whether both sides do frames for the
    /// tunnel (tunnel_frames.rs), and what drives a connection over UDP: the
    /// connection ends with it.
    Ready(Stream, bool, Option<KcpStream>),
    /// Logged in, and this session carries all of the tunnel's connections:
    /// the connection and what drives it, as above.
    Shared(Stream, Option<KcpStream>),
    /// The program here closed its side before.
    Left,
    /// Another connection asks the person right now: this one is set up again
    /// once that is done, with what was answered.
    Again,
    /// The device turned the login down for good; the person was told.
    Refused,
    /// The person doesn't want an unencrypted tunnel.
    CloseTunnel,
}

/// How many connections of a window send a password at the same time. When
/// the device got a new one, each of them is a wrong attempt, and after 7 in a
/// minute the device takes none for a while.
const MAX_LOGINS: usize = 3;

/// The logins of a window's tunnels, one for all of them.
pub struct TunnelLogins {
    setups: Arc<Semaphore>,
    turns: Arc<Semaphore>,
    /// Whether a connection asks the person something. Only one does at a
    /// time, and no other one logs in meanwhile.
    asking: watch::Sender<bool>,
}

impl Default for TunnelLogins {
    fn default() -> Self {
        Self {
            setups: Arc::new(Semaphore::new(MAX_CONNECTING)),
            turns: Arc::new(Semaphore::new(MAX_LOGINS)),
            asking: watch::channel(false).0,
        }
    }
}

impl TunnelLogins {
    /// The right to ask the person, until it is dropped. None while another
    /// connection has it.
    fn ask(self: &Arc<Self>) -> Option<Asking> {
        self.asking
            .send_if_modified(|asking| !std::mem::replace(asking, true))
            .then(|| Asking(self.clone()))
    }
}

struct Asking(Arc<TunnelLogins>);

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.asking.send_replace(false);
    }
}

/// How many connections of a window are set up at the same time, over all its
/// tunnels. The device takes 16 from one address that haven't logged in yet.
const MAX_CONNECTING: usize = 8;

/// Whether tunnels ask the device to carry their connections in one session.
/// On unless somebody turned it off by hand; no switch in the settings.
fn shared_sessions() -> bool {
    const OPTION: &str = "enable-port-forward-mux";
    hbb_common::config::option2bool(OPTION, &LocalConfig::get_option(OPTION))
}

/// A tunnel's sessions that carry its connections. They end with the tunnel.
#[derive(Default)]
struct SharedSessions(Vec<Arc<TunnelSession>>);

impl SharedSessions {
    /// One that takes another connection.
    fn with_room(&mut self) -> Option<&Arc<TunnelSession>> {
        self.0.retain(|session| !session.is_closed());
        self.0.iter().find(|session| session.has_room())
    }
}

impl Drop for SharedSessions {
    fn drop(&mut self) {
        for session in &self.0 {
            session.close();
        }
    }
}

/// The program's socket and what it sent already, `buffer` first.
fn into_socket(forward: Framed<TcpStream, BytesCodec>, mut buffer: Vec<u8>) -> (TcpStream, Vec<u8>) {
    let parts = forward.into_parts();
    buffer.extend_from_slice(&parts.read_buf);
    (parts.io, buffer)
}

/// Listens on `port` and forwards every connection; `lc` is the tunnel's own
/// state, `connection` makes the state of each session it sets up.
///
/// With a device that does it, one session carries all connections
/// (port_forward_mux.rs) and another is set up only when it is full or gone.
/// With any other device each connection has a session of its own.
///
/// The first connection is set up alone, since it may ask for the password or
/// for a permission. Once one has logged in, up to [`MAX_CONNECTING`] are set
/// up side by side, until one fails or has to ask.
pub async fn listen<I: Interface>(
    id: String,
    password: String,
    port: i32,
    connection: impl Fn() -> I,
    ui_receiver: mpsc::UnboundedReceiver<Data>,
    key: &str,
    token: &str,
    lc: Arc<RwLock<LoginConfigHandler>>,
) -> ResultType<()> {
    let listener = tcp::new_listener(format!("127.0.0.1:{}", port), true).await?;
    let addr = listener.local_addr()?;
    log::info!("listening on port {:?}", addr);
    let is_rdp = port == 0;
    if is_rdp {
        run_rdp(addr.port(), &rdp_display_name(&lc, &id));
    }
    let mut ui_receiver = ui_receiver;
    let mut connecting = FuturesUnordered::new();
    // What the person answers goes to every connection that is being set up
    let mut answers: Vec<mpsc::UnboundedSender<Data>> = Vec::new();
    let mut logged_in = false;
    let mut asking = lc.read().unwrap().tunnel_logins.asking.subscribe();
    // Connections to set up, with what the program here sent already
    let mut waiting = VecDeque::new();
    let mut sessions = SharedSessions::default();
    // Whether the device carried connections in one session last time
    let mut shares = false;
    // Where the login said the tunnel leads, the device takes nothing else
    let mut target = (String::new(), 0);
    loop {
        while !waiting.is_empty() {
            let Some(session) = sessions.with_room() else {
                break;
            };
            let Some((forward, buffer, addr)) = waiting.pop_front() else {
                break;
            };
            let (socket, sent) = into_socket(forward, buffer);
            if let Err(err) = session.open(&target.0, target.1, socket, sent) {
                log::warn!("connection from {addr:?} wasn't opened: {err}");
            }
        }
        let takes_more = sessions.with_room().is_some();
        let room = if *asking.borrow_and_update() {
            0
        } else if logged_in && !shares {
            MAX_CONNECTING
        } else {
            1
        };
        while connecting.len() < room {
            let Some((mut forward, mut buffer, addr)) = waiting.pop_front() else {
                break;
            };
            let interface = connection();
            let (answer, mut ui_receiver) = mpsc::unbounded_channel();
            answers.retain(|answer| !answer.is_closed());
            answers.push(answer);
            let (id, password, lc) = (&id, &password, &lc);
            connecting.push(async move {
                let result = connect_and_login(id, password, &mut ui_receiver, interface.clone(), lc, &mut forward, &mut buffer, key, token, is_rdp).await;
                (result, forward, buffer, interface, addr)
            });
        }
        tokio::select! {
            Ok((forward, addr)) = listener.accept(), if takes_more || connecting.len() < room => {
                log::info!("new connection from {:?}", addr);
                waiting.push_back((Framed::new(forward, BytesCodec::new()), Vec::new(), addr));
            }
            Ok(()) = asking.changed() => {}
            Some((result, forward, buffer, interface, addr)) = connecting.next(), if !connecting.is_empty() => {
                match result {
                    Ok(Setup::Shared(stream, kcp)) => {
                        (logged_in, shares) = (true, true);
                        target = interface.get_lch().read().unwrap().port_forward.clone();
                        waiting.push_front((forward, buffer, addr));
                        sessions.0.push(TunnelSession::start(stream, kcp, move |report| match report {
                            Report::Refused(reason) => interface.msgbox("error", "Error", &reason, ""),
                            Report::Ended(reason) => {
                                let (msgtype, title) = close_reason_msgbox(&reason);
                                interface.msgbox(msgtype, title, close_reason_text(&reason), "");
                            }
                        }));
                    }
                    Ok(Setup::Ready(stream, frames, kcp)) => {
                        (logged_in, shares) = (true, false);
                        tokio::spawn(async move {
                            match run_forward(forward, stream, frames).await {
                                // The device ended the tunnel on purpose
                                Ok(Some(reason)) => {
                                    let (msgtype, title) = close_reason_msgbox(&reason);
                                    interface.msgbox(msgtype, title, &reason, "");
                                }
                                Ok(None) => {}
                                Err(err) => interface.msgbox("error", "Error", &err.to_string(), ""),
                            }
                            log::info!("connection from {:?} closed", addr);
                            if let Some(kcp) = kcp {
                                kcp.finish().await;
                            }
                        });
                    }
                    Ok(Setup::CloseTunnel) => {
                        break;
                    }
                    Ok(Setup::Left) => {}
                    Ok(Setup::Again) => {
                        logged_in = false;
                        waiting.push_front((forward, buffer, addr));
                    }
                    Ok(Setup::Refused) => logged_in = false,
                    Err(err) => {
                        logged_in = false;
                        interface.on_establish_connection_error(err.to_string());
                    }
                }
            }
            d = ui_receiver.recv() => {
                match d {
                    Some(Data::Close) => {
                        break;
                    }
                    Some(Data::NewRDP) => {
                        println!("receive run_rdp from ui_receiver");
                        run_rdp(addr.port(), &rdp_display_name(&lc, &id));
                    }
                    Some(d) => answers.retain(|answer| answer.send(d.clone()).is_ok()),
                    // The window is gone
                    None => break,
                }
            }
        }
    }
    Ok(())
}

/// Connects and logs in. `lc` is the tunnel's own state, `buffer` what the
/// program here sent already.
async fn connect_and_login(
    id: &str,
    password: &str,
    ui_receiver: &mut mpsc::UnboundedReceiver<Data>,
    interface: impl Interface,
    lc: &Arc<RwLock<LoginConfigHandler>>,
    forward: &mut Framed<TcpStream, BytesCodec>,
    buffer: &mut Vec<u8>,
    key: &str,
    token: &str,
    is_rdp: bool,
) -> ResultType<Setup> {
    let conn_type = if is_rdp {
        ConnType::RDP
    } else {
        ConnType::PORT_FORWARD
    };
    let logins = lc.read().unwrap().tunnel_logins.clone();
    let _setup = logins.setups.clone().acquire_owned().await?;
    let ((mut stream, direct, pk, kcp, _stream_type), (feedback, rendezvous_server)) =
        Client::start(id, key, token, conn_type, interface.clone()).await?;
    // This tunnel connection's own handshake, for its trusted-device proof
    // (trusted_device.rs); each connection proves on its own.
    interface.get_lch().write().unwrap().nd_peer_keys = pk;
    interface.update_direct(Some(direct));
    // Also for direct IP access, which is never encrypted (neodeskapp/neodesk#786)
    if !stream.is_secured() {
        let Some(_asking) = logins.ask() else {
            return Ok(Setup::Again);
        };
        if !confirm_insecure_connection(&interface, ui_receiver).await {
            return Ok(Setup::CloseTunnel);
        }
    }
    let shared = stream.is_secured() && shared_sessions();
    interface.get_lch().write().unwrap().port_forward_multiplex = shared;
    let mut received = false;
    let frames;
    let mut turn = None;
    let mut asking = None;

    let _keep_it = hc_connection(feedback, rendezvous_server, token).await;

    loop {
        tokio::select! {
            res = timeout(READ_TIMEOUT, stream.next()) => match res {
                Err(_) => {
                    bail!("Timeout");
                }
                Ok(Some(Ok(bytes))) => {
                    if !received {
                        received = true;
                        interface.update_received(true);
                    }
                    let msg_in = Message::parse_from_bytes(&bytes)?;
                    match msg_in.union {
                        Some(message::Union::Hash(hash)) => {
                            turn = Some(logins.turns.clone().acquire_owned().await?);
                            if asking.is_none() && *logins.asking.borrow() {
                                return Ok(Setup::Again);
                            }
                            // Another connection may have got a newer password
                            interface.get_lch().write().unwrap().take_password(&lc.read().unwrap());
                            if !interface.handle_hash(password, hash, &mut stream).await {
                                return Ok(Setup::Refused);
                            }
                            if asking.is_none() && interface.get_lch().read().unwrap().asked_for_password {
                                turn = None;
                                asking = logins.ask();
                                if asking.is_none() {
                                    return Ok(Setup::Again);
                                }
                            }
                        }
                        Some(message::Union::LoginResponse(lr)) => match lr.union {
                            Some(login_response::Union::Error(err)) => {
                                if err == LOGIN_MSG_PASSWORD_WRONG
                                    && lc.read().unwrap().has_newer_password(&interface.get_lch().read().unwrap())
                                {
                                    return Ok(Setup::Again);
                                }
                                if err == REQUIRE_2FA {
                                    // The window's 2FA dialog shows "Trust this
                                    // device" from the window's own state, which
                                    // a tunnel connection never fills on its own.
                                    // Offer it only when the device announced v2
                                    // trust (nd_trusted_device_v2) and this
                                    // connection is encrypted (#1298).
                                    let encrypted = !interface
                                        .get_lch()
                                        .read()
                                        .unwrap()
                                        .nd_peer_keys
                                        .device_handshake
                                        .is_empty();
                                    lc.write().unwrap().enable_trusted_devices =
                                        lr.nd_trusted_device_v2 && encrypted;
                                    // Forget a stale key only when the device
                                    // runs trusted devices and refused it, read
                                    // from the answer here, not the window's
                                    // state, and dropped on the connection's own
                                    // config (#1298).
                                    if lr.nd_trusted_device_v2 {
                                        interface.get_lch().write().unwrap().nd_forget_trust_secret();
                                    }
                                }
                                if asking.is_none() && login_error_asks(&err) {
                                    asking = logins.ask();
                                    if asking.is_none() {
                                        return Ok(Setup::Again);
                                    }
                                }
                                turn = None;
                                let goes_on = interface.handle_login_error(&err);
                                lc.write().unwrap().forget_refused_password(&interface.get_lch().read().unwrap());
                                if !goes_on {
                                    return Ok(Setup::Refused);
                                }
                            }
                            Some(login_response::Union::PeerInfo(pi)) => {
                                let shared = shared && pi.features.port_forward_mux;
                                frames = pi.features.nd_tunnel_frames;
                                if !shared && !frames && crate::kx_minimum::requires_encryption() {
                                    bail!(crate::kx_minimum::RAW_TUNNEL_NOT_STARTED);
                                }
                                interface.handle_peer_info(pi);
                                // Before the next one logs in or asks
                                lc.write().unwrap().take_login(&interface.get_lch().read().unwrap());
                                if shared {
                                    return Ok(Setup::Shared(stream, kcp));
                                }
                                break;
                            }
                            _ => {}
                        }
                        Some(message::Union::TestDelay(t)) => {
                            interface.handle_test_delay(t, &mut stream).await;
                        }
                        _ => {}
                    }
                }
                Ok(Some(Err(err))) => {
                    bail!("Connection closed: {}", err);
                }
                _ => {
                    bail!("Reset by the peer");
                }
            },
            d = ui_receiver.recv() => {
                match d {
                    // The answer is for the connection that asked
                    Some(Data::Login((os_username, os_password, password, remember))) if asking.is_some() => {
                        interface.handle_login_from_ui(os_username, os_password, password, remember, &mut stream).await;
                    }
                    Some(Data::Message(mut msg)) if asking.is_some() => {
                        // The person ticked "trust this device" in the tunnel
                        // window, which has no session of its own: make the key
                        // on this connection, the one that asks, with its own
                        // handshake and config (#422, neodeskapp/neodesk#1298).
                        if msg.has_auth_2fa() {
                            if lc.read().unwrap().nd_trust_requested
                                && msg.auth_2fa().nd_trusted_key.is_empty()
                            {
                                let key =
                                    interface.get_lch().write().unwrap().nd_make_trust_key();
                                if !key.is_empty() {
                                    msg.mut_auth_2fa().nd_trusted_key = key;
                                }
                            } else {
                                // The box is off: drop any key a ticked-but-
                                // wrong-code try left pending on this connection,
                                // so a secret the device never got is not stored
                                // (neodeskapp/neodesk#1298).
                                interface.get_lch().write().unwrap().nd_pending_trust = None;
                            }
                        }
                        allow_err!(stream.send(&msg).await);
                    }
                    _ => {}
                }
            },
            res = forward.next() => {
                if let Some(Ok(bytes)) = res {
                    buffer.extend(bytes);
                } else {
                    return Ok(Setup::Left);
                }
            },
        }
    }
    drop((asking, turn));
    if !buffer.is_empty() {
        allow_err!(
            TunnelStream::new(&mut stream, frames)
                .send(buffer[..].into())
                .await
        );
    }
    Ok(Setup::Ready(stream, frames, kcp))
}

/// Forwards until either side closes; the reason when the device ended the
/// tunnel and said why.
async fn run_forward(
    forward: Framed<TcpStream, BytesCodec>,
    mut stream: Stream,
    frames: bool,
) -> ResultType<Option<String>> {
    log::info!("new port forwarding connection started");
    let (mut to_program, mut from_program) = forward.split();
    let stream = TunnelStream::new(&mut stream, frames);
    let send = async {
        while let Some(Ok(bytes)) = from_program.next().await {
            allow_err!(stream.send(bytes).await);
        }
        None
    };
    let receive = async {
        loop {
            match stream.next().await {
                Some(Ok(Received::Data(bytes))) => allow_err!(to_program.send(bytes).await),
                Some(Ok(Received::Ended(reason))) => {
                    log::info!("The device ended the tunnel: {reason}");
                    return Some(reason);
                }
                _ => return None,
            }
        }
    };
    Ok(tokio::select! {
        ended = send => ended,
        ended = receive => ended,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Of the connections that run into a question at the same time one asks,
    /// and the others see that until it is answered.
    #[test]
    fn one_connection_at_a_time_asks_the_person() {
        let logins = Arc::new(TunnelLogins::default());
        let first = logins.ask();
        assert!(first.is_some() && logins.ask().is_none());
        assert!(*logins.asking.borrow());
        drop(first);
        assert!(!*logins.asking.borrow());
        assert!(logins.ask().is_some());
    }
}
