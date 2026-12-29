//! The computer's chat with the console's support staff (the console's
//! chat protocol, version 3: neodesk-server/console/routes/chat/PROTOCOL.md).
//!
//! The device token stays in the process that keeps it: the one that runs
//! the sync loop and the IPC server. That process holds one chat socket for
//! the computer while anyone wants it: the tray, from login on
//! (tray_chat.rs), and the chat window. Each joins over IPC ([`NdChat`] in
//! `Data::NdChat`), gets every frame of the socket on its IPC connection and
//! sends frames on it; the window also uploads and fetches the files of the
//! chat that way. The tray learns whether the window shows the chat in
//! front, the window whether a tray notifies, so only one of them does. The
//! window's process hands the frames to Flutter as global events named
//! "nd-chat" (see [`window`] and flutter/lib/models/nd_chat_bridge.dart).
//! The token is never put in a URL, a log line or an IPC message.

use crate::hbbs_http::enrollment;
use crate::ipc::{Connection, Data};
use hbb_common::{
    bytes::Bytes,
    config::{Config, Socks5Server},
    futures::{future::Either, SinkExt, StreamExt},
    log,
    tcp::{DynTcpStream, FramedStream},
    tokio, ResultType,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What the chat window's process and the process holding the device token
/// tell each other on one IPC connection.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "t", content = "c")]
pub enum NdChat {
    /// Window: join the chat socket on this connection.
    Open,
    /// Tray: join the chat socket on this connection.
    OpenTray,
    /// A text frame of the chat socket, either way.
    Frame(String),
    /// The chat socket is gone: the HTTP status of a refused upgrade, 0 when
    /// it dropped or nobody answered, [`NO_TOKEN`] without a device token.
    Closed(u16),
    /// Window: upload a file; its bytes follow as the next raw frame.
    Upload { name: String, size: u64 },
    /// The upload's HTTP status and answer.
    Uploaded { status: u16, body: String },
    /// Window: fetch a file (`inline` for a picture to show).
    Download { id: String, inline: bool },
    /// The download's HTTP status; on 200 the bytes follow as a raw frame.
    Downloaded { status: u16, size: u64 },
    /// An admin turned "Chat with computers" off: ask again after these
    /// seconds.
    ChatOff(u32),
    /// Window: its chat is shown in front, or not any more. To the tray:
    /// whether a window shows the chat in front.
    Front(bool),
    /// To the window: whether a tray holds the chat and notifies.
    Tray(bool),
    /// The server is starting or stopping (503 with `X-NeoDesk-Chat:
    /// starting`): ask again after these seconds.
    Starting(u32),
    /// The Companion's window: a request to the computer's tickets
    /// (nd_tickets.rs), `path` under /api/tickets/nd. A body of `size`
    /// bytes follows as the next raw frame when `size` isn't 0.
    Api {
        method: String,
        path: String,
        size: u64,
    },
    /// The request's HTTP status; an answer of `size` bytes follows as a raw
    /// frame when `size` isn't 0.
    ApiAnswer { status: u16, size: u64 },
}

/// [`NdChat::Closed`] and [`NdChat::Uploaded`] when this computer holds no
/// device token for its server: no NeoDesk console, or not approved yet.
pub const NO_TOKEN: u16 = 1;

/// The window's closing status when chat with computers is off: the
/// upgrade answered 503 with `X-NeoDesk-Chat: chat_off`, or the open
/// socket was closed with 1008 `chat_off`.
pub const CHAT_OFF: u16 = 2;

/// How long to wait with chat off when the server named no time.
const CHAT_OFF_RETRY: u32 = 600;

/// How long to wait for a server that is starting when it named no time.
const STARTING_RETRY: u32 = 5;

/// The largest file of the chat (PROTOCOL.md section 6): 50 MB, decimal as
/// the server's limit.
pub const MAX_FILE_BYTES: u64 = 50_000_000;

/// [`NdChat::Uploaded`] for a file over [`MAX_FILE_BYTES`].
const TOO_LARGE: u16 = 413;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_TIMEOUT: Duration = Duration::from_secs(300);

/// The server, device and token the chat uses.
pub(crate) struct Access {
    pub(crate) api: String,
    pub(crate) device_id: String,
    pub(crate) token: String,
}

/// The device token when it was issued for this device and server, as the
/// enrollment requests use it. The tickets of the Companion use it too.
pub(crate) fn access() -> Option<Access> {
    let api = crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    let api = api.trim_end_matches('/').to_owned();
    if api.is_empty() || crate::is_public(&api) {
        return None;
    }
    let device_id = Config::get_id();
    let token = enrollment::StoredToken::load()
        .usable_for(&device_id, &api)?
        .to_owned();
    Some(Access {
        api,
        device_id,
        token,
    })
}

/// `{api}/ws/chat/<device id>?v=3` with ws for http and wss for https.
pub fn socket_url(api: &str, device_id: &str) -> Option<String> {
    let mut url = url::Url::parse(api).ok()?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(["ws", "chat", device_id]);
    url.set_query(Some("v=3"));
    Some(url.into())
}

/// `{api}/api/chat/device/files[/<id>][?inline=1]`.
pub fn files_url(api: &str, id: Option<&str>, inline: bool) -> Option<String> {
    let mut url = url::Url::parse(api).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    {
        let mut path = url.path_segments_mut().ok()?;
        path.pop_if_empty().extend(["api", "chat", "device", "files"]);
        if let Some(id) = id {
            path.push(id);
        }
    }
    if inline {
        url.set_query(Some("inline=1"));
    }
    Some(url.into())
}

/// A file id of the chat: 32 hex digits.
pub fn is_file_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The id the window asks for the profile picture of the person who
/// helps, in place of a file id.
pub const HELPER_PICTURE: &str = "helper-picture";

/// What the window may fetch: a file of the chat or the helper's picture.
pub fn downloadable(id: &str) -> bool {
    is_file_id(id) || id == HELPER_PICTURE
}

/// The address of a download: `{api}/api/chat/device/helper/picture` for
/// [`HELPER_PICTURE`], else the file's address ([`files_url`]).
pub fn download_url(api: &str, id: &str, inline: bool) -> Option<String> {
    if id != HELPER_PICTURE {
        return files_url(api, Some(id), inline);
    }
    let mut url = url::Url::parse(api).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(["api", "chat", "device", "helper", "picture"]);
    Some(url.into())
}

/// The body of a multipart upload with one part, field "file".
pub fn multipart_body(boundary: &str, name: &str, bytes: &[u8]) -> Vec<u8> {
    let name: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let name = if name.trim().is_empty() {
        "file".to_owned()
    } else {
        name
    };
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

// ------------------------------------------------- the process with the token

/// Answers one chat request of the window's or the tray's process.
/// [`NdChat::Open`] and [`NdChat::OpenTray`] keep the IPC connection until
/// the chat socket or the caller goes away.
pub async fn serve(request: NdChat, stream: &mut Connection) {
    match request {
        NdChat::Open => member(stream, Role::Window).await,
        NdChat::OpenTray => member(stream, Role::Tray).await,
        NdChat::Upload { name, size } => {
            let answer = upload(stream, &name, size).await;
            stream.send(&Data::NdChat(answer)).await.ok();
        }
        NdChat::Download { id, inline } => download(stream, &id, inline).await,
        NdChat::Api { method, path, size } => {
            crate::nd_tickets::serve(stream, &method, &path, size).await
        }
        _ => {}
    }
}

type SocketOver<S> = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<S>>;

/// The chat socket: without a proxy, or over the stream through one.
type Socket = Either<SocketOver<tokio::net::TcpStream>, SocketOver<DynTcpStream>>;

/// The TLS settings the HTTP client settled on for the server: rustls, with
/// invalid certificates only where that client already accepts them.
fn connector(api: &str) -> Option<tokio_tungstenite::Connector> {
    if hbb_common::tls::is_plain(api) {
        return Some(tokio_tungstenite::Connector::Plain);
    }
    let accept_invalid = hbb_common::tls::get_cached_tls_accept_invalid_cert(api) == Some(true);
    hbb_common::verifier::client_config(accept_invalid)
        .ok()
        .map(|config| tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config)))
}

/// Why the chat socket isn't open: [`NdChat::Closed`] or [`NdChat::ChatOff`].
fn refusal(response: &tokio_tungstenite::tungstenite::handshake::client::Response) -> NdChat {
    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .unwrap_or_default()
    };
    let retry_after = || header("Retry-After").parse::<u32>().ok().filter(|s| *s > 0);
    if status == 503 && header("X-NeoDesk-Chat") == "chat_off" {
        return NdChat::ChatOff(retry_after().unwrap_or(CHAT_OFF_RETRY));
    }
    if status == 503 && header("X-NeoDesk-Chat") == "starting" {
        return NdChat::Starting(retry_after().unwrap_or(STARTING_RETRY));
    }
    NdChat::Closed(status)
}

/// A stream to `target` (host:port) through `proxy`. The proxy's name is
/// looked up with a call that blocks, so this runs beside the IPC server's
/// one thread.
async fn dial_through(proxy: Socks5Server, target: String) -> ResultType<DynTcpStream> {
    let runtime = tokio::runtime::Handle::current();
    let stream = tokio::task::spawn_blocking(move || {
        runtime.block_on(FramedStream::connect(
            target.as_str(),
            None,
            &proxy,
            CONNECT_TIMEOUT.as_millis() as u64,
        ))
    })
    .await??;
    Ok(stream.0.into_inner())
}

/// Opens the chat socket with the token as a bearer header, or answers why
/// not: the refused upgrade's status (0 for no answer) or chat turned off.
/// With a proxy configured it goes through the proxy or not at all.
async fn open_socket(access: &Access) -> Result<Socket, NdChat> {
    use tokio_tungstenite::tungstenite::{
        client::IntoClientRequest, http::HeaderValue, Error,
    };
    let url = socket_url(&access.api, &access.device_id).ok_or(NdChat::Closed(0))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| NdChat::Closed(0))?;
    let bearer = HeaderValue::from_str(&format!("Bearer {}", access.token))
        .map_err(|_| NdChat::Closed(0))?;
    request.headers_mut().insert("Authorization", bearer);
    let connector = connector(&access.api);
    let connecting = async {
        let Some(proxy) = Config::get_socks() else {
            return tokio_tungstenite::connect_async_tls_with_config(
                request, None, false, connector,
            )
            .await
            .map(|(socket, _)| Either::Left(socket));
        };
        let failed = |err: String| Error::Io(std::io::Error::new(std::io::ErrorKind::Other, err));
        let target = url::Url::parse(&url)
            .ok()
            .and_then(|url| Some(format!("{}:{}", url.host_str()?, url.port_or_known_default()?)))
            .ok_or_else(|| failed("the server's address has no host".to_owned()))?;
        let stream = dial_through(proxy, target)
            .await
            .map_err(|err| failed(format!("through the proxy: {err}")))?;
        tokio_tungstenite::client_async_tls_with_config(request, stream, None, connector)
            .await
            .map(|(socket, _)| Either::Right(socket))
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(socket)) => Ok(socket),
        Ok(Err(Error::Http(response))) => {
            log::info!("chat socket refused: HTTP {}", response.status().as_u16());
            Err(refusal(&response))
        }
        Ok(Err(err)) => {
            log::debug!("chat socket failed: {err}");
            Err(NdChat::Closed(0))
        }
        Err(_) => Err(NdChat::Closed(0)),
    }
}

/// Who joined the chat socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Window,
    Tray,
}

struct Member {
    id: u64,
    role: Role,
    to: tokio::sync::mpsc::UnboundedSender<NdChat>,
    /// A window that shows the chat in front.
    front: bool,
}

/// The one chat socket of this computer and who listens to it.
#[derive(Default)]
struct Hub {
    next: u64,
    /// Counts the sockets, so a task of an earlier one changes nothing.
    generation: u64,
    members: Vec<Member>,
    /// While the socket is open: the way to send it frames.
    out: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    connecting: bool,
    /// The socket's welcome and when it came, and the last helper frame,
    /// for those who join later.
    welcome: Option<(String, std::time::Instant)>,
    helper: Option<String>,
    /// The last refusal, the token it was for, when and for how long it
    /// stands: a caller asking in that time gets it without an upgrade.
    refused: Option<(std::time::Instant, Duration, String, NdChat)>,
    /// When the socket of a token last dropped or couldn't connect: a
    /// refusal right after is likely a server that is starting.
    trouble: Option<(std::time::Instant, String)>,
}

lazy_static::lazy_static! {
    static ref HUB: std::sync::Mutex<Hub> = Default::default();
}

const REFUSAL_KEPT: Duration = Duration::from_secs(5);
/// A refusal this soon after the token's socket dropped or couldn't connect
/// comes from a server that is starting (its API port answers 404 for a
/// moment before the console is up): it is held only for a moment.
const TROUBLE_RECENT: Duration = Duration::from_secs(120);
/// 401, 403 and 404 change only with a new token or another server: the
/// server is asked again after this long, or at once with a new token or
/// after the service starts again.
const REFUSAL_HELD: Duration = Duration::from_secs(600);

/// How long a refusal stands before the server is asked again. 401 comes
/// from a server whose API port has no chat route (its auth layer refuses
/// the device token), 403 from a refused token, 404 from a console without
/// chat of version 3; chat off names its own wait; anything else (a busy
/// or failing server) stands only for a moment, so two callers asking
/// together cause one upgrade.
fn kept_for(why: &NdChat) -> Duration {
    match why {
        NdChat::Closed(401 | 403 | 404) => REFUSAL_HELD,
        NdChat::ChatOff(seconds) => Duration::from_secs(u64::from(*seconds)),
        _ => REFUSAL_KEPT,
    }
}
/// What a member that joins an open socket needs after the welcome.
const NEWEST_PAGE: &str = r#"{"type":"history","before":"0","limit":50}"#;

impl Hub {
    fn front(&self) -> bool {
        self.members
            .iter()
            .any(|m| m.role == Role::Window && m.front)
    }

    fn has_tray(&self) -> bool {
        self.members.iter().any(|m| m.role == Role::Tray)
    }

    fn tell(&self, role: Role, message: NdChat) {
        for m in self.members.iter().filter(|m| m.role == role) {
            m.to.send(message.clone()).ok();
        }
    }

    fn forget_socket(&mut self) {
        self.out = None;
        self.connecting = false;
        self.welcome = None;
        self.helper = None;
        self.generation += 1;
    }
}

fn hub() -> std::sync::MutexGuard<'static, Hub> {
    HUB.lock().unwrap_or_else(|err| err.into_inner())
}

/// Adds a member. Answers its id (0 when it got a refusal right away) and
/// the generation of a socket to open, when none is open or opening.
fn join(role: Role, to: tokio::sync::mpsc::UnboundedSender<NdChat>) -> (u64, Option<u64>) {
    let token = access().map(|a| a.token).unwrap_or_default();
    let mut hub = hub();
    if let Some((at, kept, for_token, why)) = &hub.refused {
        if at.elapsed() < *kept && *for_token == token {
            to.send(why.clone()).ok();
            return (0, None);
        }
    }
    match role {
        Role::Window => {
            to.send(NdChat::Tray(hub.has_tray())).ok();
        }
        Role::Tray => {
            to.send(NdChat::Front(hub.front())).ok();
            if !hub.has_tray() {
                hub.tell(Role::Window, NdChat::Tray(true));
            }
        }
    }
    hub.next += 1;
    let id = hub.next;
    if let Some(out) = &hub.out {
        if let Some((welcome, at)) = &hub.welcome {
            to.send(NdChat::Frame(welcome_now(welcome, at.elapsed()))).ok();
        }
        if let Some(helper) = &hub.helper {
            to.send(NdChat::Frame(helper.clone())).ok();
        }
        out.send(NEWEST_PAGE.to_owned()).ok();
    }
    hub.members.push(Member {
        id,
        role,
        to,
        front: false,
    });
    if hub.out.is_some() || hub.connecting {
        return (id, None);
    }
    hub.connecting = true;
    hub.generation += 1;
    (id, Some(hub.generation))
}

fn leave(id: u64) {
    let mut hub = hub();
    let Some(i) = hub.members.iter().position(|m| m.id == id) else {
        return;
    };
    let gone = hub.members.remove(i);
    if gone.role == Role::Tray && !hub.has_tray() {
        hub.tell(Role::Window, NdChat::Tray(false));
    }
    if gone.front && !hub.front() {
        hub.tell(Role::Tray, NdChat::Front(false));
    }
    if hub.members.is_empty() {
        // Nobody listens: the socket task sees its way in closed and ends.
        hub.forget_socket();
    }
}

fn set_front(id: u64, front: bool) {
    let mut hub = hub();
    let before = hub.front();
    if let Some(m) = hub.members.iter_mut().find(|m| m.id == id) {
        m.front = front;
    }
    let after = hub.front();
    if before != after {
        hub.tell(Role::Tray, NdChat::Front(after));
    }
}

fn to_socket(text: String) {
    if let Some(out) = &hub().out {
        out.send(text).ok();
    }
}

/// The socket of `generation` is open: answers false when nobody wants it
/// any more.
fn opened(generation: u64, out: tokio::sync::mpsc::UnboundedSender<String>) -> bool {
    let mut hub = hub();
    if hub.generation != generation {
        return false;
    }
    hub.connecting = false;
    hub.out = Some(out);
    // The socket is open: a start or a drop before is over.
    hub.trouble = None;
    true
}

/// A frame of the socket of `generation` for every member.
fn took(generation: u64, text: &str) {
    let mut hub = hub();
    if hub.generation != generation {
        return;
    }
    let kind = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v["type"].as_str().map(str::to_owned))
        .unwrap_or_default();
    match kind.as_str() {
        "welcome" => {
            hub.welcome = Some((text.to_owned(), std::time::Instant::now()));
            // The socket is back: the tickets' unread count of now
            crate::nd_tickets::refresh_unread();
        }
        "helper" => hub.helper = Some(text.to_owned()),
        "ticket.updated" => crate::nd_tickets::refresh_unread(),
        _ => {}
    }
    for m in &hub.members {
        m.to.send(NdChat::Frame(text.to_owned())).ok();
    }
}

/// The socket of `generation` is gone, or was never opened (`refused`
/// with the token it was for): every member gets `why` and leaves.
/// A welcome for a member that joins later: its server_time moved on by
/// the time since the welcome came, so the member's clock offset is the
/// one of now.
pub fn welcome_now(text: &str, since: Duration) -> String {
    let Ok(mut welcome) = serde_json::from_str::<serde_json::Value>(text) else {
        return text.to_owned();
    };
    let Some(time) = welcome["server_time"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
    else {
        return text.to_owned();
    };
    let now = time.with_timezone(&chrono::Utc)
        + chrono::Duration::milliseconds(since.as_millis() as i64);
    welcome["server_time"] =
        serde_json::json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    welcome.to_string()
}

/// The socket of `generation` for `token` is gone (`upgrade` false), or
/// its upgrade was refused (`upgrade` true): every member gets `why` and
/// leaves.
fn ended(generation: u64, why: NdChat, token: String, upgrade: bool) {
    let mut hub = hub();
    if hub.generation != generation {
        return;
    }
    for m in &hub.members {
        m.to.send(why.clone()).ok();
    }
    hub.members.clear();
    hub.forget_socket();
    let now = std::time::Instant::now();
    if why == NdChat::Closed(0) || matches!(why, NdChat::Starting(_)) {
        hub.trouble = Some((now, token.clone()));
    }
    if why == NdChat::Closed(0) || !upgrade {
        hub.refused = None;
        return;
    }
    let starting = matches!(why, NdChat::Closed(401 | 403 | 404))
        && hub
            .trouble
            .as_ref()
            .is_some_and(|(at, t)| *t == token && at.elapsed() < TROUBLE_RECENT);
    let kept = if starting { REFUSAL_KEPT } else { kept_for(&why) };
    hub.refused = Some((now, kept, token, why));
}

/// Opens the socket of `generation` and passes its frames to the members
/// until it ends or nobody listens.
async fn hold_socket(generation: u64) {
    use tokio_tungstenite::tungstenite::Message;
    let Some(access) = access() else {
        ended(generation, NdChat::Closed(NO_TOKEN), String::new(), true);
        return;
    };
    let mut socket = match open_socket(&access).await {
        Ok(socket) => socket,
        Err(why) => {
            ended(generation, why, access.token, true);
            return;
        }
    };
    let (out, mut from_members) = tokio::sync::mpsc::unbounded_channel::<String>();
    if !opened(generation, out) {
        socket.send(Message::Close(None)).await.ok();
        return;
    }
    // A close with 4403 token_refused: the computer's credential ended
    // while it was connected. It stands like a 403 on the upgrade, not like
    // a drop.
    let (why, refused) = loop {
        tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(Message::Text(text))) => took(generation, text.as_str()),
                Some(Ok(Message::Close(Some(frame))))
                    if u16::from(frame.code) == 1008 && frame.reason.as_str() == "chat_off" =>
                {
                    break (NdChat::ChatOff(CHAT_OFF_RETRY), false);
                }
                Some(Ok(Message::Close(Some(frame))))
                    if u16::from(frame.code) == 4403 && frame.reason.as_str() == "token_refused" =>
                {
                    log::info!("chat socket closed: the token was refused");
                    break (NdChat::Closed(403), true);
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break (NdChat::Closed(0), false),
                Some(Ok(_)) => {}
            },
            text = from_members.recv() => match text {
                Some(text) => {
                    if socket.send(Message::text(text)).await.is_err() {
                        break (NdChat::Closed(0), false);
                    }
                }
                None => break (NdChat::Closed(0), false),
            },
        }
    };
    socket.send(Message::Close(None)).await.ok();
    ended(generation, why, access.token, refused);
}

/// One member's IPC connection: what the socket says goes out on it, the
/// frames and the front state it sends go to the socket and the hub.
async fn member(stream: &mut Connection, role: Role) {
    let (to, mut from_hub) = tokio::sync::mpsc::unbounded_channel();
    let (id, open) = join(role, to);
    if let Some(generation) = open {
        tokio::spawn(hold_socket(generation));
    }
    loop {
        tokio::select! {
            message = from_hub.recv() => match message {
                Some(message) => {
                    let last = matches!(
                        message,
                        NdChat::Closed(_) | NdChat::ChatOff(_) | NdChat::Starting(_)
                    );
                    if stream.send(&Data::NdChat(message)).await.is_err() || last {
                        break;
                    }
                }
                None => break,
            },
            data = stream.next() => match data {
                Ok(Some(Data::NdChat(NdChat::Frame(text)))) => to_socket(text),
                Ok(Some(Data::NdChat(NdChat::Front(front)))) => set_front(id, front),
                Ok(_) => {}
                Err(_) => break,
            },
        }
    }
    leave(id);
}

async fn upload(stream: &mut Connection, name: &str, size: u64) -> NdChat {
    let failed = |status: u16| NdChat::Uploaded {
        status,
        body: String::new(),
    };
    let bytes = match tokio::time::timeout(FILE_TIMEOUT, stream.next_raw()).await {
        Ok(Ok(bytes)) => bytes,
        _ => return failed(0),
    };
    if bytes.len() as u64 != size {
        return failed(0);
    }
    if size > MAX_FILE_BYTES {
        return failed(TOO_LARGE);
    }
    let Some(access) = access() else {
        return failed(NO_TOKEN);
    };
    let Some(url) = files_url(&access.api, None, false) else {
        return failed(0);
    };
    let boundary = hex::encode(hbb_common::sodiumoxide::randombytes::randombytes(16));
    let body = multipart_body(&boundary, name, &bytes);
    let client = crate::hbbs_http::create_http_client_async_with_url(&url).await;
    let request = client
        .post(&url)
        .bearer_auth(&access.token)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .timeout(FILE_TIMEOUT);
    match request.send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            NdChat::Uploaded {
                status,
                body: response.text().await.unwrap_or_default(),
            }
        }
        Err(err) => {
            log::debug!("chat upload failed: {err}");
            failed(0)
        }
    }
}

async fn download(stream: &mut Connection, id: &str, inline: bool) {
    let (status, bytes) = fetch(id, inline).await;
    let answer = NdChat::Downloaded {
        status,
        size: bytes.as_ref().map_or(0, |b| b.len() as u64),
    };
    if stream.send(&Data::NdChat(answer)).await.is_err() {
        return;
    }
    if let Some(bytes) = bytes {
        stream.send_raw(bytes).await.ok();
    }
}

async fn fetch(id: &str, inline: bool) -> (u16, Option<Bytes>) {
    if !downloadable(id) {
        return (404, None);
    }
    let Some(access) = access() else {
        return (NO_TOKEN, None);
    };
    let Some(url) = download_url(&access.api, id, inline) else {
        return (0, None);
    };
    let client = crate::hbbs_http::create_http_client_async_with_url(&url).await;
    let response = match client
        .get(&url)
        .bearer_auth(&access.token)
        .timeout(FILE_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            log::debug!("chat download failed: {err}");
            return (0, None);
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        return (status, None);
    }
    match crate::hbbs_http::body_up_to(response, MAX_FILE_BYTES as usize).await {
        Ok(Some(bytes)) => (200, Some(bytes.into())),
        Ok(None) => (TOO_LARGE, None),
        Err(_) => (0, None),
    }
}

// ------------------------------------------------------------- the members

/// What a member sends on its IPC connection.
pub enum Out {
    Frame(String),
    /// The window's chat is shown in front, or not any more.
    Front(bool),
}

/// Joins the chat socket through the IPC server of `postfix` with `open`
/// ([`NdChat::Open`] or [`NdChat::OpenTray`]): what `out` gives is sent,
/// what comes goes to `on`, which answers false to leave. Answers the
/// closing status and, with [`CHAT_OFF`], the seconds to wait.
pub(crate) async fn client(
    postfix: &str,
    open: NdChat,
    mut out: Option<&mut tokio::sync::mpsc::UnboundedReceiver<Out>>,
    mut on: impl FnMut(NdChat) -> bool,
) -> (u16, u32) {
    let mut c = match crate::ipc::connect(1000, postfix).await {
        Ok(c) => c,
        Err(err) => {
            log::debug!("chat: no IPC server: {err}");
            return (0, 0);
        }
    };
    if c.send(&Data::NdChat(open)).await.is_err() {
        return (0, 0);
    }
    loop {
        let next = async {
            match out.as_mut() {
                Some(out) => out.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            data = c.next() => match data {
                Ok(Some(Data::NdChat(NdChat::Closed(status)))) => return (status, 0),
                Ok(Some(Data::NdChat(NdChat::ChatOff(seconds)))) => return (CHAT_OFF, seconds),
                Ok(Some(Data::NdChat(NdChat::Starting(seconds)))) => return (503, seconds),
                Ok(Some(Data::NdChat(message))) => {
                    if !on(message) {
                        return (0, 0);
                    }
                }
                Ok(_) => {}
                Err(_) => return (0, 0),
            },
            sent = next => {
                let message = match sent {
                    Some(Out::Frame(text)) => NdChat::Frame(text),
                    Some(Out::Front(front)) => NdChat::Front(front),
                    None => return (0, 0),
                };
                if c.send(&Data::NdChat(message)).await.is_err() {
                    return (0, 0);
                }
            },
        }
    }
}

/// The tray's membership: frames feed `chat`, its notifications go to
/// `notify`, `report` hears of every change. A socket whose first frame
/// shows a server without chat of version 3 is left with
/// [`crate::tray_chat::NOT_CHAT`].
pub(crate) async fn hold(
    postfix: &str,
    chat: &mut crate::tray_chat::TrayChat,
    notify: &mut impl FnMut(crate::tray_chat::Note),
    report: &mut impl FnMut(&crate::tray_chat::TrayChat),
) -> (u16, u32) {
    let mut not_chat = false;
    let end = client(postfix, NdChat::OpenTray, None, |message| {
        match message {
            NdChat::Frame(text) => match chat.frame(&text) {
                Ok(notes) => notes.into_iter().for_each(&mut *notify),
                Err(()) => {
                    not_chat = true;
                    return false;
                }
            },
            NdChat::Front(front) => chat.set_front(front),
            _ => {}
        }
        report(chat);
        true
    })
    .await;
    if not_chat {
        (crate::tray_chat::NOT_CHAT, 0)
    } else {
        end
    }
}

/// Shows an OS notification; `on_click` runs when the person clicks it
/// (Windows and macOS). An empty `body` shows the title alone. Linux shows
/// it without a click action. macOS asks the person for the permission the
/// first time (neodeskapp/neodesk#770).
pub(crate) fn show_notification(
    title: &str,
    body: &str,
    on_click: impl Fn() + Send + 'static,
) {
    #[cfg(windows)]
    {
        use tauri_winrt_notification::{Duration as ToastDuration, Sound, Toast};
        let app_id = format!("{}.Chat", crate::get_app_name().replace(' ', ""));
        if let Err(err) = crate::tray_menu::register_toast_sender(&app_id) {
            log::debug!("Failed to register {app_id} for notifications: {err}");
        }
        let mut toast = Toast::new(&app_id).title(title);
        if !body.is_empty() {
            toast = toast.text1(body);
        }
        toast
            .sound(Some(Sound::Default))
            .duration(ToastDuration::Short)
            .on_activated(move || {
                on_click();
                Ok(())
            })
            .show()
            .ok();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = on_click;
        use dbus::{arg::PropMap, blocking::Connection};
        let shown = (|| -> Result<(), dbus::Error> {
            let c = Connection::new_session()?;
            let proxy = c.with_proxy(
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                Duration::from_secs(3),
            );
            let _: (u32,) = proxy.method_call(
                "org.freedesktop.Notifications",
                "Notify",
                (
                    crate::get_app_name(),
                    0u32,
                    "",
                    title,
                    body,
                    Vec::<String>::new(),
                    PropMap::new(),
                    -1i32,
                ),
            )?;
            Ok(())
        })();
        if let Err(err) = shown {
            log::debug!("chat notification failed: {err}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let click = CLICKS.lock().unwrap().add(Box::new(on_click));
        if !crate::platform::macos::show_notification(title, body, click, notification_clicked) {
            CLICKS.lock().unwrap().take(click);
            log::debug!("this process shows no notifications");
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (title, body, on_click);
    }
}

/// What a click on a notification does, by the number the notification
/// carries (macOS, whose notification center calls back with it).
type ClickAction = Box<dyn Fn() + Send + 'static>;

/// The click actions of the notifications shown last. Only the newest
/// [`ClickActions::KEEP`] are kept: a notification the person never clicks
/// leaves its action behind.
#[derive(Default)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct ClickActions {
    next: u64,
    actions: std::collections::VecDeque<(u64, ClickAction)>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl ClickActions {
    const KEEP: usize = 64;

    /// Keeps `action` and returns its number, dropping the oldest beyond
    /// [`Self::KEEP`].
    fn add(&mut self, action: ClickAction) -> u64 {
        self.next += 1;
        self.actions.push_back((self.next, action));
        while self.actions.len() > Self::KEEP {
            self.actions.pop_front();
        }
        self.next
    }

    /// The action of notification `click`, once.
    fn take(&mut self, click: u64) -> Option<ClickAction> {
        let at = self.actions.iter().position(|(n, _)| *n == click)?;
        self.actions.remove(at).map(|(_, action)| action)
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
static CLICKS: std::sync::Mutex<ClickActions> = std::sync::Mutex::new(ClickActions {
    next: 0,
    actions: std::collections::VecDeque::new(),
});

/// Runs the click action of notification `click`; the notification center
/// calls it on the main thread.
#[cfg(target_os = "macos")]
extern "C" fn notification_clicked(click: u64) {
    let action = CLICKS.lock().unwrap().take(click);
    if let Some(action) = action {
        std::thread::spawn(action);
    }
}

// --------------------------------------------------------- the window's side

/// The chat window's side: Flutter calls these through `main_get_common`
/// and `main_set_common` with keys starting "nd-chat-".
#[cfg(feature = "flutter")]
pub mod window {
    use super::*;
    use hbb_common::tokio::sync::mpsc;
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    };

    lazy_static::lazy_static! {
        /// The open socket's number and the way to its membership; dropping
        /// it leaves the socket.
        static ref SOCKET: Mutex<Option<(u64, mpsc::UnboundedSender<Out>)>> =
            Mutex::new(None);
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    /// The window shows the chat in front; told again on every new socket.
    static FRONT: AtomicBool = AtomicBool::new(false);

    /// Answers `main_get_common` for a key starting "nd-chat-".
    pub fn get(key: &str) -> String {
        if key == "nd-chat-open" {
            open("").to_string()
        } else if let Some(path) = key.strip_prefix("nd-chat-upload:") {
            upload_file("", path)
        } else if let Some(request) = key.strip_prefix("nd-chat-download:") {
            download_file("", request)
        } else {
            String::new()
        }
    }

    /// Runs `main_set_common` for a key starting "nd-chat-".
    pub fn set(key: &str, value: &str) {
        match key {
            "nd-chat-send" => send(value),
            "nd-chat-front" => front(value == "1"),
            "nd-chat-close" => close(),
            "nd-chat-notify" => notify(value),
            _ => {}
        }
    }

    fn push(event: serde_json::Value) {
        crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, event.to_string());
    }

    /// Joins the chat socket through the IPC server of `postfix` and answers
    /// the membership's number. Its frames come as events {"name":
    /// "nd-chat", "socket": n, "frame": text}, whether a tray notifies as
    /// {"name": "nd-chat", "tray": bool}, and its end as {"name": "nd-chat",
    /// "socket": n, "closed": status, "retry_after": seconds}. A membership
    /// opened before is left.
    pub(super) fn open(postfix: &'static str) -> u64 {
        let n = NEXT.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, mut receiver) = mpsc::unbounded_channel();
        if FRONT.load(Ordering::SeqCst) {
            sender.send(Out::Front(true)).ok();
        }
        SOCKET.lock().unwrap().replace((n, sender));
        std::thread::spawn(move || {
            let (status, retry_after) = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(client(
                    postfix,
                    NdChat::Open,
                    Some(&mut receiver),
                    |message| {
                        match message {
                            NdChat::Frame(frame) => push(
                                serde_json::json!({"name": "nd-chat", "socket": n, "frame": frame}),
                            ),
                            NdChat::Tray(tray) => {
                                push(serde_json::json!({"name": "nd-chat", "tray": tray}))
                            }
                            _ => {}
                        }
                        true
                    },
                )),
                Err(err) => {
                    log::error!("chat: no runtime: {err}");
                    (0, 0)
                }
            };
            {
                let mut socket = SOCKET.lock().unwrap();
                if socket.as_ref().is_some_and(|(open, _)| *open == n) {
                    *socket = None;
                }
            }
            push(serde_json::json!({
                "name": "nd-chat",
                "socket": n,
                "closed": status,
                "retry_after": retry_after,
            }));
        });
        n
    }

    fn send(frame: &str) {
        if let Some((_, sender)) = SOCKET.lock().unwrap().as_ref() {
            sender.send(Out::Frame(frame.to_owned())).ok();
        }
    }

    fn front(front: bool) {
        FRONT.store(front, Ordering::SeqCst);
        if let Some((_, sender)) = SOCKET.lock().unwrap().as_ref() {
            sender.send(Out::Front(front)).ok();
        }
    }

    fn close() {
        SOCKET.lock().unwrap().take();
    }

    /// Uploads the file at `path` and answers {"status": ..., "file_id":
    /// ...}.
    pub(super) fn upload_file(postfix: &str, path: &str) -> String {
        let answer = |status: u16, file_id: Option<String>| {
            serde_json::json!({"status": status, "file_id": file_id}).to_string()
        };
        let path = std::path::Path::new(path);
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_FILE_BYTES {
            return answer(TOO_LARGE, None);
        }
        let Ok(bytes) = std::fs::read(path) else {
            return answer(0, None);
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (status, body) = match block_on(ask_upload(postfix, name, bytes)).flatten() {
            Some(NdChat::Uploaded { status, body }) => (status, body),
            _ => (0, String::new()),
        };
        let file_id = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .filter(|v| v["success"] == true)
            .and_then(|v| v["file_id"].as_str().map(str::to_owned))
            .filter(|id| is_file_id(id));
        if status == 200 && file_id.is_none() {
            return answer(0, None);
        }
        answer(status, file_id)
    }

    async fn ask_upload(postfix: &str, name: String, bytes: Vec<u8>) -> Option<NdChat> {
        let mut c = crate::ipc::connect(1000, postfix).await.ok()?;
        let size = bytes.len() as u64;
        c.send(&Data::NdChat(NdChat::Upload { name, size })).await.ok()?;
        c.send_raw(Bytes::from(bytes)).await.ok()?;
        match tokio::time::timeout(FILE_TIMEOUT, c.next()).await {
            Ok(Ok(Some(Data::NdChat(answer)))) => Some(answer),
            _ => None,
        }
    }

    /// Fetches a file for the request {"id", "inline", "path"}, saves it at
    /// path and answers {"status": ...}.
    pub(super) fn download_file(postfix: &str, request: &str) -> String {
        let answer = |status: u16| serde_json::json!({ "status": status }).to_string();
        let Ok(request) = serde_json::from_str::<serde_json::Value>(request) else {
            return answer(0);
        };
        let id = request["id"].as_str().unwrap_or_default().to_owned();
        let inline = request["inline"].as_bool().unwrap_or(false);
        let Some(path) = request["path"].as_str().filter(|p| !p.is_empty()) else {
            return answer(0);
        };
        if !downloadable(&id) {
            return answer(404);
        }
        let (status, bytes) = block_on(ask_download(postfix, id, inline))
            .flatten()
            .unwrap_or((0, None));
        if let Some(bytes) = bytes {
            let path = std::path::Path::new(path);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            if let Err(err) = std::fs::write(path, &bytes) {
                log::warn!("chat: could not save a file: {err}");
                return answer(0);
            }
        }
        answer(status)
    }

    async fn ask_download(
        postfix: &str,
        id: String,
        inline: bool,
    ) -> Option<(u16, Option<Bytes>)> {
        let mut c = crate::ipc::connect(1000, postfix).await.ok()?;
        c.send(&Data::NdChat(NdChat::Download { id, inline })).await.ok()?;
        let answer = tokio::time::timeout(FILE_TIMEOUT, c.next()).await.ok()?.ok()??;
        let Data::NdChat(NdChat::Downloaded { status, size }) = answer else {
            return None;
        };
        if status != 200 {
            return Some((status, None));
        }
        let bytes = tokio::time::timeout(FILE_TIMEOUT, c.next_raw()).await.ok()?.ok()?;
        if bytes.len() as u64 != size {
            return None;
        }
        Some((200, Some(bytes.freeze())))
    }

    fn block_on<F: std::future::Future>(future: F) -> Option<F::Output> {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => Some(runtime.block_on(future)),
            Err(err) => {
                log::error!("chat: no runtime: {err}");
                None
            }
        }
    }

    /// Shows an OS notification for {"title", "body", "link"?}. Clicking it
    /// on Windows sends {"name": "nd-chat", "activated": true, "link": link},
    /// the link being the page the Companion opens ("chat",
    /// "tickets/<id>"), empty without one.
    fn notify(request: &str) {
        let Ok(request) = serde_json::from_str::<serde_json::Value>(request) else {
            return;
        };
        let title = request["title"].as_str().unwrap_or_default().to_owned();
        let body = request["body"].as_str().unwrap_or_default().to_owned();
        let link = request["link"].as_str().unwrap_or_default().to_owned();
        std::thread::spawn(move || {
            show_notification(&title, &body, move || {
                push(serde_json::json!({"name": "nd-chat", "activated": true, "link": link}))
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The click actions of macOS notifications: each runs once, and
    // notifications nobody clicks leave only the newest few behind
    // (neodeskapp/neodesk#770)
    #[test]
    fn a_notifications_click_action_runs_once_and_old_ones_are_dropped() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let mut clicks = ClickActions::default();
        let ran = Arc::new(AtomicUsize::new(0));
        let counted = ran.clone();
        let first = clicks.add(Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        let second = clicks.add(Box::new(|| {}));
        assert_ne!(first, second);
        clicks.take(first).expect("the first click action")();
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert!(clicks.take(first).is_none(), "a click action ran twice");
        assert!(clicks.take(second).is_some());
        assert!(clicks.take(0).is_none());

        let oldest = clicks.add(Box::new(|| {}));
        for _ in 0..ClickActions::KEEP {
            clicks.add(Box::new(|| {}));
        }
        assert_eq!(clicks.actions.len(), ClickActions::KEEP);
        assert!(clicks.take(oldest).is_none(), "the oldest click action was kept");
    }

    /// A chat file is at most the server's 50 MB, 50,000,000 bytes: a
    /// larger one would be sent and refused.
    #[test]
    fn the_largest_file_is_the_servers() {
        assert_eq!(MAX_FILE_BYTES, 50_000_000);
    }

    #[test]
    fn a_late_welcome_moves_its_server_time_on() {
        let w = welcome_now(
            r#"{"type":"welcome","v":3,"server_time":"2026-12-02T14:03:05.123Z"}"#,
            Duration::from_millis(1500),
        );
        let v: serde_json::Value = serde_json::from_str(&w).unwrap();
        assert_eq!(v["server_time"], "2026-12-02T14:03:06.623Z");
        // A number (version 2's welcome) is passed on as it came.
        let old = r#"{"type":"welcome","v":2,"server_time":1000000}"#;
        assert_eq!(welcome_now(old, Duration::from_millis(1500)), old);
    }

    #[test]
    fn the_socket_address_follows_the_api_server() {
        assert_eq!(
            socket_url("https://nd.example.com", "900100001").as_deref(),
            Some("wss://nd.example.com/ws/chat/900100001?v=3")
        );
        assert_eq!(
            socket_url("http://10.0.0.5:21114/", "900100001").as_deref(),
            Some("ws://10.0.0.5:21114/ws/chat/900100001?v=3")
        );
        assert_eq!(
            socket_url("https://nd.example.com/desk", "a b/c").as_deref(),
            Some("wss://nd.example.com/desk/ws/chat/a%20b%2Fc?v=3")
        );
        assert_eq!(socket_url("ftp://nd.example.com", "1"), None);
        assert_eq!(socket_url("", "1"), None);
    }

    #[test]
    fn the_file_addresses_follow_the_api_server() {
        let id = "4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a";
        assert_eq!(
            files_url("https://nd.example.com", None, false).as_deref(),
            Some("https://nd.example.com/api/chat/device/files")
        );
        assert_eq!(
            files_url("http://10.0.0.5:21114/", Some(id), true).as_deref(),
            Some("http://10.0.0.5:21114/api/chat/device/files/4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a?inline=1")
        );
        assert_eq!(files_url("ws://nd.example.com", Some(id), false), None);
    }

    #[test]
    fn the_helpers_picture_has_its_own_address() {
        assert_eq!(
            download_url("https://nd.example.com/desk/", HELPER_PICTURE, true).as_deref(),
            Some("https://nd.example.com/desk/api/chat/device/helper/picture")
        );
        let id = "4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a";
        assert_eq!(
            download_url("http://10.0.0.5:21114", id, true).as_deref(),
            Some("http://10.0.0.5:21114/api/chat/device/files/4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a?inline=1")
        );
        assert_eq!(download_url("ws://nd.example.com", HELPER_PICTURE, true), None);
        assert!(downloadable(HELPER_PICTURE));
        assert!(downloadable(id));
        assert!(!downloadable("helper"));
        assert!(!downloadable("../helper/picture"));
    }

    #[test]
    fn only_ids_of_32_hex_digits_are_fetched() {
        assert!(is_file_id("4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a"));
        assert!(!is_file_id("../../api/devices"));
        assert!(!is_file_id("4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5"));
        assert!(!is_file_id("4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5g"));
        assert!(!is_file_id(""));
    }

    #[test]
    fn the_upload_has_one_part_named_file_with_a_safe_file_name() {
        let body = multipart_body("b0undary", "error \"1\".png", b"\x89PNG");
        let mut expected = b"--b0undary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"error _1_.png\"\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
        expected.extend_from_slice(b"\x89PNG\r\n--b0undary--\r\n");
        assert_eq!(body, expected);
        let broken = String::from_utf8_lossy(&multipart_body("b", "a\r\nX-Evil: 1", b""))
            .into_owned();
        assert!(broken.contains("filename=\"a__X-Evil: 1\""));
        assert!(String::from_utf8_lossy(&multipart_body("b", " ", b"")).contains("filename=\"file\""));
    }

    #[test]
    fn the_ipc_messages_keep_their_shape() {
        for message in [
            NdChat::Open,
            NdChat::Frame("{\"type\":\"read\"}".to_owned()),
            NdChat::Closed(403),
            NdChat::Upload {
                name: "a.png".to_owned(),
                size: 3,
            },
            NdChat::Uploaded {
                status: 200,
                body: "{}".to_owned(),
            },
            NdChat::Download {
                id: "4f0c2b8e9d1a4c6b8e2f7a9c0d1e3f5a".to_owned(),
                inline: true,
            },
            NdChat::Downloaded { status: 200, size: 3 },
            NdChat::ChatOff(600),
            NdChat::OpenTray,
            NdChat::Front(true),
            NdChat::Tray(false),
            NdChat::Starting(5),
            NdChat::Api {
                method: "POST".to_owned(),
                path: "/api/tickets/nd/24/read".to_owned(),
                size: 2,
            },
            NdChat::ApiAnswer { status: 204, size: 0 },
        ] {
            let data = Data::NdChat(message.clone());
            let text = serde_json::to_string(&data).unwrap();
            match serde_json::from_str::<Data>(&text).unwrap() {
                Data::NdChat(back) => assert_eq!(back, message),
                other => panic!("came back as {other:?}"),
            }
        }
    }

    /// What [`open_socket`] answers for the server `api` with `proxy`
    /// configured, on one thread as in the IPC server.
    async fn open_with(api: &str, proxy: Option<&str>) -> Result<Socket, NdChat> {
        Config::set_socks(proxy.map(|proxy| Socks5Server {
            proxy: proxy.to_owned(),
            ..Default::default()
        }));
        open_socket(&Access {
            api: api.to_owned(),
            device_id: "900100001".to_owned(),
            token: "chat-token".to_owned(),
        })
        .await
    }

    /// The chat server's name resolves nowhere, so only the proxy leads to
    /// it: the upgrade, the frames and a refusal's status pass through it,
    /// and TLS runs inside its tunnel.
    #[tokio::test]
    async fn the_chat_socket_goes_through_the_configured_proxy() {
        use crate::ipc::device_key_tests::{lock, ConfigFilesGuard};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{ErrorResponse, Request, Response},
            http::StatusCode,
            Message,
        };

        /// Takes one connection to the proxy and opens the tunnel to `target`.
        async fn tunnel(proxy: &tokio::net::TcpListener, target: &str) -> tokio::net::TcpStream {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with(&format!("CONNECT {target} HTTP/1.1\r\n")), "{head}");
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            stream
        }

        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        let limit = Duration::from_secs(10);

        for status in [StatusCode::SWITCHING_PROTOCOLS, StatusCode::FORBIDDEN] {
            let server = async {
                let stream = tunnel(&proxy, "chat.invalid:80").await;
                let answer = |request: &Request, response: Response| {
                    assert_eq!(request.uri().to_string(), "/ws/chat/900100001?v=3");
                    assert_eq!(request.headers()["Authorization"], "Bearer chat-token");
                    if status == StatusCode::FORBIDDEN {
                        let mut refused = ErrorResponse::new(None);
                        *refused.status_mut() = status;
                        return Err(refused);
                    }
                    Ok(response)
                };
                if let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(stream, answer).await {
                    let frame = socket.next().await.unwrap().unwrap();
                    socket.send(frame).await.unwrap();
                }
            };
            let client = async {
                match open_with("http://chat.invalid", Some(&address)).await {
                    Ok(mut socket) => {
                        socket.send(Message::text("hello")).await.unwrap();
                        let frame = socket.next().await.unwrap().unwrap();
                        assert_eq!(frame, Message::text("hello"));
                        101
                    }
                    Err(NdChat::Closed(refused)) => refused,
                    Err(other) => panic!("{other:?}"),
                }
            };
            let (_, got) = tokio::time::timeout(limit, async { tokio::join!(server, client) })
                .await
                .expect("the chat socket did not reach the proxy");
            assert_eq!(got, status.as_u16());
        }

        let server = async {
            let mut stream = tunnel(&proxy, "chat.invalid:443").await;
            // The first byte of a TLS handshake
            assert_eq!(stream.read_u8().await.unwrap(), 0x16);
        };
        let client = open_with("https://chat.invalid", Some(&address));
        let (_, got) = tokio::time::timeout(limit, async { tokio::join!(server, client) })
            .await
            .expect("the chat socket did not reach the proxy");
        assert_eq!(got.err(), Some(NdChat::Closed(0)));
    }

    /// With a proxy that can't be used the chat stays closed, and nothing
    /// arrives at the server.
    #[tokio::test]
    async fn the_chat_stays_closed_when_the_proxy_cannot_be_used() {
        use crate::ipc::device_key_tests::{lock, ConfigFilesGuard};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        // Counts the connections and closes each one
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", server.local_addr().unwrap());
        let arrived = Arc::new(AtomicUsize::new(0));
        let counter = arrived.clone();
        std::thread::spawn(move || {
            for _stream in server.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });

        // Without a proxy it arrives, so the check below can fail
        assert_eq!(open_with(&api, None).await.err(), Some(NdChat::Closed(0)));
        assert_eq!(arrived.swap(0, Ordering::SeqCst), 1);

        for proxy in [
            "socks5://doesnotresolve.invalid:1080",
            "doesnotresolve.invalid:1080",
            "http://doesnotresolve.invalid:3128",
            "https://doesnotresolve.invalid:3128",
            "socks4://127.0.0.1:1080",
            "socks5://",
        ] {
            let got = open_with(&api, Some(proxy)).await.err();
            assert_eq!(got, Some(NdChat::Closed(0)), "{proxy}");
            assert_eq!(arrived.load(Ordering::SeqCst), 0, "{proxy}: the server was reached");
        }
    }

    /// The relay against a local chat server: the token goes as a bearer
    /// header and never in the address, frames pass both ways, the tray and
    /// the window share one socket (the window learns a tray notifies, the
    /// tray that the window shows the chat in front), a refused upgrade
    /// comes back with its status, chat turned off comes back as
    /// [`CHAT_OFF`] with the time to wait, and without a token nothing is
    /// opened.
    #[cfg(all(feature = "flutter", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn the_window_reaches_the_chat_socket_through_the_process_with_the_token() {
        use crate::ipc::device_key_tests::{
            start_test_listener, ConfigFilesGuard, DEVICE_KEY_TEST_LOCK,
        };
        use hbb_common::config::LocalConfig;
        use std::sync::{Arc, Mutex};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{ErrorResponse, Request, Response},
            Message,
        };

        let _lock = DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _files = ConfigFilesGuard::new();
        let kept: Vec<(String, String)> = [
            "neodesk-device-token",
            "neodesk-device-token-id",
            "neodesk-device-token-api",
        ]
        .iter()
        .map(|k| (k.to_string(), LocalConfig::get_option(k)))
        .collect();

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let got: Arc<Mutex<Vec<String>>> = Arc::default();
        // Set: the server answers the good token with 404, as an API port
        // does while the console starts (L536).
        let starting: Arc<Mutex<bool>> = Arc::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        {
            let seen = seen.clone();
            let got = got.clone();
            let starting = starting.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    listener.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    loop {
                        let (tcp, _) = listener.accept().await.unwrap();
                        let seen = seen.clone();
                        let got = got.clone();
                        let starting = starting.clone();
                        tokio::spawn(async move {
                            // Set: the socket is accepted and closed at once
                            // with this code and reason.
                            let refuse: Arc<Mutex<Option<(u16, &'static str)>>> = Arc::default();
                            let refused = refuse.clone();
                            let callback = move |request: &Request, response: Response| {
                                let auth = request
                                    .headers()
                                    .get("Authorization")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or_default()
                                    .to_owned();
                                seen.lock().unwrap().push((request.uri().to_string(), auth.clone()));
                                if auth == "Bearer chat-off-token" {
                                    let mut off = ErrorResponse::new(Some(
                                        "{\"success\":false,\"code\":\"chat_off\"}".to_owned(),
                                    ));
                                    *off.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::SERVICE_UNAVAILABLE;
                                    off.headers_mut().insert("Retry-After", "450".parse().unwrap());
                                    off.headers_mut()
                                        .insert("X-NeoDesk-Chat", "chat_off".parse().unwrap());
                                    return Err(off);
                                }
                                if *starting.lock().unwrap() {
                                    let mut no = ErrorResponse::new(None);
                                    *no.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
                                    return Err(no);
                                }
                                if auth == "Bearer old-server-token" {
                                    let mut old = ErrorResponse::new(None);
                                    *old.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                                    return Err(old);
                                }
                                if auth == "Bearer starting-token" {
                                    let mut starting = ErrorResponse::new(None);
                                    *starting.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::SERVICE_UNAVAILABLE;
                                    starting.headers_mut().insert("Retry-After", "5".parse().unwrap());
                                    starting
                                        .headers_mut()
                                        .insert("X-NeoDesk-Chat", "starting".parse().unwrap());
                                    return Err(starting);
                                }
                                if auth == "Bearer revoked-while-open-token" {
                                    *refused.lock().unwrap() = Some((4403, "token_refused"));
                                    return Ok(response);
                                }
                                if auth == "Bearer busy-token" {
                                    let mut busy = ErrorResponse::new(None);
                                    *busy.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::SERVICE_UNAVAILABLE;
                                    return Err(busy);
                                }
                                if auth == "Bearer closing-token" {
                                    *refused.lock().unwrap() = Some((1008, "chat_off"));
                                    return Ok(response);
                                }
                                if auth != "Bearer chat-test-token" {
                                    let mut no = ErrorResponse::new(None);
                                    *no.status_mut() =
                                        tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                                    return Err(no);
                                }
                                Ok(response)
                            };
                            let Ok(mut socket) =
                                tokio_tungstenite::accept_hdr_async(tcp, callback).await
                            else {
                                return;
                            };
                            let close_with = *refuse.lock().unwrap();
                            if let Some((code, reason)) = close_with {
                                use tokio_tungstenite::tungstenite::protocol::{
                                    frame::coding::CloseCode, CloseFrame,
                                };
                                socket
                                    .close(Some(CloseFrame {
                                        code: CloseCode::from(code),
                                        reason: reason.into(),
                                    }))
                                    .await
                                    .ok();
                                while socket.next().await.is_some() {}
                                return;
                            }
                            socket
                                .send(Message::text("{\"type\":\"welcome\",\"v\":3,\"server_time\":\"1970-01-01T00:16:40.000Z\"}"))
                                .await
                                .unwrap();
                            while let Some(Ok(message)) = socket.next().await {
                                if let Message::Text(text) = message {
                                    got.lock().unwrap().push(text.as_str().to_owned());
                                    let v: serde_json::Value =
                                        serde_json::from_str(text.as_str()).unwrap_or_default();
                                    if v["type"] == "push" {
                                        let frame = v["frame"].as_str().unwrap_or_default().to_owned();
                                        socket.send(Message::text(frame)).await.ok();
                                    }
                                    if text.as_str() == "{\"type\":\"bye\"}" {
                                        socket.close(None).await.ok();
                                        break;
                                    }
                                }
                            }
                        });
                    }
                });
            });
        }

        let api = format!("http://127.0.0.1:{port}");
        Config::set_option("api-server".to_owned(), api.clone());
        let device_id = Config::get_id();
        enrollment::store_token("chat-test-token", &device_id, &api);
        start_test_listener("_ndchat_test");

        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let wait_until = |what: &str, done: &dyn Fn() -> bool| {
            for _ in 0..100 {
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("waited in vain for {what}");
        };
        /// A window's membership on its own thread: its frames and the tray
        /// flags it got.
        type Seen = Arc<Mutex<Vec<String>>>;
        let window = |frames: Seen, trays: Arc<Mutex<Vec<bool>>>| {
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Out>();
            let thread = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(client("_ndchat_test", NdChat::Open, Some(&mut receiver), |m| {
                        match m {
                            NdChat::Frame(f) => frames.lock().unwrap().push(f),
                            NdChat::Tray(t) => trays.lock().unwrap().push(t),
                            _ => {}
                        }
                        true
                    }))
            });
            (sender, thread)
        };

        let frames: Seen = Arc::default();
        let (sender, relay) = window(frames.clone(), Arc::default());
        wait_until("the welcome", &|| !frames.lock().unwrap().is_empty());
        sender.send(Out::Frame("{\"type\":\"read\"}".to_owned())).unwrap();
        wait_until("the read frame", &|| got.lock().unwrap().len() == 1);
        sender.send(Out::Frame("{\"type\":\"bye\"}".to_owned())).ok();
        let status = relay.join().unwrap();
        assert_eq!(status, (0, 0), "the socket closed by the server ends with 0");
        assert_eq!(frames.lock().unwrap().as_slice(), ["{\"type\":\"welcome\",\"v\":3,\"server_time\":\"1970-01-01T00:16:40.000Z\"}"]);
        assert_eq!(
            got.lock().unwrap().as_slice(),
            ["{\"type\":\"read\"}", "{\"type\":\"bye\"}"]
        );
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[0].0, format!("/ws/chat/{device_id}?v=3"));
            assert_eq!(seen[0].1, "Bearer chat-test-token");
        }

        // The tray holds the chat; a window joins the same socket.
        got.lock().unwrap().clear();
        let sockets = seen.lock().unwrap().len();
        let notes: Arc<Mutex<Vec<crate::tray_chat::Note>>> = Arc::default();
        let entry: Arc<Mutex<Option<Option<u32>>>> = Arc::default();
        let tray = {
            let notes = notes.clone();
            let entry = entry.clone();
            std::thread::spawn(move || {
                let mut chat = crate::tray_chat::TrayChat::default();
                runtime().block_on(hold(
                    "_ndchat_test",
                    &mut chat,
                    &mut |note: crate::tray_chat::Note| notes.lock().unwrap().push(note),
                    &mut |chat: &crate::tray_chat::TrayChat| {
                        *entry.lock().unwrap() = Some(chat.entry())
                    },
                ))
            })
        };
        wait_until("the tray's welcome", &|| *entry.lock().unwrap() == Some(Some(0)));
        // The window opens later than the tray (L535).
        std::thread::sleep(Duration::from_millis(1500));
        let frames: Seen = Arc::default();
        let trays: Arc<Mutex<Vec<bool>>> = Arc::default();
        let (sender, joined) = window(frames.clone(), trays.clone());
        wait_until("the welcome for the window", &|| !frames.lock().unwrap().is_empty());
        let welcome: serde_json::Value =
            serde_json::from_str(&frames.lock().unwrap()[0]).unwrap();
        assert_eq!(welcome["type"], "welcome");
        let server_time = chrono::DateTime::parse_from_rfc3339(welcome["server_time"].as_str().unwrap())
            .unwrap()
            .timestamp_millis();
        assert!(
            (1_001_400..1_010_000).contains(&server_time),
            "a window that joins later gets the server's time of now, not of the welcome: {server_time}"
        );
        assert_eq!(trays.lock().unwrap().as_slice(), [true], "a tray notifies");
        assert_eq!(seen.lock().unwrap().len(), sockets + 1, "one socket for both");
        wait_until("the newest page for the window", &|| {
            got.lock().unwrap().iter().any(|f| f.as_str() == NEWEST_PAGE)
        });
        let push = |id: &str, text: &str| {
            let frame = serde_json::json!({
                "type": "message.new",
                "message": {"id": id, "from": {"kind": "user", "id": "7", "name": "Anna Weber"},
                            "text": text, "deleted": false},
            });
            Out::Frame(serde_json::json!({"type": "push", "frame": frame.to_string()}).to_string())
        };
        sender.send(Out::Front(true)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        sender.send(push("5", "first")).unwrap();
        wait_until("one new message", &|| *entry.lock().unwrap() == Some(Some(1)));
        assert!(notes.lock().unwrap().is_empty(), "nothing while the window shows the chat");
        sender.send(Out::Front(false)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        sender.send(push("6", "second")).unwrap();
        wait_until("two new messages", &|| *entry.lock().unwrap() == Some(Some(2)));
        assert_eq!(
            notes.lock().unwrap().as_slice(),
            [crate::tray_chat::Note {
                title: "Anna Weber".to_owned(),
                body: "second".to_owned(),
                link: "chat".to_owned(),
                keys: false,
            }]
        );
        drop(sender);
        assert_eq!(joined.join().unwrap(), (0, 0));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!tray.is_finished(), "the tray keeps the chat when the window goes");
        let (sender, last) = window(Arc::default(), Arc::default());
        sender.send(Out::Frame("{\"type\":\"bye\"}".to_owned())).unwrap();
        assert_eq!(tray.join().unwrap(), (0, 0));
        assert_eq!(last.join().unwrap(), (0, 0));
        assert_eq!(seen.lock().unwrap().len(), sockets + 1, "still the one socket");

        // The server restarts: the socket dropped, and the API port answers
        // 404 until the console is up. That is held only for a moment.
        *starting.lock().unwrap() = true;
        let before = seen.lock().unwrap().len();
        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Out>();
        assert_eq!(
            runtime().block_on(client("_ndchat_test", NdChat::Open, Some(&mut receiver), |_| true)),
            (404, 0)
        );
        std::thread::sleep(Duration::from_secs(6));
        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Out>();
        assert_eq!(
            runtime().block_on(client("_ndchat_test", NdChat::Open, Some(&mut receiver), |_| true)),
            (404, 0)
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 2,
            "a 404 right after the socket dropped is asked again after a moment"
        );
        *starting.lock().unwrap() = false;

        let run = |token: &str| {
            enrollment::store_token(token, &device_id, &api);
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Out>();
            runtime().block_on(client("_ndchat_test", NdChat::Open, Some(&mut receiver), |_| true))
        };
        assert_eq!(run("revoked-token"), (403, 0));
        let before = seen.lock().unwrap().len();
        assert_eq!(run("revoked-token"), (403, 0), "asked again right away");
        assert_eq!(seen.lock().unwrap().len(), before, "the refusal is answered without a second upgrade");
        // An older server's API port answers 401 (L526): held for a long
        // wait, not for a moment, and a new token asks again at once.
        assert_eq!(run("old-server-token"), (401, 0));
        assert_eq!(seen.lock().unwrap().len(), before + 1, "a new token asks the server at once");
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(run("old-server-token"), (401, 0));
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 1,
            "401 is held past the short hold of other refusals"
        );
        let before = seen.lock().unwrap().len();
        assert_eq!(run("busy-token"), (503, 0));
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(run("busy-token"), (503, 0));
        assert_eq!(seen.lock().unwrap().len(), before + 2, "a 503 is held only for a moment");
        assert_eq!(run("chat-off-token"), (CHAT_OFF, 450), "503 chat_off with Retry-After");
        assert_eq!(run("busy-token"), (503, 0), "a 503 without chat_off is no chat_off");
        assert_eq!(run("closing-token"), (CHAT_OFF, 600), "an open socket closed with 1008 chat_off");
        // L539: the server closes an open socket whose credential ended.
        assert_eq!(
            run("revoked-while-open-token"),
            (403, 0),
            "a close with 4403 token_refused is a 403, not a drop"
        );
        let before = seen.lock().unwrap().len();
        assert_eq!(run("revoked-while-open-token"), (403, 0));
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "held like a refused upgrade: no quick tries against the server"
        );
        assert_eq!(run("starting-token"), (503, 5), "503 starting carries its Retry-After");

        enrollment::clear_token();
        let before = seen.lock().unwrap().len();
        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Out>();
        let status =
            runtime().block_on(client("_ndchat_test", NdChat::Open, Some(&mut receiver), |_| true));
        assert_eq!(status, (NO_TOKEN, 0));
        assert_eq!(seen.lock().unwrap().len(), before, "no socket without a token");

        for (key, value) in kept {
            LocalConfig::set_option(key, value);
        }
    }
}
