use std::sync::{Arc, RwLock};

use crate::client::*;
use crate::kcp_stream::KcpStream;
use crate::tunnel_frames::{Received, TunnelStream};
use hbb_common::{
    allow_err, bail,
    config::READ_TIMEOUT,
    futures::{stream::FuturesUnordered, SinkExt, StreamExt},
    log,
    message_proto::*,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    tcp, timeout,
    tokio::{self, net::TcpStream, sync::mpsc},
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
    /// The program here closed its side before.
    Left,
    /// The device turned the login down for good; the person was told.
    Refused,
    /// The person doesn't want an unencrypted tunnel.
    CloseTunnel,
}

/// How many connections of one tunnel are set up at the same time. The device
/// takes 16 from one address that haven't logged in yet.
const MAX_CONNECTING: usize = 8;

/// Listens on `port` and forwards every connection through a session of its
/// own, whose state `connection` makes; `lc` is the tunnel's own state.
///
/// The first connection is set up alone, since it may ask for the password or
/// for a permission. Once one has logged in, up to [`MAX_CONNECTING`] are set
/// up side by side, until one fails.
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
    loop {
        let room = if logged_in { MAX_CONNECTING } else { 1 };
        tokio::select! {
            Ok((forward, addr)) = listener.accept(), if connecting.len() < room => {
                log::info!("new connection from {:?}", addr);
                let interface = connection();
                let (answer, mut ui_receiver) = mpsc::unbounded_channel();
                answers.retain(|answer| !answer.is_closed());
                answers.push(answer);
                let (id, password) = (&id, &password);
                connecting.push(async move {
                    let mut forward = Framed::new(forward, BytesCodec::new());
                    let result = connect_and_login(id, password, &mut ui_receiver, interface.clone(), &mut forward, key, token, is_rdp).await;
                    (result, forward, interface, addr)
                });
            }
            Some((result, forward, interface, addr)) = connecting.next(), if !connecting.is_empty() => {
                match result {
                    Ok(Setup::Ready(stream, frames, kcp)) => {
                        logged_in = true;
                        lc.write().unwrap().take_login(&interface.get_lch().read().unwrap());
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
                            if kcp.is_some() {
                                // Its end reaches the device only while this lives
                                hbb_common::sleep(1.0).await;
                            }
                        });
                    }
                    Ok(Setup::CloseTunnel) => {
                        break;
                    }
                    Ok(Setup::Left) => {}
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

/// Connects and logs in.
async fn connect_and_login(
    id: &str,
    password: &str,
    ui_receiver: &mut mpsc::UnboundedReceiver<Data>,
    interface: impl Interface,
    forward: &mut Framed<TcpStream, BytesCodec>,
    key: &str,
    token: &str,
    is_rdp: bool,
) -> ResultType<Setup> {
    let conn_type = if is_rdp {
        ConnType::RDP
    } else {
        ConnType::PORT_FORWARD
    };
    let ((mut stream, direct, _pk, kcp, _stream_type), (feedback, rendezvous_server)) =
        Client::start(id, key, token, conn_type, interface.clone()).await?;
    interface.update_direct(Some(direct));
    // Also for direct IP access, which is never encrypted (neodeskapp/neodesk#786)
    if !stream.is_secured() {
        if !confirm_insecure_connection(&interface, ui_receiver).await {
            return Ok(Setup::CloseTunnel);
        }
    }
    let mut buffer = Vec::new();
    let mut received = false;
    let frames;
    // The password prompt's answer goes to every connection. One that comes
    // before this device's challenge waits for it
    let mut challenged = false;
    let mut early_login = None;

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
                            challenged = true;
                            if let Some((os_username, os_password, password, remember)) = early_login.take() {
                                interface.get_lch().write().unwrap().set_hash(hash);
                                interface.handle_login_from_ui(os_username, os_password, password, remember, &mut stream).await;
                            } else if !interface.handle_hash(password, hash, &mut stream).await {
                                return Ok(Setup::Refused);
                            }
                        }
                        Some(message::Union::LoginResponse(lr)) => match lr.union {
                            Some(login_response::Union::Error(err)) => {
                                if !interface.handle_login_error(&err) {
                                    return Ok(Setup::Refused);
                                }
                            }
                            Some(login_response::Union::PeerInfo(pi)) => {
                                frames = pi.features.nd_tunnel_frames;
                                if !frames && crate::kx_minimum::requires_encryption() {
                                    bail!(crate::kx_minimum::RAW_TUNNEL_NOT_STARTED);
                                }
                                interface.handle_peer_info(pi);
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
                    Some(Data::Login(login)) if !challenged => early_login = Some(login),
                    Some(Data::Login((os_username, os_password, password, remember))) => {
                        interface.handle_login_from_ui(os_username, os_password, password, remember, &mut stream).await;
                    }
                    Some(Data::Message(msg)) => {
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
    let mut forward = forward;
    let mut stream = TunnelStream::new(&mut stream, frames);
    loop {
        tokio::select! {
            res = forward.next() => {
                if let Some(Ok(bytes)) = res {
                    allow_err!(stream.send(bytes).await);
                } else {
                    break;
                }
            },
            res = stream.next() => {
                match res {
                    Some(Ok(Received::Data(bytes))) => allow_err!(forward.send(bytes).await),
                    Some(Ok(Received::Ended(reason))) => {
                        log::info!("The device ended the tunnel: {reason}");
                        return Ok(Some(reason));
                    }
                    _ => break,
                }
            },
        }
    }
    Ok(None)
}
