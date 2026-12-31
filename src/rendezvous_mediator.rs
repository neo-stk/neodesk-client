use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};

use uuid::Uuid;

use hbb_common::{
    allow_err,
    anyhow::{self, bail},
    config::{
        self, keys::*, option2bool, use_ws, Config, CONNECT_TIMEOUT, REG_INTERVAL, RENDEZVOUS_PORT,
    },
    futures::{executor::block_on, future::join_all},
    log,
    protobuf::Message as _,
    proxy::Proxy,
    rendezvous_proto::*,
    sleep,
    socket_client::{self, connect_tcp, is_ipv4, new_direct_udp_for, new_udp_for},
    tokio::{
        self, select,
        sync::{mpsc, Mutex},
        time::interval,
    },
    udp::FramedSocket,
    AddrMangle, IntoTargetAddr, ResultType, Stream, TargetAddr,
};

use crate::{
    check_port,
    id_server_udp::{has_new_id, may_confirm, LastAnswer, LastKey, NewId, Next, Replies},
    server::{check_zombie, new as new_server, ConnectionMeta, ServerPtr},
};

type Message = RendezvousMessage;

const FAST_RETRY_TIMEOUT: u64 = 3_000;
/// How long the ID server has to answer over TCP about this device's ID.
const CONFIRM_TIMEOUT: u64 = 8_000;
/// How long it has of that to start the key exchange.
const EXCHANGE_TIMEOUT: u64 = if cfg!(test) { 500 } else { 5_000 };
/// How often it is asked at most.
const CONFIRM_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 });
/// How long another answer to a RegisterPk can follow UUID_MISMATCH when the
/// server can't be asked.
const OTHER_ANSWER_TIME: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3_000 });
/// How often a server that answers with an error of its own is asked to move
/// the Companion's device, and the wait in between.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const MOVE_TRIES: usize = 5;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const MOVE_RETRY_WAIT: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 3 });

fn reconnect_wait(elapsed: Duration, timeout_ms: u64) -> Duration {
    Duration::from_millis(timeout_ms).saturating_sub(elapsed)
}

/// Asks the servers once to move the device they know by Desktop's ID to
/// the Companion's own ID, after the Companion took it
/// ([`crate::onboard::settle_companion_id`], neodeskapp/neodesk#616). The
/// request carries the Companion's key, and a server moves a device only
/// when it holds that key for the old ID: the device keeps its name,
/// folder, policies and token, and Desktop's device under that ID stays
/// Desktop's. A server that can't be reached is asked again next time. One
/// with an error of its own is asked again right away: once the new ID is
/// registered, it can't move the old device there any more.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn move_companion_device(servers: &[String]) {
    let option = crate::onboard::OPTION_COMPANION_MOVED_FROM;
    let from = Config::get_option(option);
    if from.is_empty() {
        return;
    }
    let id = Config::get_id();
    let mut answered = true;
    if from != id {
        let pk = Config::get_key_pair().1;
        let uuid = hbb_common::get_uuid();
        for host in servers {
            let mut result = ask_to_move_device(host, &from, &id, &uuid, &pk).await;
            for _ in 1..MOVE_TRIES {
                if !matches!(result, Ok(register_pk_response::Result::SERVER_ERROR)) {
                    break;
                }
                tokio::time::sleep(MOVE_RETRY_WAIT).await;
                result = ask_to_move_device(host, &from, &id, &uuid, &pk).await;
            }
            match result {
                Ok(result) => {
                    answered &= result != register_pk_response::Result::SERVER_ERROR;
                    log::info!("{host} answered the move of device {from} to {id}: {result:?}");
                }
                Err(err) => {
                    answered = false;
                    log::warn!("Could not ask {host} to move device {from} to {id}: {err}");
                }
            }
        }
    }
    if answered {
        Config::set_option(option.to_owned(), "".to_owned());
    }
}

/// `RegisterPk` with `old_id`: the server's ID change, proved by the key.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn ask_to_move_device(
    host: &str,
    from: &str,
    id: &str,
    uuid: &[u8],
    pk: &[u8],
) -> ResultType<register_pk_response::Result> {
    let register_pk = RegisterPk {
        old_id: from.to_owned(),
        id: id.to_owned(),
        uuid: uuid.to_vec().into(),
        pk: pk.to_vec().into(),
        ..Default::default()
    };
    match ask_over_tcp(host, register_pk, Some(CONNECT_TIMEOUT)).await? {
        Some(answer) => Ok(answer),
        None => bail!("no key exchange"),
    }
}

/// The server's answer to `register_pk` over a connection of its own:
/// encrypted with its key when it starts the key exchange within `exchange`
/// ms, and None when it doesn't. Without `exchange` it isn't encrypted.
async fn ask_over_tcp(
    host: &str,
    register_pk: RegisterPk,
    exchange: Option<u64>,
) -> ResultType<Option<register_pk_response::Result>> {
    let host = check_port(host, RENDEZVOUS_PORT);
    let mut conn = connect_tcp(host, CONNECT_TIMEOUT).await?;
    if let Some(ms) = exchange {
        let key = crate::get_key(true).await;
        match hbb_common::timeout(ms, crate::secure_tcp(&mut conn, &key)).await {
            Ok(done) => done?,
            Err(_) => return Ok(None),
        }
    }
    let mut msg_out = Message::new();
    msg_out.set_register_pk(register_pk);
    conn.send(&msg_out).await?;
    match crate::common::get_next_nonkeyexchange_msg(&mut conn, None).await {
        Some(Message {
            union: Some(rendezvous_message::Union::RegisterPkResponse(rpr)),
            ..
        }) => Ok(Some(
            // An answer this version doesn't know is a refusal, not an error
            // that passes
            rpr.result
                .enum_value()
                .unwrap_or(register_pk_response::Result::INVALID_ID_FORMAT),
        )),
        _ => bail!("no answer"),
    }
}

/// How this device asks the server about its ID: encrypted with the server's
/// key, or without encryption when it has none.
async fn confirm_exchange() -> Option<u64> {
    let key = crate::get_key(true).await;
    crate::common::get_rs_pk(&key).map(|_| EXCHANGE_TIMEOUT)
}

/// This device's RegisterPk for `id`, as a move from `old_id` if there is one.
fn register_pk_of(old_id: &str, id: &str) -> RegisterPk {
    RegisterPk {
        old_id: old_id.to_owned(),
        id: id.to_owned(),
        uuid: hbb_common::get_uuid().into(),
        pk: Config::get_key_pair().1.into(),
        no_register_device: Config::no_register_device(),
        ..Default::default()
    }
}

/// Whether the ID server at `host`, asked over TCP, turns this device down
/// under `id` (UUID_MISMATCH). None when it can't be asked: it takes no
/// registration over TCP, or has no key exchange. False when it isn't reached.
async fn mismatch_confirmed(host: &str, id: &str) -> Option<bool> {
    use register_pk_response::Result as Answer;
    let exchange = confirm_exchange().await;
    let asked = ask_over_tcp(host, register_pk_of("", id), exchange);
    match hbb_common::timeout(CONFIRM_TIMEOUT, asked).await {
        Ok(Ok(Some(Answer::UUID_MISMATCH))) => Some(true),
        // It takes no registration over TCP
        Ok(Ok(Some(Answer::NOT_SUPPORT))) if exchange.is_none() => None,
        Ok(Ok(Some(_))) => Some(false),
        Ok(Ok(None)) => None,
        failed => {
            log::warn!("Could not ask {host} about this device's ID: {failed:?}");
            Some(false)
        }
    }
}

/// Whether the ID server at `host`, asked over TCP, has this device under `new`
/// and no longer under `old`.
async fn new_id_confirmed(host: &str, old: &str, new: &str) -> bool {
    let exchange = confirm_exchange().await;
    let mut answers = Vec::new();
    for id in [old, new] {
        let asked = ask_over_tcp(host, register_pk_of(id, id), exchange);
        match hbb_common::timeout(CONFIRM_TIMEOUT, asked).await {
            Ok(Ok(Some(answer))) => answers.push(answer),
            failed => {
                log::warn!("Could not ask {host} about the ID {id}: {failed:?}");
                return false;
            }
        }
    }
    has_new_id(answers[0], answers[1])
}

/// Asks the server about this device's ID, beside the loop that reads its
/// messages. The loop gets the result (`new_ids`).
/// `again` is for a server that couldn't be asked just before: only the time
/// for another answer counts.
fn look_into_id(host: String, said: NewId, again: bool, new_ids: mpsc::UnboundedSender<NewId>) {
    static LAST: [std::sync::Mutex<Option<Instant>>; 2] =
        [std::sync::Mutex::new(None), std::sync::Mutex::new(None)];
    let last = &LAST[matches!(said, NewId::Given { .. }) as usize];
    let interval = if again { OTHER_ANSWER_TIME } else { CONFIRM_INTERVAL };
    if !may_confirm(&mut last.lock().unwrap(), Instant::now(), interval) {
        return;
    }
    tokio::spawn(async move {
        let other_answer = Instant::now() + OTHER_ANSWER_TIME;
        let result = match said {
            NewId::Another { not, .. } => {
                let asked = if again { None } else { mismatch_confirmed(&host, &not).await };
                match asked {
                    Some(true) => NewId::Another { not, confirmed: true },
                    Some(false) => return,
                    None => {
                        tokio::time::sleep_until(other_answer.into()).await;
                        NewId::Another { not, confirmed: false }
                    }
                }
            }
            NewId::Given { old, new } => {
                if !new_id_confirmed(&host, &old, &new).await {
                    log::warn!("The ID {new} isn't confirmed by {host}");
                    return;
                }
                NewId::Given { old, new }
            }
        };
        new_ids.send(result).ok();
    });
}

/// The meta of a connection the ID server at `rendezvous` brought: peer to
/// peer until a relay takes it (create_relay_connection).
fn connection_meta(
    control_permissions: Option<ControlPermissions>,
    controlled_context: Option<ControlledContext>,
    rendezvous: &str,
) -> ConnectionMeta {
    ConnectionMeta {
        control_permissions,
        controlled_context,
        relay_uuid: None,
        audit_via: Some(hbb_common::audit::Via {
            route: hbb_common::audit::Route::P2p,
            rendezvous: rendezvous.to_owned(),
            relay: String::new(),
        }),
        is_kcp: false,
        nd_signed_id: Vec::new(),
        nd_caller_handshake: Vec::new(),
        nd_takes_turns: false,
    }
}

lazy_static::lazy_static! {
    static ref SOLVING_PK_MISMATCH: Mutex<String> = Default::default();
    static ref LAST_MSG: Mutex<(SocketAddr, Instant)> = Mutex::new((SocketAddr::new([0; 4].into(), 0), Instant::now()));
    static ref LAST_RELAY_MSG: Mutex<Option<(SocketAddr, String, Instant)>> = Default::default();
}
static SHOULD_EXIT: AtomicBool = AtomicBool::new(false);
static MANUAL_RESTARTED: AtomicBool = AtomicBool::new(false);
static SENT_REGISTER_PK: AtomicBool = AtomicBool::new(false);
pub(crate) static NEEDS_DEPLOY: AtomicBool = AtomicBool::new(false);
/// Whether the last round of connecting failed with a proxy set that can't be
/// used ([`proxy_unusable`]). The window asks for it over IPC.
pub(crate) static PROXY_UNUSABLE: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "android")]
static NOTIFIED_NEEDS_DEPLOY: AtomicBool = AtomicBool::new(false);
/// The last register_pk while the device is awaiting deployment.
static LAST_NOT_DEPLOYED_REGISTER: std::sync::Mutex<Option<Instant>> =
    std::sync::Mutex::new(None);
/// Since when the server has answered NOT_DEPLOYED.
static NOT_DEPLOYED_SINCE: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// register_pk retry interval (ms) while the device is awaiting deployment:
/// every few seconds at first, so an approval shows at once, slower when
/// nobody approves it (hbbs_http::enrollment::approval_retry).
fn deploy_retry_interval() -> i64 {
    let waiting = NOT_DEPLOYED_SINCE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|t| t.elapsed())
        .unwrap_or_default();
    crate::hbbs_http::enrollment::approval_retry(waiting).as_millis() as i64
}

/// Sends the next register_pk without waiting for the retry: the device was
/// approved, or the server asked for the key.
pub(crate) fn register_now() {
    *LAST_NOT_DEPLOYED_REGISTER
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

fn not_deployed_register_due() -> bool {
    LAST_NOT_DEPLOYED_REGISTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|t| (t.elapsed().as_millis() as i64) >= deploy_retry_interval())
        .unwrap_or(true)
}

// Single source of truth for the "awaiting deployment" backoff. The server has
// already told us this device is not in its db; until the operator runs
// `rustdesk --deploy --token <api_token>` there is no point re-running the
// register path more often than deploy_retry_interval(). Gating in the timer
// loops (rather than only inside register_pk) also avoids the
// last_register_sent / fails / latency / UDP-rebind churn the loop would
// otherwise spin on while no response ever comes back.
/// Punches in flight: each holds a socket of its own and waits up to `CONNECT_TIMEOUT` for the
/// peer, and neither request behind them needs authentication, anyone who knows this id can ask
/// hbbs to have us open one. A place is given up the moment the peer's session is up, so it
/// stands for that wait and nothing past it: the places turn over on their own, within
/// `CONNECT_TIMEOUT` and the few seconds a punch's phases add to it, and at the limit an arrival
/// is declined rather than an older punch cut short. Declined is the listen alone, never the
/// reply: that carries the WebRTC answer and the v6 address as well, and those go on without a
/// v4 punch.
///
/// Two pools, so that neither transport pays for the other's crowd: a connection costs a place in
/// each, the controller's preferred request punching UDP and its TCP fallback request punching
/// TCP, and the transports that lose the race hold theirs for the whole wait.
struct PunchPool {
    places: AtomicUsize,
    max: usize,
}

/// UDP over v4 and v6. A request that carries a v6 address costs two, until the one the peer
/// does not use times out.
static UDP_PUNCHES: PunchPool = PunchPool::new(32);
/// The TCP punch's listener, and the LAN listen a FetchLocalAddr opens, which is that listener
/// again.
static TCP_PUNCHES: PunchPool = PunchPool::new(32);

impl PunchPool {
    const fn new(max: usize) -> Self {
        Self {
            places: AtomicUsize::new(0),
            max,
        }
    }

    fn take(&'static self) -> Option<PunchSlot> {
        self.places
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then(|| n + 1)
            })
            .ok()
            .map(|_| PunchSlot(self))
    }

    /// For a request that punches over both, v4 first: at the last place it is then the v6
    /// punch that goes without, whatever order the two listens start in - v4 is the one the
    /// peer can count on, v6 the one it may have no route for.
    fn take_pair(&'static self, v4: bool, v6: bool) -> (Option<PunchSlot>, Option<PunchSlot>) {
        let v4 = v4.then(|| self.take()).flatten();
        let v6 = v6.then(|| self.take()).flatten();
        (v4, v6)
    }
}

/// One of a pool's places, given back on drop.
pub(crate) struct PunchSlot(&'static PunchPool);

impl Drop for PunchSlot {
    fn drop(&mut self) {
        self.0.places.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A declined punch is one line a minute, carrying the number it stands for, for the same
/// reason: the peer decides how often it asks.
const PUNCH_LOG_INTERVAL: Duration = Duration::from_secs(60);

fn throttled_punch_warn(message: &'static str, max: usize) {
    static LAST: std::sync::Mutex<Option<(Instant, &'static str)>> =
        std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let due = match *last {
        Some((t, m)) if m == message => t.elapsed() >= PUNCH_LOG_INTERVAL,
        _ => true,
    };
    if due {
        *last = Some((Instant::now(), message));
        log::warn!("{}: {} punches already in flight", message, max);
    }
}

async fn deploy_register_throttled() -> bool {
    if !NEEDS_DEPLOY.load(Ordering::SeqCst) {
        return false;
    }
    !not_deployed_register_due()
}

#[cfg(target_os = "android")]
fn notify_android_needs_deploy() {
    if NOTIFIED_NEEDS_DEPLOY.load(Ordering::SeqCst) {
        return;
    }
    let event = serde_json::json!({ "name": "android_needs_deploy" }).to_string();
    if matches!(
        crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, event),
        Some(true)
    ) {
        NOTIFIED_NEEDS_DEPLOY.store(true, Ordering::SeqCst);
    }
}

#[cfg(target_os = "android")]
pub(crate) fn reset_needs_deploy_notification() {
    NEEDS_DEPLOY.store(false, Ordering::SeqCst);
    NOTIFIED_NEEDS_DEPLOY.store(false, Ordering::SeqCst);
}

/// Whether the log should say now that no server is set, `no_server`
/// telling whether that is so: once when it starts, not on every look
/// while no server is set (first start, before an invite or pairing).
fn says_no_server(said: &mut bool, no_server: bool) -> bool {
    let say = no_server && !*said;
    *said = no_server;
    say
}

/// An answer over a second late is no latency sample, and `start_udp` drops it. It is an answer
/// all the same: while no latency is published for the host it is taken as a sample of that
/// second, or a device whose answers all take longer never shows as ready, and keeps "Change
/// ID" disabled, while it is registered and reachable.
fn late_answer_latency(latency: i64, published: i64) -> i64 {
    if latency > 1_000_000 && published <= 0 {
        1_000_000
    } else {
        latency
    }
}

#[derive(Clone)]
pub struct RendezvousMediator {
    addr: TargetAddr<'static>,
    host: String,
    host_prefix: String,
    keep_alive: i32,
    /// Set while the server's messages come over UDP: where [`look_into_id`]
    /// sends its result.
    nd_udp: Option<mpsc::UnboundedSender<NewId>>,
    nd_last_key: LastKey,
    nd_last_answer: LastAnswer,
}

impl RendezvousMediator {
    pub fn restart() {
        SHOULD_EXIT.store(true, Ordering::SeqCst);
        MANUAL_RESTARTED.store(true, Ordering::SeqCst);
        log::info!("server restart");
    }

    pub async fn start_all() {
        // The lasting response state goes back in force before any
        // connection (response/mod.rs)
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        crate::response::start();
        crate::test_nat_type();
        if config::is_outgoing_only() {
            loop {
                sleep(1.).await;
            }
        }
        crate::hbbs_http::sync::start();
        // Before the first registration: a new version on trial notes when
        // the server took it
        #[cfg(any(target_os = "linux", windows))]
        if crate::is_server() {
            crate::updater::headless::start();
        }
        // Desktop's updater leaves NeoDesk Headless out, which has its own
        #[cfg(target_os = "windows")]
        if !crate::headless::ENABLED && crate::platform::is_installed() && crate::is_server() {
            crate::updater::start_auto_update();
        }
        check_zombie();
        let server = new_server();
        if config::option2bool("stop-service", &Config::get_option("stop-service")) {
            crate::test_rendezvous_server();
        }
        let server_cloned = server.clone();
        tokio::spawn(async move {
            direct_server(server_cloned).await;
        });
        #[cfg(target_os = "android")]
        let start_lan_listening = true;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let start_lan_listening = crate::platform::is_installed();
        if start_lan_listening {
            std::thread::spawn(move || {
                allow_err!(super::lan::start_listening());
            });
        }
        scrap::codec::test_av1();
        register_now();
        // Whether the log already says that no server is set
        let mut said_no_server = false;
        let mut reach = Reach::default();
        loop {
            let timeout = Arc::new(RwLock::new(CONNECT_TIMEOUT));
            let conn_start_time = Instant::now();
            let failed = Arc::new(AtomicBool::new(false));
            *SOLVING_PK_MISMATCH.lock().await = "".to_owned();
            if !reach.is_out() {
                Config::reset_online();
            }
            if Config::get_socks().is_none() {
                PROXY_UNUSABLE.store(false, Ordering::SeqCst);
            }
            // The Companion has no pause (onboard/companion.rs)
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            crate::onboard::companion::lift_pause();
            // Desktop installed with SERVER= takes that server once
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            crate::onboard::companion::apply_server_preset();
            // The Companion of an invite names its server in its file
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            crate::onboard::companion::follow_server();
            if !config::option2bool("stop-service", &Config::get_option("stop-service"))
                && !crate::platform::installing_service()
            {
                let mut futs = Vec::new();
                let servers = Config::get_rendezvous_servers();
                if servers.is_empty() {
                    Config::reset_online();
                    if says_no_server(&mut said_no_server, true) {
                        log::info!(
                            "No rendezvous server is configured yet; the device can't be reached by ID until an invite, a pairing code or the settings give it one"
                        );
                    }
                    sleep(5.).await;
                    continue;
                }
                says_no_server(&mut said_no_server, false);
                // Before the move, which can wait: a restart meanwhile counts
                SHOULD_EXIT.store(false, Ordering::SeqCst);
                MANUAL_RESTARTED.store(false, Ordering::SeqCst);
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                move_companion_device(&servers).await;
                for host in servers.clone() {
                    let server = server.clone();
                    let timeout = timeout.clone();
                    let failed = failed.clone();
                    futs.push(tokio::spawn(async move {
                        if let Err(err) = Self::start(server, host).await {
                            failed.store(true, Ordering::SeqCst);
                            #[cfg(target_os = "macos")]
                            if crate::platform::is_host_unreachable_error(&err) {
                                // An update can briefly invalidate the app's Local Network policy.
                                *timeout.write().unwrap() = FAST_RETRY_TIMEOUT;
                            }
                            let err = format!("rendezvous mediator error: {err}");
                            // When user reboot, there might be below error, waiting too long
                            // (CONNECT_TIMEOUT 18s) will make user think there is bug
                            if err.contains("10054") || err.contains("11001") {
                                // No such host is known. (os error 11001)
                                // An existing connection was forcibly closed by the remote host. (os error 10054): also happens for UDP
                                *timeout.write().unwrap() = FAST_RETRY_TIMEOUT;
                            }
                            log::error!("{err}");
                        }
                        // SHOULD_EXIT here is to ensure once one exits, the others also exit.
                        SHOULD_EXIT.store(true, Ordering::SeqCst);
                    }));
                }
                join_all(futs).await;
            } else {
                server.write().unwrap().close_connections();
            }
            let failed = failed.load(Ordering::SeqCst) && !MANUAL_RESTARTED.load(Ordering::SeqCst);
            reach.tried(failed, config::get_online_state() > 0);
            Config::reset_online();
            if reach.is_out() {
                for host in Config::get_rendezvous_servers() {
                    Config::update_latency(&host, -1);
                }
            }
            // After the online state, since looking up the proxy's name can take a while
            PROXY_UNUSABLE.store(
                failed && proxy_unusable(Config::get_socks()).await,
                Ordering::SeqCst,
            );
            let timeout = *timeout.read().unwrap();
            if !MANUAL_RESTARTED.load(Ordering::SeqCst) {
                let remaining = reconnect_wait(conn_start_time.elapsed(), timeout);
                if !remaining.is_zero() {
                    tokio::time::sleep(remaining).await;
                }
            } else {
                // https://github.com/rustdesk/rustdesk/issues/12233
                sleep(0.033).await;
            }
        }
    }

    fn get_host_prefix(host: &str) -> String {
        host.split(".")
            .next()
            .map(|x| {
                if x.parse::<i32>().is_ok() {
                    host.to_owned()
                } else {
                    x.to_owned()
                }
            })
            .unwrap_or(host.to_owned())
    }

    pub async fn start_udp(server: ServerPtr, host: String) -> ResultType<()> {
        let host = check_port(&host, RENDEZVOUS_PORT);
        log::info!("start udp: {host}");
        let (mut socket, mut addr) = new_udp_for(&host, CONNECT_TIMEOUT).await?;
        let (new_ids, mut looked_into) = mpsc::unbounded_channel();
        let mut rz = Self {
            addr: addr.clone(),
            host: host.clone(),
            host_prefix: Self::get_host_prefix(&host),
            keep_alive: crate::DEFAULT_KEEP_ALIVE,
            nd_udp: Some(new_ids),
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        let mut replies = Replies::new(&addr);

        let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
        const MIN_REG_TIMEOUT: i64 = 3_000;
        const MAX_REG_TIMEOUT: i64 = 30_000;
        let mut reg_timeout = MIN_REG_TIMEOUT;
        const MAX_FAILS1: i64 = 2;
        const MAX_FAILS2: i64 = 4;
        const DNS_INTERVAL: i64 = 60_000;
        let mut fails = 0;
        let mut last_register_resp: Option<Instant> = None;
        let mut last_register_sent: Option<Instant> = None;
        let mut last_dns_check = Instant::now();
        let mut old_latency = 0;
        let mut ema_latency = 0;
        loop {
            let mut update_latency = || {
                last_register_resp = Some(Instant::now());
                fails = 0;
                reg_timeout = MIN_REG_TIMEOUT;
                let mut latency = last_register_sent
                    .map(|x| x.elapsed().as_micros() as i64)
                    .unwrap_or(0);
                last_register_sent = None;
                latency = late_answer_latency(latency, old_latency);
                if latency < 0 || latency > 1_000_000 {
                    return;
                }
                if ema_latency == 0 {
                    ema_latency = latency;
                } else {
                    ema_latency = latency / 30 + (ema_latency * 29 / 30);
                    latency = ema_latency;
                }
                let mut n = latency / 5;
                if n < 3000 {
                    n = 3000;
                }
                if (latency - old_latency).abs() > n || old_latency <= 0 {
                    Config::update_latency(&host, latency);
                    log::debug!("Latency of {}: {}ms", host, latency as f64 / 1000.);
                    old_latency = latency;
                }
            };
            select! {
                n = socket.next() => {
                    match n {
                        Some(Ok((bytes, from))) => {
                            if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                                // Also finds the server's further addresses
                                match replies.take(&from, msg, Instant::now()) {
                                    Next::Handle(msgs) => {
                                        for msg in msgs {
                                            rz.handle_resp(msg.union, Sink::Framed(&mut socket, &addr), &server, &mut update_latency).await?;
                                        }
                                    }
                                    Next::Ask(checks) => {
                                        // A network that is gone shows at the next registration
                                        for check in &checks {
                                            Sink::Framed(&mut socket, &addr).send(check).await.ok();
                                        }
                                    }
                                }
                            } else {
                                log::debug!("Non-protobuf message bytes received: {:?}", bytes);
                            }
                        },
                        Some(Err(e)) => bail!("Failed to receive next: {}", e),  // maybe socks5 tcp disconnected
                        None => {
                            bail!("Socket receive none. Maybe socks5 server is down.");
                        },
                    }
                },
                Some(new_id) = looked_into.recv() => {
                    rz.take_new_id(new_id, Sink::Framed(&mut socket, &addr)).await?;
                }
                _ = timer.tick() => {
                    if SHOULD_EXIT.load(Ordering::SeqCst) {
                        break;
                    }
                    // The server already told us this device is not deployed. Skip
                    // the whole register / fails / latency / UDP-rebind path until
                    // deploy_retry_interval() elapses, otherwise the loop spins every
                    // few seconds (log spam + misapplied network-recovery rebind)
                    // until the operator runs `rustdesk --deploy`.
                    if deploy_register_throttled().await {
                        continue;
                    }
                    let now = Some(Instant::now());
                    let expired = last_register_resp.map(|x| x.elapsed().as_millis() as i64 >= REG_INTERVAL).unwrap_or(true);
                    let timeout = last_register_sent.map(|x| x.elapsed().as_millis() as i64 >= reg_timeout).unwrap_or(false);
                    // temporarily disable exponential backoff for android before we add wakeup trigger to force connect in android
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if crate::using_public_server() { // only turn on this for public server, may help DDNS self-hosting user.
                        if timeout && reg_timeout < MAX_REG_TIMEOUT {
                            reg_timeout += MIN_REG_TIMEOUT;
                        }
                    }
                    if timeout || (last_register_sent.is_none() && expired) {
                        if timeout {
                            fails += 1;
                            if fails >= MAX_FAILS2 {
                                Config::update_latency(&host, -1);
                                old_latency = 0;
                                if last_dns_check.elapsed().as_millis() as i64 > DNS_INTERVAL {
                                    // in some case of network reconnect (dial IP network),
                                    // old UDP socket not work any more after network recover
                                    if let Some((s, new_addr)) = socket_client::rebind_udp_for(&rz.host).await? {
                                        socket = s;
                                        rz.addr = new_addr.clone();
                                        addr = new_addr;
                                        replies = Replies::new(&addr);
                                    }
                                    last_dns_check = Instant::now();
                                }
                            } else if fails >= MAX_FAILS1 {
                                Config::update_latency(&host, 0);
                                old_latency = 0;
                            }
                            for check in &replies.unanswered(Instant::now()) {
                                Sink::Framed(&mut socket, &addr).send(check).await?;
                            }
                        }
                        rz.register_peer(Sink::Framed(&mut socket, &addr)).await?;
                        last_register_sent = now;
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    async fn handle_resp(
        &mut self,
        msg: Option<rendezvous_message::Union>,
        sink: Sink<'_>,
        server: &ServerPtr,
        update_latency: &mut impl FnMut(),
    ) -> ResultType<()> {
        // The server then wants a fresh proof of the security chip
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if self
            .nd_last_answer
            .registers_anew(msg.as_ref(), (Instant::now(), std::time::SystemTime::now()))
        {
            crate::hbbs_http::attestation::note_registered();
        }
        match msg {
            Some(rendezvous_message::Union::RegisterPeerResponse(rpr)) => {
                update_latency();
                if rpr.request_pk {
                    log::info!("request_pk received from {}", self.host);
                    // The server also asks for the key on its own the moment
                    // the device is approved: answer at once
                    register_now();
                    self.register_pk(sink).await?;
                }
            }
            Some(rendezvous_message::Union::RegisterPkResponse(rpr)) => {
                update_latency();
                crate::hbbs_http::neodesk::note_register_pk_answer(rpr.result.enum_value().ok());
                #[cfg(any(target_os = "linux", windows))]
                let asked = self.nd_last_key.waits();
                let turned_down = self.nd_last_key.answer(rpr.result.enum_value().ok());
                match rpr.result.enum_value() {
                    Ok(register_pk_response::Result::OK) => {
                        Config::set_key_confirmed(true);
                        Config::set_host_key_confirmed(&self.host_prefix, true);
                        *SOLVING_PK_MISMATCH.lock().await = "".to_owned();
                        NEEDS_DEPLOY.store(false, Ordering::SeqCst);
                        *NOT_DEPLOYED_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        #[cfg(target_os = "android")]
                        reset_needs_deploy_notification();
                    }
                    Ok(register_pk_response::Result::UUID_MISMATCH) => {
                        match self.nd_udp.clone() {
                            None => self.handle_uuid_mismatch(sink).await?,
                            Some(new_ids) if turned_down => {
                                let not = Config::get_id();
                                let said = NewId::Another { not, confirmed: false };
                                let again = self.nd_last_key != LastKey::TurnedDown(0);
                                look_into_id(self.host.clone(), said, again, new_ids);
                            }
                            Some(_) => {}
                        }
                    }
                    Ok(register_pk_response::Result::NOT_DEPLOYED) => {
                        if !NEEDS_DEPLOY.load(Ordering::SeqCst) {
                            log::warn!("Server requires deployment. Run `rustdesk --deploy --token <api_token>` on this device.");
                        }
                        NEEDS_DEPLOY.store(true, Ordering::SeqCst);
                        NOT_DEPLOYED_SINCE
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert_with(Instant::now);
                        // Clear key_confirmed so the UI reflects the truth: this device is
                        // not currently registered. Covers the case where an online device
                        // was deleted by an admin while running. An unconfirmed key already
                        // keeps the online state from ready (get_online_state); the latency
                        // stays, since the loop writes it again only when it changes, and
                        // -1 would read "can't reach the server" after the approval.
                        Config::set_key_confirmed(false);
                        Config::set_host_key_confirmed(&self.host_prefix, false);
                        #[cfg(target_os = "android")]
                        notify_android_needs_deploy();
                    }
                    Ok(register_pk_response::Result::NOT_SUPPORT) => {
                        self.handle_key_refused();
                    }
                    _ => {
                        hbb_common::throttled_log!(
                            Duration::from_secs(600),
                            warn,
                            "{} did not take this device's key: {:?}",
                            self.host,
                            rpr.result
                        );
                    }
                }
                // Only here: over UDP the answer is the ID server's (Replies),
                // and it is one to a RegisterPk this loop sent. A restart of the
                // loop waits for nothing until it sends its own, and the move of
                // a Companion's device asks on a connection of its own
                #[cfg(any(target_os = "linux", windows))]
                crate::updater::headless::note_answer(asked, rpr.result.enum_value().ok());
                if rpr.keep_alive > 0 {
                    self.keep_alive = rpr.keep_alive * 1000;
                    log::info!("keep_alive: {}ms", self.keep_alive);
                }
            }
            Some(rendezvous_message::Union::PunchHole(ph)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(rz.handle_punch_hole(ph, server).await);
                });
            }
            Some(rendezvous_message::Union::RequestRelay(rr)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(rz.handle_request_relay(rr, server).await);
                });
            }
            Some(rendezvous_message::Union::FetchLocalAddr(fla)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(rz.handle_intranet(fla, server).await);
                });
            }
            // The ID server asks for a sealed heartbeat now; it carries
            // nothing, the answer says what to do
            Some(rendezvous_message::Union::NdHeartbeatNow(_)) => {
                crate::hbbs_http::sync::nudge();
            }
            Some(rendezvous_message::Union::PeerDiscovery(pd)) => {
                let old = Config::get_id();
                if let Some(new) = id_change(&pd, &old) {
                    let given = NewId::Given { old, new };
                    match &self.nd_udp {
                        Some(new_ids) => {
                            look_into_id(self.host.clone(), given, false, new_ids.clone())
                        }
                        None => self.take_new_id(given, sink).await?,
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn start_tcp(server: ServerPtr, host: String) -> ResultType<()> {
        let host = check_port(&host, RENDEZVOUS_PORT);
        log::info!("start tcp: {}", hbb_common::websocket::check_ws(&host));
        let mut conn = connect_tcp(host.clone(), CONNECT_TIMEOUT).await?;
        // With a proxy set, this went through it
        PROXY_UNUSABLE.store(false, Ordering::SeqCst);
        let key = crate::get_key(true).await;
        crate::secure_tcp(&mut conn, &key).await?;
        let mut rz = Self {
            addr: conn.local_addr().into_target_addr()?,
            host: host.clone(),
            host_prefix: Self::get_host_prefix(&host),
            keep_alive: crate::DEFAULT_KEEP_ALIVE,
            nd_udp: None,
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
        let mut last_register_sent: Option<Instant> = None;
        let mut last_recv_msg = Instant::now();
        // we won't support connecting to multiple rendzvous servers any more, so we can use a global variable here.
        Config::set_host_key_confirmed(&rz.host_prefix, false);
        loop {
            let mut update_latency = || {
                let latency = last_register_sent
                    .map(|x| x.elapsed().as_micros() as i64)
                    .unwrap_or(0);
                Config::update_latency(&host, latency);
                log::debug!("Latency of {}: {}ms", host, latency as f64 / 1000.);
            };
            select! {
                res = conn.next() => {
                    last_recv_msg = Instant::now();
                    let bytes = res.ok_or_else(|| anyhow::anyhow!("Rendezvous connection is reset by the peer"))??;
                    if bytes.is_empty() {
                        // After fixing frequent register_pk, for websocket, nginx need to set proxy_read_timeout to more than 60 seconds, eg: 120s
                        // https://serverfault.com/questions/1060525/why-is-my-websocket-connection-gets-closed-in-60-seconds
                        conn.send_bytes(bytes::Bytes::new()).await?;
                        continue; // heartbeat
                    }
                    let msg = Message::parse_from_bytes(&bytes)?;
                    rz.handle_resp(msg.union, Sink::Stream(&mut conn), &server, &mut update_latency).await?
                }
                _ = timer.tick() => {
                    if SHOULD_EXIT.load(Ordering::SeqCst) {
                        break;
                    }
                    // https://www.emqx.com/en/blog/mqtt-keep-alive
                    if last_recv_msg.elapsed().as_millis() as u64 > rz.keep_alive as u64 * 3 / 2 {
                        bail!("Rendezvous connection is timeout");
                    }
                    if (!Config::get_key_confirmed() ||
                        !Config::get_host_key_confirmed(&rz.host_prefix)) &&
                        last_register_sent.map(|x| x.elapsed().as_millis() as i64).unwrap_or(REG_INTERVAL) >= REG_INTERVAL {
                        rz.register_pk(Sink::Stream(&mut conn)).await?;
                        last_register_sent = Some(Instant::now());
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn start(server: ServerPtr, host: String) -> ResultType<()> {
        log::info!("start rendezvous mediator of {}", host);
        //If the investment agent type is http or https, then tcp forwarding is enabled.
        if (cfg!(debug_assertions) && option_env!("TEST_TCP").is_some())
            || Config::is_proxy()
            || use_ws()
            || crate::is_udp_disabled()
        {
            Self::start_tcp(server, host).await
        } else {
            Self::start_udp(server, host).await
        }
    }

    async fn handle_request_relay(&self, rr: RequestRelay, server: ServerPtr) -> ResultType<()> {
        if let Err(err) = crate::common::check_relay_uuid(&rr.uuid) {
            hbb_common::throttled_log!(Duration::from_secs(60), warn, "Relay request ignored: {}", err);
            return Ok(());
        }
        let addr = AddrMangle::decode(&rr.socket_addr);
        if repeats_last_relay(&mut *LAST_RELAY_MSG.lock().await, addr, &rr.uuid, Instant::now()) {
            return Ok(());
        }
        let meta = connection_meta(
            rr.control_permissions.into_option(),
            rr.controlled_context.into_option(),
            &self.host,
        );

        self.create_relay(
            rr.socket_addr.into(),
            rr.relay_server,
            rr.uuid,
            server,
            rr.secure,
            false,
            Default::default(),
            meta,
        )
        .await
    }

    async fn create_relay(
        &self,
        socket_addr: Vec<u8>,
        relay_server: String,
        uuid: String,
        server: ServerPtr,
        secure: bool,
        initiate: bool,
        socket_addr_v6: bytes::Bytes,
        meta: ConnectionMeta,
    ) -> ResultType<()> {
        let peer_addr = AddrMangle::decode(&socket_addr);
        log::info!(
            "create_relay requested from {:?}, relay_server: {}, uuid: {}, secure: {}",
            peer_addr,
            relay_server,
            uuid,
            secure,
        );

        let mut socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;

        let mut msg_out = Message::new();
        msg_out.set_relay_response(device_relay_response(
            socket_addr.clone(),
            &uuid,
            &relay_server,
            initiate,
            socket_addr_v6,
        ));
        socket.send(&msg_out).await?;
        crate::create_relay_connection(
            server,
            relay_server,
            uuid,
            peer_addr,
            secure,
            is_ipv4(&self.addr),
            self.with_turns(meta),
        )
        .await;
        Ok(())
    }

    /// The meta of a connection over the relay or IPv6. While the server's
    /// messages come over UDP its login tries take turns (login_turns.rs).
    fn with_turns(&self, meta: ConnectionMeta) -> ConnectionMeta {
        ConnectionMeta {
            nd_takes_turns: self.nd_udp.is_some(),
            ..meta
        }
    }

    /// Whether IPv6 is offered to the caller: over UDP not while there are
    /// rules about addresses. IPv4 and the relay remain.
    fn takes_ipv6(&self) -> bool {
        self.nd_udp.is_none() || !crate::server::has_address_rules()
    }

    async fn handle_intranet(&self, fla: FetchLocalAddr, server: ServerPtr) -> ResultType<()> {
        let addr = AddrMangle::decode(&fla.socket_addr);
        let last = *LAST_MSG.lock().await;
        *LAST_MSG.lock().await = (addr, Instant::now());
        // skip duplicate punch hole messages
        if last.0 == addr && last.1.elapsed().as_millis() < 100 {
            return Ok(());
        }
        let peer_addr_v6 = hbb_common::AddrMangle::decode(&fla.socket_addr_v6);
        let relay_server = self.get_relay_server(fla.relay_server.clone());
        let relay = use_ws() || Config::is_proxy() || relay_only();
        let mut socket_addr_v6 = Default::default();
        let meta = connection_meta(
            fla.control_permissions.clone().into_option(),
            fla.controlled_context.clone().into_option(),
            &self.host,
        );
        if peer_addr_v6.port() > 0 && !relay && self.takes_ipv6() {
            socket_addr_v6 = start_ipv6(
                peer_addr_v6,
                addr,
                server.clone(),
                self.with_turns(meta.clone()),
                UDP_PUNCHES.take(),
            )
            .await;
        }
        if is_ipv4(&self.addr) && !relay && !config::is_disable_tcp_listen() {
            if let Err(err) = self
                .handle_intranet_(
                    fla.clone(),
                    server.clone(),
                    relay_server.clone(),
                    socket_addr_v6.clone(),
                    meta.clone(),
                )
                .await
            {
                log::debug!("Failed to handle intranet: {:?}, will try relay", err);
            } else {
                return Ok(());
            }
        }
        let uuid = Uuid::new_v4().to_string();
        self.create_relay(
            fla.socket_addr.into(),
            relay_server,
            uuid,
            server,
            true,
            true,
            socket_addr_v6,
            meta,
        )
        .await
    }

    async fn handle_intranet_(
        &self,
        fla: FetchLocalAddr,
        server: ServerPtr,
        relay_server: String,
        socket_addr_v6: bytes::Bytes,
        meta: ConnectionMeta,
    ) -> ResultType<()> {
        let peer_addr = AddrMangle::decode(&fla.socket_addr);
        log::debug!("Handle intranet from {:?}", peer_addr);
        // The listen this opens waits for the peer like a TCP punch and is declined like one; the
        // caller then relays, as it does when the listen fails for any other reason.
        let Some(slot) = TCP_PUNCHES.take() else {
            throttled_punch_warn("declined a LAN listen", TCP_PUNCHES.max);
            bail!("no place among the punches in flight");
        };
        let mut socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
        let local_addr = socket.local_addr();
        // we saw invalid local_addr while using proxy, local_addr.ip() == "::1"
        let local_addr: SocketAddr =
            format!("{}:{}", local_addr.ip(), local_addr.port()).parse()?;
        let mut msg_out = Message::new();
        msg_out.set_local_addr(LocalAddr {
            id: Config::get_id(),
            socket_addr: AddrMangle::encode(peer_addr).into(),
            local_addr: AddrMangle::encode(local_addr).into(),
            relay_server,
            version: crate::common::PROTOCOL_VERSION.to_owned(),
            socket_addr_v6,
            ..Default::default()
        });
        let bytes = msg_out.write_to_bytes()?;
        socket.send_raw(bytes).await?;
        crate::accept_connection(server.clone(), socket, peer_addr, true, meta, slot).await;
        Ok(())
    }

    async fn handle_punch_hole(&self, ph: PunchHole, server: ServerPtr) -> ResultType<()> {
        let mut peer_addr = AddrMangle::decode(&ph.socket_addr);
        let last = *LAST_MSG.lock().await;
        *LAST_MSG.lock().await = (peer_addr, Instant::now());
        // skip duplicate punch hole messages
        if last.0 == peer_addr && last.1.elapsed().as_millis() < 100 {
            return Ok(());
        }
        let peer_addr_v6 = hbb_common::AddrMangle::decode(&ph.socket_addr_v6);
        let relay = use_ws() || Config::is_proxy() || ph.force_relay || relay_only();
        let mut socket_addr_v6 = Default::default();
        let meta = connection_meta(
            ph.control_permissions.into_option(),
            ph.controlled_context.into_option(),
            &self.host,
        );
        // Whether the v4 legs relay is known here, and decides whether a v4 place is taken at
        // all: the relay branch below runs the whole session, and a place held across it would
        // let ordinary relay traffic use the pool up.
        let relay_v4 = ph.nat_type.enum_value() == Ok(NatType::SYMMETRIC)
            || Config::get_nat_type() == NatType::SYMMETRIC as i32
            || relay
            || (config::is_disable_tcp_listen() && ph.udp_port <= 0);
        let punch_udp = !relay_v4 && ph.udp_port > 0;
        let punch_tcp = !relay_v4 && ph.udp_port <= 0;
        let punch_v6 = peer_addr_v6.port() > 0 && !relay && self.takes_ipv6();
        let (slot_udp, slot_v6) = UDP_PUNCHES.take_pair(punch_udp, punch_v6);
        let slot_tcp = punch_tcp.then(|| TCP_PUNCHES.take()).flatten();
        if punch_v6 {
            socket_addr_v6 = start_ipv6(
                peer_addr_v6,
                peer_addr,
                server.clone(),
                self.with_turns(meta.clone()),
                slot_v6,
            )
            .await;
        }
        let relay_server = self.get_relay_server(ph.relay_server);
        // for ensure, websocket go relay directly
        if relay_v4 {
            let uuid = Uuid::new_v4().to_string();
            return self
                .create_relay(
                    ph.socket_addr.into(),
                    relay_server,
                    uuid,
                    server,
                    true,
                    true,
                    socket_addr_v6.clone(),
                    meta,
                )
                .await;
        }
        use hbb_common::protobuf::Enum;
        let nat_type = NatType::from_i32(Config::get_nat_type()).unwrap_or(NatType::UNKNOWN_NAT);
        let msg_punch = PunchHoleSent {
            socket_addr: ph.socket_addr,
            id: Config::get_id(),
            relay_server,
            nat_type: nat_type.into(),
            version: crate::common::PROTOCOL_VERSION.to_owned(),
            socket_addr_v6,
            ..Default::default()
        };
        if ph.udp_port > 0 {
            peer_addr.set_port(ph.udp_port as u16);
            self.punch_udp_hole(peer_addr, server, msg_punch, meta, slot_udp)
                .await?;
            return Ok(());
        }
        log::debug!("Punch tcp hole to {:?}", peer_addr);
        let mut socket = {
            let socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
            let local_addr = socket.local_addr();
            // key important here for punch hole to tell my gateway incoming peer is safe.
            // it can not be async here, because local_addr can not be reused, we must close the connection before use it again.
            allow_err!(socket_client::connect_tcp_local(peer_addr, Some(local_addr), 30).await);
            socket
        };
        let mut msg_out = Message::new();
        msg_out.set_punch_hole_sent(msg_punch);
        let bytes = msg_out.write_to_bytes()?;
        socket.send_raw(bytes).await?;
        // The reply went out above: declined is the listen alone, so the controller's TCP attempt
        // meets nothing and its v6 one goes on.
        let Some(slot) = slot_tcp else {
            throttled_punch_warn("declined a TCP punch", TCP_PUNCHES.max);
            return Ok(());
        };
        crate::accept_connection(server.clone(), socket, peer_addr, true, meta, slot).await;
        Ok(())
    }

    async fn punch_udp_hole(
        &self,
        peer_addr: SocketAddr,
        server: ServerPtr,
        msg_punch: PunchHoleSent,
        meta: ConnectionMeta,
        slot: Option<PunchSlot>,
    ) -> ResultType<()> {
        let mut msg_out = Message::new();
        msg_out.set_punch_hole_sent(msg_punch);
        let (socket, addr) = new_direct_udp_for(&self.host).await?;
        let data = msg_out.write_to_bytes()?;
        socket.send_to(&data, addr).await?;
        // The reply is out, and with it the v6 address: declined is the listen alone, and the
        // socket goes at once - a declined request is not worth one kept for its resends, and the
        // controller re-asks on its own.
        let Some(slot) = slot else {
            throttled_punch_warn("declined a UDP punch", UDP_PUNCHES.max);
            return Ok(());
        };
        let socket_cloned = socket.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let tm = (hbb_common::time_based_rand() % 20 + 10) as f32 / 1000.;
                hbb_common::sleep(tm).await;
                socket.send_to(&data, addr).await.ok();
            }
        });
        udp_nat_listen(
            socket_cloned.clone(),
            peer_addr,
            peer_addr,
            server,
            meta,
            slot,
        )
        .await?;
        Ok(())
    }

    async fn register_pk(&mut self, socket: Sink<'_>) -> ResultType<()> {
        // Throttle register_pk when the device is awaiting deployment: server
        // already told us we're not in its db; sending more often than every
        // deploy_retry_interval() is wasted traffic until the operator runs
        // `rustdesk --deploy --token <api_token>`.
        if NEEDS_DEPLOY.load(Ordering::SeqCst) {
            if !not_deployed_register_due() {
                return Ok(());
            }
            *LAST_NOT_DEPLOYED_REGISTER
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        } else {
            register_now();
        }
        let mut msg_out = Message::new();
        let pk = Config::get_key_pair().1;
        let uuid = hbb_common::get_uuid();
        let id = Config::get_id();
        msg_out.set_register_pk(RegisterPk {
            id,
            uuid: uuid.into(),
            pk: pk.into(),
            no_register_device: Config::no_register_device(),
            ..Default::default()
        });
        socket.send(&msg_out).await?;
        self.nd_last_key.sent();
        SENT_REGISTER_PK.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// NOT_SUPPORT: a NeoDesk server keeps another key for this ID, or keeps
    /// the device out. The device standing tells Home and the tray
    /// (note_register_pk_answer); the key no longer counts as confirmed, so
    /// every registration offers it again until an administrator approves it.
    fn handle_key_refused(&self) {
        hbb_common::throttled_log!(
            Duration::from_secs(600),
            warn,
            "{} refused this device's key: it keeps another key for ID {} or keeps the device out",
            self.host,
            Config::get_id()
        );
        Config::set_key_confirmed(false);
        Config::set_host_key_confirmed(&self.host_prefix, false);
    }

    /// Takes another ID, when this device still has the one it was about.
    async fn take_new_id(&mut self, new_id: NewId, socket: Sink<'_>) -> ResultType<()> {
        match new_id {
            NewId::Another { not, confirmed } => {
                if Config::get_id() != not {
                    return Ok(());
                }
                let sure = if confirmed { Some(true) } else { self.nd_last_key.no_other_answer() };
                match sure {
                    Some(true) => self.handle_uuid_mismatch(socket).await?,
                    Some(false) => self.register_pk(socket).await?,
                    None => {} // another answer of the server came meanwhile
                }
            }
            NewId::Given { old, new } => {
                if Config::get_id() == old {
                    log::info!("The console changed this device's ID to {new}");
                    Config::set_key_confirmed(false);
                    Config::set_id(&new);
                }
            }
        }
        Ok(())
    }

    async fn handle_uuid_mismatch(&mut self, socket: Sink<'_>) -> ResultType<()> {
        {
            let mut solving = SOLVING_PK_MISMATCH.lock().await;
            if solving.is_empty() || *solving == self.host {
                log::info!("UUID_MISMATCH received from {}", self.host);
                Config::set_key_confirmed(false);
                Config::update_id();
                self.nd_last_key = Default::default();
                *solving = self.host.clone();
            } else {
                return Ok(());
            }
        }
        self.register_pk(socket).await
    }

    async fn register_peer(&mut self, socket: Sink<'_>) -> ResultType<()> {
        let solving = SOLVING_PK_MISMATCH.lock().await;
        if !(solving.is_empty() || *solving == self.host) {
            return Ok(());
        }
        drop(solving);
        if !Config::get_key_confirmed() || !Config::get_host_key_confirmed(&self.host_prefix) {
            log::info!(
                "register_pk of {} due to key not confirmed",
                self.host_prefix
            );
            return self.register_pk(socket).await;
        }
        let id = Config::get_id();
        log::trace!(
            "Register my id {:?} to rendezvous server {:?}",
            id,
            self.addr,
        );
        let mut msg_out = Message::new();
        let serial = Config::get_serial();
        msg_out.set_register_peer(RegisterPeer {
            id,
            serial,
            ..Default::default()
        });
        socket.send(&msg_out).await?;
        Ok(())
    }

    fn get_relay_server(&self, provided_by_rendezvous_server: String) -> String {
        let mut relay_server = Config::get_option("relay-server");
        if relay_server.is_empty() {
            relay_server = provided_by_rendezvous_server;
        }
        if relay_server.is_empty() {
            relay_server = crate::increase_port(&self.host, 1);
        }
        relay_server
    }
}

fn get_direct_port() -> i32 {
    let mut port = Config::get_option("direct-access-port")
        .parse::<i32>()
        .unwrap_or(0);
    if port <= 0 {
        port = RENDEZVOUS_PORT + 2;
    }
    port
}

/// The RelayResponse this computer sends to signal for a relay it joins or
/// starts. It never carries a caller secret (NeoDesk, A279): signal mints
/// that for the controller alone and clears any a device puts in.
fn device_relay_response(
    socket_addr: Vec<u8>,
    uuid: &str,
    relay_server: &str,
    initiate: bool,
    socket_addr_v6: bytes::Bytes,
) -> RelayResponse {
    let mut rr = RelayResponse {
        socket_addr: socket_addr.into(),
        version: crate::common::PROTOCOL_VERSION.to_owned(),
        socket_addr_v6,
        ..Default::default()
    };
    if initiate {
        rr.uuid = uuid.to_owned();
        rr.relay_server = relay_server.to_owned();
        rr.set_id(Config::get_id());
    }
    rr.nd_caller_secret.clear();
    rr
}

/// Whether this computer takes every connection through the relay: the
/// Companion does (A279), so that each caller has a relay session the server
/// can vouch for. It answers a punch hole and a LAN request with a relay of
/// its own and keeps no direct listener.
fn relay_only() -> bool {
    // An isolated device too: its firewall lets only the servers through
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::response::isolated() {
        return true;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        crate::onboard::relay_only()
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        false
    }
}

async fn direct_server(server: ServerPtr) {
    let mut listener = None;
    let mut port = 0;
    loop {
        let disabled = !option2bool(
            OPTION_DIRECT_SERVER,
            &Config::get_option(OPTION_DIRECT_SERVER),
        ) || option2bool("stop-service", &Config::get_option("stop-service"))
            || relay_only();
        if !disabled && listener.is_none() {
            port = get_direct_port();
            match hbb_common::tcp::listen_any(port as _).await {
                Ok(l) => {
                    listener = Some(l);
                    log::info!(
                        "Direct server listening on: {:?}",
                        listener.as_ref().map(|l| l.local_addr())
                    );
                }
                Err(err) => {
                    // to-do: pass to ui
                    log::error!(
                        "Failed to start direct server on port: {}, error: {}",
                        port,
                        err
                    );
                    loop {
                        if port != get_direct_port() {
                            break;
                        }
                        sleep(1.).await;
                    }
                }
            }
        }
        if let Some(l) = listener.as_mut() {
            if disabled || port != get_direct_port() {
                log::info!("Exit direct access listen");
                listener = None;
                continue;
            }
            if let Ok(Ok((stream, addr))) = hbb_common::timeout(1000, l.accept()).await {
                stream.set_nodelay(true).ok();
                log::info!("direct access from {}", addr);
                let local_addr = stream
                    .local_addr()
                    .unwrap_or(Config::get_any_listen_addr(true));
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(
                        crate::server::create_tcp_connection(
                            server,
                            hbb_common::Stream::from(stream, local_addr),
                            addr,
                            false,
                            ConnectionMeta::default(), // Direct connections don't have server-side user context.
                        )
                        .await
                    );
                });
            } else {
                sleep(0.1).await;
            }
        } else {
            sleep(1.).await;
        }
    }
}

enum Sink<'a> {
    Framed(&'a mut FramedSocket, &'a TargetAddr<'a>),
    Stream(&'a mut Stream),
}

impl Sink<'_> {
    async fn send(self, msg: &Message) -> ResultType<()> {
        match self {
            Sink::Framed(socket, addr) => socket.send(msg, addr.to_owned()).await,
            Sink::Stream(stream) => stream.send(msg).await,
        }
    }
}

async fn start_ipv6(
    peer_addr_v6: SocketAddr,
    peer_addr_v4: SocketAddr,
    server: ServerPtr,
    meta: ConnectionMeta,
    slot: Option<PunchSlot>,
) -> bytes::Bytes {
    // Declining leaves the v4 path to carry the connection, as it already does wherever this
    // machine has no public IPv6 address.
    let Some(slot) = slot else {
        throttled_punch_warn("declined an IPv6 punch", UDP_PUNCHES.max);
        return Default::default();
    };
    crate::test_ipv6().await;
    if let Some((socket, local_addr_v6)) = crate::get_ipv6_socket().await {
        let server = server.clone();
        tokio::spawn(async move {
            allow_err!(
                udp_nat_listen(
                    socket.clone(),
                    peer_addr_v6,
                    peer_addr_v4,
                    server,
                    meta,
                    slot
                )
                .await
            );
        });
        return local_addr_v6;
    }
    Default::default()
}

async fn udp_nat_listen(
    socket: Arc<tokio::net::UdpSocket>,
    peer_addr: SocketAddr,
    peer_addr_v4: SocketAddr,
    server: ServerPtr,
    meta: ConnectionMeta,
    slot: PunchSlot,
) -> ResultType<()> {
    let tm = Instant::now();
    let socket_cloned = socket.clone();
    let func = async {
        socket.connect(peer_addr).await?;
        let res = crate::punch_udp(socket.clone(), true).await?;
        let stream = crate::kcp_stream::KcpStream::accept(
            socket,
            Duration::from_millis(CONNECT_TIMEOUT as _),
            res,
        )
        .await?;
        // The KCP session is up: from here it is a connection like any other and the connection
        // layer's own limits apply to it, so the place goes back for the next punch.
        drop(slot);
        let meta = ConnectionMeta {
            is_kcp: true,
            ..meta
        };
        let (kcp, stream) = stream;
        let ended = crate::server::create_tcp_connection(server, stream, peer_addr_v4, true, meta).await;
        // The connection's stream is closed; its last bytes may still be on their way
        kcp.finish().await;
        ended
    };
    func.await.map_err(|e: anyhow::Error| {
        anyhow::anyhow!(
            "Stop listening on {:?} for remote {peer_addr} with KCP, {:?} elapsed: {e}",
            socket_cloned.local_addr(),
            tm.elapsed()
        )
    })?;
    Ok(())
}

// When config is not yet synced from root, register_pk may have already been sent with a new generated pk.
// After config sync completes, the pk may change. This struct detects pk changes and triggers
// a re-registration by setting key_confirmed to false.
// NOTE:
// This only corrects PK registration for the current ID. If root uses a non-default mac-generated ID,
// this does not resolve the multi-ID issue by itself.
pub struct CheckIfResendPk {
    pk: Option<Vec<u8>>,
}
impl CheckIfResendPk {
    pub fn new() -> Self {
        Self {
            pk: Config::get_cached_pk(),
        }
    }
}
impl Drop for CheckIfResendPk {
    fn drop(&mut self) {
        if SENT_REGISTER_PK.load(Ordering::SeqCst) && Config::get_cached_pk() != self.pk {
            Config::set_key_confirmed(false);
            log::info!("Set key_confirmed to false due to pk changed, will resend register_pk");
        }
    }
}

/// The new ID when `discovery` is the console's ID change for the device
/// with `my_id`. IDs follow the server's rule: 6 to 16 letters, digits, `_`
/// or `-`.
fn id_change(discovery: &PeerDiscovery, my_id: &str) -> Option<String> {
    let id = discovery.id.trim();
    let valid = (6..=16).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (discovery.cmd == "change_id" && !my_id.is_empty() && discovery.misc == my_id && id != my_id && valid)
        .then(|| id.to_owned())
}

/// Whether a relay request is the last one once more, and remembers it. The
/// address alone doesn't tell: a caller over WebSocket is announced without
/// its port, so all its requests that arrive at once share one.
fn repeats_last_relay(
    last: &mut Option<(SocketAddr, String, Instant)>,
    addr: SocketAddr,
    uuid: &str,
    now: Instant,
) -> bool {
    let repeats = last.as_ref().map_or(false, |(a, u, at)| {
        *a == addr && u == uuid && now.duration_since(*at) < Duration::from_millis(100)
    });
    *last = Some((addr, uuid.to_owned(), now));
    repeats
}

/// Whether `conf` is a proxy that can't be used: its address is not valid or
/// its name doesn't resolve. Off the async threads, as the lookup blocks.
async fn proxy_unusable(conf: Option<config::Socks5Server>) -> bool {
    let Some(conf) = conf else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        // from_conf looks up only a SOCKS5 proxy's name, proxy_addrs that of
        // an HTTP one
        match Proxy::from_conf(&conf, None) {
            Ok(proxy) => block_on(proxy.proxy_addrs()).is_err(),
            Err(_) => true,
        }
    })
    .await
    .unwrap_or(false)
}

/// Whether the servers can be reached, over the rounds of connecting to
/// them. The UDP loop finds that out by itself while it runs; over TCP,
/// WebSocket or a proxy a round ends with the failure, and without this the
/// app would say "Connecting" for as long as nothing answers.
#[derive(Default)]
struct Reach {
    failures: u32,
}

impl Reach {
    /// A round ended: whether it failed, and whether it was connected before.
    fn tried(&mut self, failed: bool, was_online: bool) {
        self.failures = match (failed, was_online) {
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => self.failures.saturating_add(1),
        };
    }

    /// Not after the first failure: a connection that just broke is usually
    /// back with the next round.
    fn is_out(&self) -> bool {
        self.failures > 1
    }
}

#[cfg(test)]
mod proxy_unusable_tests {
    use super::{config::Socks5Server, proxy_unusable, tokio};

    #[tokio::test]
    async fn only_a_proxy_without_a_usable_address_is_unusable() {
        assert!(!proxy_unusable(None).await);
        for (proxy, unusable) in [
            // Whether something answers there is not asked
            ("127.0.0.1:1", false),
            ("socks5://127.0.0.1:1", false),
            ("http://127.0.0.1:1", false),
            // .invalid never resolves (RFC 6761)
            ("socks5://proxy.invalid:1080", true),
            ("http://proxy.invalid:3128", true),
            ("https://proxy.invalid", true),
            ("ftp://127.0.0.1:21", true),
            ("socks5://", true),
        ] {
            let conf = Socks5Server {
                proxy: proxy.to_owned(),
                ..Default::default()
            };
            assert_eq!(proxy_unusable(Some(conf)).await, unusable, "{proxy}");
        }
    }
}

#[cfg(test)]
mod retry_delay_tests {
    use super::{reconnect_wait, Duration, FAST_RETRY_TIMEOUT};

    #[test]
    fn fast_reconnect_waits_for_the_rest_of_the_interval() {
        assert_eq!(
            reconnect_wait(Duration::from_millis(2500), FAST_RETRY_TIMEOUT),
            Duration::from_millis(500)
        );
        assert_eq!(
            reconnect_wait(Duration::from_millis(3100), FAST_RETRY_TIMEOUT),
            Duration::ZERO
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_same_relay_request_is_a_repeat() {
        use super::{repeats_last_relay, Duration, Instant};
        let (mut last, now) = (None, Instant::now());
        // A caller over WebSocket: every request comes from port 0
        let caller = "10.0.0.7:0".parse().unwrap();
        assert!(!repeats_last_relay(&mut last, caller, "one", now));
        assert!(!repeats_last_relay(&mut last, caller, "two", now));
        assert!(repeats_last_relay(&mut last, caller, "two", now));
        let other = "10.0.0.8:0".parse().unwrap();
        assert!(!repeats_last_relay(&mut last, other, "two", now));
        let later = now + Duration::from_millis(100);
        assert!(!repeats_last_relay(&mut last, other, "two", later));
    }

    #[test]
    fn a_server_is_out_of_reach_from_the_second_failure_on() {
        let mut reach = super::Reach::default();
        let mut after = |failed, was_online| {
            reach.tried(failed, was_online);
            reach.is_out()
        };
        assert!(!after(true, false));
        assert!(after(true, false));
        assert!(after(true, false));
        // Connected again, then the connection breaks
        assert!(!after(true, true));
        assert!(after(true, false));
        // A restart on purpose or a pause
        assert!(!after(false, false));
        assert!(!after(true, false));
    }

    /// A computer without a server yet logged an error every 5 seconds
    /// until it got one; the log says it once, and again only after a
    /// server came and went.
    #[test]
    fn no_server_is_logged_once() {
        let mut said = false;
        let looks = [true, true, true, false, false, true, true];
        let logged: Vec<bool> = looks
            .iter()
            .map(|no_server| super::says_no_server(&mut said, *no_server))
            .collect();
        assert_eq!(logged, [true, false, false, false, false, true, false]);
    }

    /// What this computer sends to signal for a relay never carries a caller
    /// secret (A279): only signal hands one out, to the controller.
    #[test]
    fn the_device_relay_response_carries_no_caller_secret() {
        let _config = crate::ipc::device_key_tests::lock();
        for initiate in [false, true] {
            let rr = super::device_relay_response(
                vec![1, 2, 3],
                "6f1c2a9e-relay",
                "relay.example.com",
                initiate,
                Default::default(),
            );
            assert!(rr.nd_caller_secret.is_empty());
            assert_eq!(rr.uuid, if initiate { "6f1c2a9e-relay" } else { "" });
        }
    }

    use super::{
        connection_meta, id_change, tokio, udp_nat_listen, Arc, IntoTargetAddr, Ordering,
        PeerDiscovery, PunchHoleSent, RendezvousMediator, RendezvousMessage, TCP_PUNCHES,
        UDP_PUNCHES,
    };

    #[test]
    fn the_consoles_id_change_names_the_new_id() {
        let change = |cmd: &str, id: &str, old: &str| PeerDiscovery {
            cmd: cmd.to_owned(),
            id: id.to_owned(),
            misc: old.to_owned(),
            ..Default::default()
        };
        let mine = "123456789";
        assert_eq!(
            id_change(&change("change_id", "office-pc_2", mine), mine).as_deref(),
            Some("office-pc_2")
        );
        assert_eq!(
            id_change(&change("change_id", "987654321", mine), mine).as_deref(),
            Some("987654321")
        );
        // For another device, already done, not an ID, or another command.
        assert_eq!(id_change(&change("change_id", "office-pc", "555555555"), mine), None);
        assert_eq!(id_change(&change("change_id", mine, mine), mine), None);
        assert_eq!(id_change(&change("change_id", "a b c d", mine), mine), None);
        assert_eq!(id_change(&change("change_id", "short", mine), mine), None);
        assert_eq!(id_change(&change("change_id", &"x".repeat(17), mine), mine), None);
        assert_eq!(id_change(&change("ping", "office-pc", mine), mine), None);
        assert_eq!(id_change(&change("change_id", "office-pc", ""), ""), None);
    }
    use hbb_common::protobuf::Message as _;
    use std::sync::Mutex;
    use crate::ipc::device_key_tests::{ConfigFilesGuard, DEVICE_KEY_TEST_LOCK};

    /// The key's confirmation and the device's standing are in the one
    /// config of the test process. The tests that answer RegisterPk take
    /// turns with each other and with every test that sets this config or
    /// puts it back as it was, or the key one of them confirms is confirmed
    /// here right after NOT_SUPPORT took it back. The config is as before
    /// afterwards.
    fn own_config() -> (ConfigFilesGuard, std::sync::MutexGuard<'static, ()>) {
        let turn = DEVICE_KEY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        (ConfigFilesGuard::new(), turn)
    }

    /// NOT_SUPPORT is the answer of a NeoDesk server that keeps another key
    /// for this ID (3.6.0-rc.4, signal/handler.go, processRegisterPk).
    #[tokio::test]
    async fn a_refused_key_no_longer_counts_as_confirmed() {
        let _config = own_config();
        use hbb_common::{
            config::Config,
            rendezvous_proto::{register_pk_response, rendezvous_message, RegisterPkResponse},
            udp::FramedSocket,
        };
        let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
        let host = socket.local_addr().unwrap();
        let target = host.into_target_addr().unwrap();
        let mut mediator = RendezvousMediator {
            addr: target.clone(),
            host: host.to_string(),
            host_prefix: "refused-key-test".to_owned(),
            keep_alive: 0,
            nd_udp: None,
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        Config::set_key_confirmed(true);
        Config::set_host_key_confirmed("refused-key-test", true);
        let answer = RendezvousMessage {
            union: Some(rendezvous_message::Union::RegisterPkResponse(
                RegisterPkResponse {
                    result: register_pk_response::Result::NOT_SUPPORT.into(),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        mediator
            .handle_resp(
                answer.union,
                super::Sink::Framed(&mut socket, &target),
                &crate::server::new_for_test(),
                &mut || {},
            )
            .await
            .unwrap();
        assert!(!Config::get_key_confirmed(), "the server does not hold this key");
        assert!(!Config::get_host_key_confirmed("refused-key-test"));
        assert!(Config::get_option(crate::hbbs_http::enrollment::OPTION_STANDING)
            .contains("refused"));
    }

    /// A computer waiting for approval gets NOT_DEPLOYED, then OK once an
    /// admin approved it. It is online from then on: the server answers, so
    /// the latency the loop measured before still holds. The loop writes the
    /// latency only when it changes (update_latency), so a -1 written for
    /// NOT_DEPLOYED stayed, and Home said "Can't reach <server>" until the
    /// next restart.
    #[tokio::test]
    async fn an_approved_computer_is_online_after_waiting_for_approval() {
        let _config = own_config();
        use hbb_common::{
            config::{self, Config},
            rendezvous_proto::{register_pk_response, rendezvous_message, RegisterPkResponse},
            udp::FramedSocket,
        };
        let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
        let host = socket.local_addr().unwrap();
        let target = host.into_target_addr().unwrap();
        let mut mediator = RendezvousMediator {
            addr: target.clone(),
            host: host.to_string(),
            host_prefix: "approval-test".to_owned(),
            keep_alive: 0,
            nd_udp: None,
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        let answer = |result: register_pk_response::Result| RendezvousMessage {
            union: Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result: result.into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        // The answer to the first register_peer measured the latency
        Config::update_latency(&host.to_string(), 11_000);
        let server = crate::server::new_for_test();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        crate::hbbs_http::attestation::forget_registration();
        mediator
            .handle_resp(
                answer(register_pk_response::Result::NOT_DEPLOYED).union,
                super::Sink::Framed(&mut socket, &target),
                &server,
                &mut || {},
            )
            .await
            .unwrap();
        assert!(config::get_online_state() <= 0, "waiting for approval is not ready");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(!crate::hbbs_http::attestation::registration_waits());
        mediator
            .handle_resp(
                answer(register_pk_response::Result::OK).union,
                super::Sink::Framed(&mut socket, &target),
                &server,
                &mut || {},
            )
            .await
            .unwrap();
        assert!(Config::get_key_confirmed());
        // The root service proves the security chip now
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(crate::hbbs_http::attestation::take_registration());
        assert!(
            config::get_online_state() > 0,
            "approved and answering: online, got {}",
            config::get_online_state()
        );
        super::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
    }

    fn message(union: hbb_common::rendezvous_proto::rendezvous_message::Union) -> RendezvousMessage {
        RendezvousMessage { union: Some(union), ..Default::default() }
    }

    fn pk_answer(result: hbb_common::rendezvous_proto::register_pk_response::Result) -> RendezvousMessage {
        use hbb_common::rendezvous_proto::{rendezvous_message::Union, RegisterPkResponse};
        message(Union::RegisterPkResponse(RegisterPkResponse {
            result: result.into(),
            ..Default::default()
        }))
    }

    /// The ID server's TCP side: encrypted with the key it gives this
    /// device, it answers each RegisterPk with what `answer` says.
    async fn tcp_server(
        answer: fn(&hbb_common::rendezvous_proto::RegisterPk) -> hbb_common::rendezvous_proto::register_pk_response::Result,
    ) -> String {
        use hbb_common::{
            config::Config,
            rendezvous_proto::{rendezvous_message::Union, KeyExchange},
            sodiumoxide::crypto::{box_, sign},
            tcp::{new_listener, Encrypt, FramedStream},
        };
        let (pk, sk) = sign::gen_keypair();
        Config::set_option("key".to_owned(), crate::encode64(pk.0));
        let listener = new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((stream, addr)) = listener.accept().await {
                let mut stream = FramedStream::from(stream, addr);
                let (our_pk, our_sk) = box_::gen_keypair();
                stream
                    .send(&message(Union::KeyExchange(KeyExchange {
                        keys: vec![sign::sign(&our_pk.0, &sk).into()],
                        ..Default::default()
                    })))
                    .await
                    .unwrap();
                while let Some(Ok(bytes)) = stream.next_timeout(3000).await {
                    match RendezvousMessage::parse_from_bytes(&bytes).unwrap().union {
                        Some(Union::KeyExchange(ex)) => {
                            stream.set_key(Encrypt::decode(&ex.keys[1], &ex.keys[0], &our_sk).unwrap())
                        }
                        Some(Union::RegisterPk(rpk)) => {
                            stream.send(&pk_answer(answer(&rpk))).await.unwrap()
                        }
                        other => panic!("unexpected {other:?}"),
                    }
                }
            }
        });
        host
    }

    /// The device's ID after `rounds` of messages from the ID server at
    /// `host`, each in answer to its last RegisterPk.
    async fn id_after(host: &str, udp: bool, rounds: Vec<Vec<RendezvousMessage>>) -> String {
        use hbb_common::{config::Config, udp::FramedSocket};
        let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap().into_target_addr().unwrap();
        let mut mediator = RendezvousMediator {
            addr: target.clone(),
            host: host.to_owned(),
            host_prefix: "id-test".to_owned(),
            keep_alive: 0,
            nd_udp: None,
            nd_last_key: super::LastKey::Open(0),
            nd_last_answer: Default::default(),
        };
        Config::set_id("111222333");
        super::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
        *super::SOLVING_PK_MISMATCH.lock().await = "".to_owned();
        let server = crate::server::new_for_test();
        for messages in rounds {
            let (new_ids, mut looked_into) = super::mpsc::unbounded_channel();
            mediator.nd_udp = udp.then_some(new_ids);
            for message in messages {
                let sink = super::Sink::Framed(&mut socket, &target);
                mediator.handle_resp(message.union, sink, &server, &mut || {}).await.unwrap();
            }
            // Ends without a result when nothing looks into it any more
            mediator.nd_udp = None;
            if let Some(new_id) = looked_into.recv().await {
                let sink = super::Sink::Framed(&mut socket, &target);
                mediator.take_new_id(new_id, sink).await.unwrap();
            }
        }
        *super::SOLVING_PK_MISMATCH.lock().await = "".to_owned();
        Config::get_id()
    }

    fn new_id_from_console() -> RendezvousMessage {
        message(hbb_common::rendezvous_proto::rendezvous_message::Union::PeerDiscovery(PeerDiscovery {
            cmd: "change_id".to_owned(),
            id: "office-pc".to_owned(),
            misc: "111222333".to_owned(),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn the_id_changes_when_the_server_confirms_it() {
        let _config = own_config();
        use hbb_common::rendezvous_proto::register_pk_response::Result as Answer;
        let mismatch = || vec![vec![pk_answer(Answer::UUID_MISMATCH)]];
        let new_id = || vec![vec![new_id_from_console()]];
        // The server has this device under its ID
        let server = tcp_server(|rpk| match rpk.old_id.as_str() {
            "" => Answer::OK,
            "111222333" => Answer::ID_EXISTS,
            _ => Answer::NOT_SUPPORT,
        })
        .await;
        assert_eq!(id_after(&server, true, mismatch()).await, "111222333");
        assert_eq!(id_after(&server, true, new_id()).await, "111222333");
        // It has another device under it, and this one under the new ID
        let server = tcp_server(|rpk| match rpk.old_id.as_str() {
            "" => Answer::UUID_MISMATCH,
            "office-pc" => Answer::ID_EXISTS,
            _ => Answer::NOT_SUPPORT,
        })
        .await;
        assert_ne!(id_after(&server, true, mismatch()).await, "111222333");
        assert_eq!(id_after(&server, true, new_id()).await, "office-pc");
        // It can't be reached now
        let nobody = "127.0.0.1:9";
        assert_eq!(id_after(nobody, true, mismatch()).await, "111222333");
        assert_eq!(id_after(nobody, true, new_id()).await, "111222333");
        // Over the encrypted connection the new ID is taken at once
        assert_eq!(id_after(nobody, false, new_id()).await, "office-pc");
    }

    /// The Companion's move to its own ID stays open while the server has an
    /// error, and is done with any other answer.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn a_companions_move_outlasts_a_server_error() {
        let _config = own_config();
        use hbb_common::{config::Config, rendezvous_proto::register_pk_response::Result as Answer};
        static ASKED: super::AtomicUsize = super::AtomicUsize::new(0);
        let option = crate::onboard::OPTION_COMPANION_MOVED_FROM;
        Config::set_id("111222333");
        Config::set_option(option.to_owned(), "office-pc".to_owned());
        let server = tcp_server(|_| Answer::SERVER_ERROR).await;
        super::move_companion_device(&[server]).await;
        assert_eq!(Config::get_option(option), "office-pc");
        // The error passes
        let server = tcp_server(|_| match ASKED.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => Answer::SERVER_ERROR,
            _ => Answer::OK,
        })
        .await;
        super::move_companion_device(&[server]).await;
        assert_eq!(Config::get_option(option), "");
        assert_eq!(ASKED.load(Ordering::SeqCst), 3);
    }

    /// What the update of NeoDesk Headless hears (updater/headless.rs): only
    /// the answer to the registration the loop itself has open.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn only_the_loops_own_registration_waits_for_an_answer() {
        let _config = own_config();
        use hbb_common::{config::Config, rendezvous_proto::register_pk_response::Result as Answer, udp::FramedSocket};
        let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap().into_target_addr().unwrap();
        let started = || RendezvousMediator {
            addr: target.clone(),
            host: target.to_string(),
            host_prefix: "waits-test".to_owned(),
            keep_alive: 0,
            nd_udp: None,
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        super::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
        let server = crate::server::new_for_test();
        let mut mediator = started();
        assert!(!mediator.nd_last_key.waits(), "it sent none yet");
        // The server answers the move of a device, after errors too
        let option = crate::onboard::OPTION_COMPANION_MOVED_FROM;
        Config::set_id("111222333");
        Config::set_option(option.to_owned(), "office-pc".to_owned());
        super::move_companion_device(&[tcp_server(|_| Answer::OK).await]).await;
        assert_eq!(Config::get_option(option), "", "the move was answered");
        assert!(!mediator.nd_last_key.waits(), "the move isn't the loop's");
        for answer in [Answer::OK, Answer::NOT_SUPPORT] {
            mediator.register_pk(super::Sink::Framed(&mut socket, &target)).await.unwrap();
            assert!(mediator.nd_last_key.waits());
            assert!(!started().nd_last_key.waits(), "a restarted loop doesn't take over the wait");
            let sink = super::Sink::Framed(&mut socket, &target);
            mediator.handle_resp(pk_answer(answer).union, sink, &server, &mut || {}).await.unwrap();
            assert!(!mediator.nd_last_key.waits(), "a second {answer:?} is to nothing");
        }
    }

    /// A cloned computer gets an ID of its own, and the others keep theirs.
    #[tokio::test]
    async fn a_server_without_a_key_exchange_gives_a_clone_its_own_id() {
        let _config = own_config();
        use hbb_common::{config::Config, rendezvous_proto::register_pk_response::Result as Answer};
        let answers = |answers: &[Answer]| answers.iter().map(|a| pk_answer(*a)).collect::<Vec<_>>();
        let turned_down = |times: usize| vec![answers(&[Answer::UUID_MISMATCH]); times];
        // A server without a key exchange: it waits for the first message and
        // takes no registration over TCP
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let plain = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((stream, addr)) = listener.accept().await {
                let mut stream = hbb_common::tcp::FramedStream::from(stream, addr);
                tokio::spawn(async move {
                    while let Some(Ok(_)) = stream.next().await {
                        stream.send(&pk_answer(Answer::NOT_SUPPORT)).await.ok();
                    }
                });
            }
        });
        for key in ["".to_owned(), crate::encode64([7u8; 32])] {
            Config::set_option("key".to_owned(), key.clone());
            assert_ne!(id_after(&plain, true, turned_down(3)).await, "111222333", "{key}");
            assert_eq!(id_after(&plain, true, turned_down(2)).await, "111222333", "{key}");
            for other in [Answer::OK, Answer::NOT_DEPLOYED] {
                let mut both = turned_down(2);
                both.push(answers(&[Answer::UUID_MISMATCH, other]));
                assert_eq!(id_after(&plain, true, both).await, "111222333", "{key}");
                let late = vec![answers(&[other, Answer::UUID_MISMATCH])];
                assert_eq!(id_after(&plain, true, late).await, "111222333", "{key}");
            }
            // It is down
            assert_eq!(id_after("127.0.0.1:9", true, turned_down(3)).await, "111222333", "{key}");
        }
        super::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
    }

    /// The next message of the device on the server's UDP socket.
    async fn from_device(
        server: &tokio::net::UdpSocket,
    ) -> (RendezvousMessage, std::net::SocketAddr) {
        let mut buf = [0u8; 4096];
        let (n, device) = hbb_common::timeout(10_000, server.recv_from(&mut buf))
            .await
            .expect("the device registers")
            .unwrap();
        (RendezvousMessage::parse_from_bytes(&buf[..n]).unwrap(), device)
    }

    /// A device that registers at `host` over UDP. Tests beside this one
    /// restart the loop; it starts anew then, as in start_all.
    fn device_at(host: String) -> tokio::task::JoinHandle<()> {
        use hbb_common::config::Config;
        // A key made just now is stored by a thread, which takes back the
        // confirmation of an answer that came sooner
        let pk = serde_json::json!(Config::get_key_pair().1);
        for _ in 0..100 {
            if serde_json::json!(Config::get())["key_pair"][1] == pk {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Config::set_key_confirmed(false);
        super::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
        tokio::spawn(async move {
            loop {
                super::SHOULD_EXIT.store(false, Ordering::SeqCst);
                let server = crate::server::new_for_test();
                RendezvousMediator::start_udp(server, host.clone()).await.ok();
            }
        })
    }

    async fn confirmed_within(ms: u64) -> bool {
        for _ in 0..ms / 50 {
            if hbb_common::config::Config::get_key_confirmed() {
                return true;
            }
            hbb_common::sleep(0.05).await;
        }
        false
    }

    #[tokio::test]
    async fn the_id_servers_answer_confirms_the_key() {
        let _config = own_config();
        use hbb_common::rendezvous_proto::register_pk_response::Result as Answer;
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let other = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let device = device_at(server.local_addr().unwrap().to_string());
        let (registration, mut address) = from_device(&server).await;
        assert!(registration.has_register_pk());
        let ok = pk_answer(Answer::OK).write_to_bytes().unwrap();
        other.send_to(&ok, address).await.unwrap();
        assert!(!confirmed_within(500).await, "the server didn't answer yet");
        let mut counts = false;
        for _ in 0..3 {
            server.send_to(&ok, address).await.unwrap();
            counts = confirmed_within(1_000).await;
            if counts {
                break;
            }
            address = from_device(&server).await.1;
        }
        assert!(counts, "the server's answer counts");
        device.abort();
    }

    #[tokio::test]
    async fn a_server_that_answers_from_another_address_keeps_its_devices() {
        let _config = own_config();
        use hbb_common::rendezvous_proto::register_pk_response::Result as Answer;
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let device = device_at(server.local_addr().unwrap().to_string());
        let answering = tokio::spawn(async move {
            loop {
                let (msg, address) = from_device(&server).await;
                let answer = if msg.has_hc() { msg } else { pk_answer(Answer::OK) };
                second.send_to(&answer.write_to_bytes().unwrap(), address).await.unwrap();
            }
        });
        assert!(confirmed_within(20_000).await, "the server confirms the key");
        answering.abort();
        device.abort();
    }

    #[test]
    fn login_tries_take_turns_while_messages_come_over_udp() {
        let mediator = |udp: bool| RendezvousMediator {
            addr: "127.0.0.1:21116".parse::<std::net::SocketAddr>().unwrap().into_target_addr().unwrap(),
            host: String::new(),
            host_prefix: String::new(),
            keep_alive: 0,
            nd_udp: udp.then(|| super::mpsc::unbounded_channel().0),
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        assert!(mediator(true).with_turns(connection_meta(None, None, "")).nd_takes_turns);
        assert!(!mediator(false).with_turns(connection_meta(None, None, "")).nd_takes_turns);
    }

    // The pools are statics and the tests run in parallel: the ones that count them take turns.
    static POOLS: Mutex<()> = Mutex::new(());

    fn pools() -> std::sync::MutexGuard<'static, ()> {
        POOLS.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn test_punch_slots_cap_and_release() {
        let _pools = pools();
        for pool in [&UDP_PUNCHES, &TCP_PUNCHES] {
            let held: Vec<_> = (0..pool.max)
                .map(|_| pool.take().expect("a place up to the limit"))
                .collect();
            assert!(pool.take().is_none(), "the limit is the limit");
            drop(held);
            assert!(pool.take().is_some(), "a place comes back on drop");
        }
    }

    #[test]
    fn a_full_udp_pool_leaves_the_tcp_places_alone() {
        let _pools = pools();
        let held: Vec<_> = (0..UDP_PUNCHES.max)
            .map(|_| UDP_PUNCHES.take().expect("a place up to the limit"))
            .collect();
        assert!(UDP_PUNCHES.take().is_none(), "the UDP pool is full");
        assert!(
            TCP_PUNCHES.take().is_some(),
            "a TCP punch must not wait on the UDP pool"
        );
        drop(held);
    }

    #[test]
    fn the_last_place_goes_to_the_v4_punch() {
        let _pools = pools();
        let held: Vec<_> = (0..UDP_PUNCHES.max - 1)
            .map(|_| UDP_PUNCHES.take().expect("a place up to the last"))
            .collect();
        let (v4, v6) = UDP_PUNCHES.take_pair(true, true);
        assert!(v4.is_some(), "the last place goes to the v4 punch");
        assert!(v6.is_none(), "and the v6 punch goes without");
        drop(held);
    }

    #[tokio::test]
    async fn a_declined_udp_punch_still_replies() {
        let _pools = pools();
        for _ in 0..UDP_PUNCHES.max {
            let _ = UDP_PUNCHES.take();
        }
        let hbbs = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = hbbs.local_addr().unwrap();
        let mediator = RendezvousMediator {
            addr: host.into_target_addr().unwrap(),
            host: host.to_string(),
            host_prefix: String::new(),
            keep_alive: 0,
            nd_udp: None,
            nd_last_key: Default::default(),
            nd_last_answer: Default::default(),
        };
        let msg_punch = PunchHoleSent {
            socket_addr_v6: bytes::Bytes::from_static(b"v6"),
            ..Default::default()
        };
        mediator
            .punch_udp_hole(
                host,
                crate::server::new_for_test(),
                msg_punch,
                connection_meta(None, None, ""),
                None,
            )
            .await
            .expect("declined is not an error, and not a listen");
        let mut buf = [0u8; 4096];
        let (n, _) = hbb_common::timeout(3000, hbbs.recv_from(&mut buf))
            .await
            .expect("the reply must reach hbbs")
            .unwrap();
        let sent = RendezvousMessage::parse_from_bytes(&buf[..n]).unwrap();
        let sent = sent.punch_hole_sent();
        assert_eq!(&sent.socket_addr_v6[..], b"v6");
    }

    #[test]
    fn a_listen_that_finds_no_peer_gives_its_place_back() {
        let _pools = pools();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let peer = silent.local_addr().unwrap();
            let before = UDP_PUNCHES.places.load(Ordering::Acquire);
            let slot = UDP_PUNCHES.take().expect("a place");
            assert_eq!(UDP_PUNCHES.places.load(Ordering::Acquire), before + 1);
            let listened = udp_nat_listen(
                Arc::new(socket),
                peer,
                peer,
                crate::server::new_for_test(),
                connection_meta(None, None, ""),
                slot,
            )
            .await;
            assert!(listened.is_err(), "no peer, no session");
            assert_eq!(
                UDP_PUNCHES.places.load(Ordering::Acquire),
                before,
                "the place must come back with the wait"
            );
        });
    }

    // Answers that all take over a second: the first has to count, or no latency is ever
    // published for the host and the device never shows as ready while it is registered.
    #[test]
    fn late_answer_counts_until_a_latency_is_published() {
        const LATE: i64 = 1_200_000;
        assert_eq!(super::late_answer_latency(LATE, 0), 1_000_000);
        assert_eq!(super::late_answer_latency(LATE, 50_000), LATE);
        assert_eq!(super::late_answer_latency(20_000, 0), 20_000);
    }
}
