//! The join and quick support flows against a small fake console.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use super::{
    caller,
    grants::Grants,
    http::{self, Http, OnboardError},
    join::{redeem_join, DeviceIdentity, ServerSettings},
    link::Console,
    support::{self, Command, SupportHost, Timing},
    Phase, SharedState, State,
};

#[derive(Debug, Clone)]
pub(super) struct Request {
    method: String,
    pub(super) path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Value,
}

impl Request {
    fn bearer(&self) -> Option<&str> {
        self.headers
            .get("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
    }
}

type Handler = dyn Fn(&Request) -> (u16, Value) + Send + Sync;

/// An HTTP server on 127.0.0.1 that answers each request with `handler`
/// and keeps every request it could read.
pub(super) struct FakeConsole {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeConsole {
    pub(super) fn start(handler: impl Fn(&Request) -> (u16, Value) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let kept = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (handler, kept) = (handler.clone(), kept.clone());
                std::thread::spawn(move || serve(stream, &*handler, &kept));
            }
        });
        Self { port, requests }
    }

    pub(super) fn console(&self) -> Console {
        Console {
            https: false,
            host: "127.0.0.1".to_owned(),
            port: Some(self.port),
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub(super) fn requests_to(&self, path: &str) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }
}

fn serve(stream: TcpStream, handler: &Handler, kept: &Mutex<Vec<Request>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    // A TLS handshake starts with 0x16; this console speaks plain HTTP only.
    match reader.fill_buf() {
        Ok(bytes) if bytes.first() != Some(&0x16) => {}
        _ => return,
    }
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    if !version.starts_with("HTTP/") {
        return;
    }
    let (method, path) = (method.to_owned(), path.to_owned());
    // Route on the path; the query (e.g. ?nonce=) is kept apart, as a real server does
    let (path, query) = match path.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (path, String::new()),
    };
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() {
            return;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let request = Request {
        method,
        path,
        query,
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    let (status, answer) = handler(&request);
    kept.lock().unwrap().push(request);
    let answer = answer.to_string();
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    )
    .ok();
    stream.flush().ok();
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn device() -> DeviceIdentity {
    DeviceIdentity {
        device_id: "123456789".to_owned(),
        uuid: "uuid-1".to_owned(),
        hostname: "reception".to_owned(),
        platform: "windows".to_owned(),
        version: "1.4.6".to_owned(),
        public_key: Some("cHVibGlj".to_owned()),
    }
}

fn server_answer() -> Value {
    json!({
        "id_server": "desk.example.com",
        "relay_server": "desk.example.com:21117",
        "api_server": "https://desk.example.com:21121",
        "key": "c2VydmVyLWtleQ==",
    })
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn join_sends_the_device_and_reads_the_answer() {
    let console = FakeConsole::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/onboard/join") if request.body["code"] == "ABCDEF23" => (
            200,
            json!({
                "success": true,
                "server": server_answer(),
                "device_token": "ab".repeat(32),
                "device": {"id": "123456789", "name": "Reception PC", "folder_id": 7},
                "console": "http://127.0.0.1",
            }),
        ),
        ("POST", "/api/onboard/join") => (404, json!({"success": false, "error": "invalid_or_expired"})),
        _ => (405, Value::Null),
    });

    let joined = block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    })
    .unwrap();
    assert_eq!(joined.server.id_server, "desk.example.com");
    assert_eq!(joined.server.key, "c2VydmVyLWtleQ==");
    assert_eq!(joined.device_token, "ab".repeat(32));
    assert_eq!(joined.device_name, "Reception PC");

    let sent = console.requests_to("/api/onboard/join");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].body,
        json!({
            "code": "ABCDEF23",
            "device_id": "123456789",
            "uuid": "uuid-1",
            "hostname": "reception",
            "platform": "windows",
            "version": "1.4.6",
            "public_key": "cHVibGlj",
        })
    );
    assert_eq!(sent[0].bearer(), None);

    let wrong = block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ZZZZZZZZ", &device(), &[]).await
    });
    assert_eq!(wrong, Err(OnboardError::InvalidOrExpired));
}

#[test]
fn a_join_refused_for_its_key_keeps_the_servers_words_and_the_invite() {
    const REASON: &str = "This computer's ID is already enrolled with another key. Ask your administrator to approve the new key or to delete the device in the console.";
    let console = FakeConsole::start(|_| {
        (
            403,
            json!({"success": false, "error": "device_refused", "message": REASON}),
        )
    });
    let err = block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    })
    .unwrap_err();

    let link = "http://127.0.0.1/join/ABCDEF23";
    let mut state = State {
        phase: Phase::JoinFailed,
        server: Some("127.0.0.1".to_owned()),
        link: Some(link.to_owned()),
        ..State::default()
    };
    state.fail(&err);
    assert_eq!(state.error.as_deref(), Some("refused"));
    assert_eq!(state.error_reason.as_deref(), Some(REASON));
    assert_eq!(state.link.as_deref(), Some(link));
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(value["errorReason"], REASON);
    assert_eq!(value["link"], link);

    state.fail(&OnboardError::Unreachable);
    assert_eq!(state.error_reason, None);
    state.fail(&err);
    state.clear_error();
    assert_eq!(state.error_reason, None);
}

/// L508: a bare code whose console (from an earlier join) no longer answers
/// on its old port is tried on the same host on the console port of 3.6.0.
/// A console without a port of its own, or already on that port, is not
/// tried elsewhere.
#[test]
fn a_known_console_on_an_old_port_is_tried_on_the_console_port() {
    let at = |https: bool, port: Option<u16>| Console {
        https,
        host: "10.10.10.74".to_owned(),
        port,
    };
    assert_eq!(
        super::moved_console(&at(false, Some(5000))),
        Some(at(false, Some(3375)))
    );
    assert_eq!(
        super::moved_console(&at(true, Some(8443))),
        Some(at(true, Some(3375)))
    );
    assert_eq!(super::moved_console(&at(false, Some(3375))), None);
    assert_eq!(super::moved_console(&at(true, None)), None);
}

/// L525: a code retried where the console moved reports the console that
/// answered, and `--join` prints that one, not the old port.
#[test]
fn a_join_on_the_moved_console_names_the_console_that_answered() {
    let old = Console {
        https: false,
        host: "10.10.10.74".to_owned(),
        port: Some(5000),
    };
    let joined = super::join::Joined {
        server: ServerSettings::default(),
        device_token: "token".to_owned(),
        device_name: String::new(),
        folder_id: None,
        console: String::new(),
    };
    let mut asked = Vec::new();
    let (got, answered) = super::redeem_at(old.clone(), false, |console| {
        asked.push(console.port);
        if console.port == Some(5000) {
            Err(OnboardError::Unreachable)
        } else {
            Ok(joined.clone())
        }
    })
    .unwrap();
    assert_eq!(asked, vec![Some(5000), Some(3375)]);
    assert_eq!(answered.port, Some(3375));
    assert_eq!(got.console, "http://10.10.10.74:3375");
    assert_eq!(
        super::joined_line(&answered, "", "525129550"),
        "This computer joined 10.10.10.74:3375. ID: 525129550"
    );

    // A console the invite named is not tried elsewhere
    let mut asked = Vec::new();
    let refused = super::redeem_at(old.clone(), true, |console| {
        asked.push(console.port);
        Err(OnboardError::Unreachable)
    });
    assert_eq!(refused.unwrap_err(), OnboardError::Unreachable);
    assert_eq!(asked, vec![Some(5000)]);

    // A console that answers is the one named
    let (_, answered) = super::redeem_at(old.clone(), false, |_| Ok(joined.clone())).unwrap();
    assert_eq!(answered, old);
    assert_eq!(
        super::joined_line(&answered, "Front desk", "1"),
        "This computer joined 10.10.10.74:5000 as Front desk. ID: 1"
    );
}

/// L524: after a join, the same code typed again with another address
/// (here one that does not answer) left the screen on "Connecting" for
/// ever: the code stayed taken and the join was refused without a word.
/// A code is taken only while its join runs.
#[test]
fn a_code_is_free_again_once_its_join_ended() {
    let first = super::JoinRun::start("L524AAAA").expect("free at first");
    assert!(
        super::JoinRun::start("L524AAAA").is_none(),
        "the same code twice at once"
    );
    // The join ended (joined): the same code may be joined again
    drop(first);
    let again = super::JoinRun::start("L524AAAA").expect("free after the join ended");
    drop(again);
}

/// L524: a console that takes the connection but never answers ends the
/// join with "Can't reach" within about 15 seconds.
#[test]
fn a_console_that_never_answers_is_unreachable_within_15_seconds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let console = Console {
        https: false,
        host: "127.0.0.1".to_owned(),
        port: Some(listener.local_addr().unwrap().port()),
    };
    let started = Instant::now();
    let result = block_on(async {
        let mut http = Http::new(console).await?;
        assert!(http.timeout <= Duration::from_secs(15), "{:?}", http.timeout);
        http.timeout = Duration::from_secs(1);
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    });
    assert_eq!(result, Err(OnboardError::Unreachable));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    drop(listener);
}

#[test]
fn a_console_that_does_not_answer_is_unreachable() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let console = Console {
        https: false,
        host: "127.0.0.1".to_owned(),
        port: Some(port),
    };
    let result = block_on(async {
        let http = Http::new(console).await?;
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    });
    assert_eq!(result, Err(OnboardError::Unreachable));
}

#[test]
fn a_link_without_http_1_never_talks_plain_http() {
    let console = FakeConsole::start(|_| (200, json!({"success": true})));
    let invite = super::link::parse(&format!(
        "neodesk://join/127.0.0.1:{}/ABCDEF23",
        console.port
    ))
    .unwrap();
    let https = invite.console.unwrap();
    assert!(https.https);
    let result = block_on(async {
        let http = Http::new(https).await?;
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    });
    assert!(result.is_err(), "{result:?}");
    // The fake console speaks plain HTTP only; it must not have seen one
    // readable request.
    assert!(console.requests().is_empty(), "{:?}", console.requests());

    let plain = super::link::parse(&format!(
        "neodesk://join/127.0.0.1:{}/ABCDEF23?http=1",
        console.port
    ))
    .unwrap();
    assert!(!plain.console.unwrap().https);
}

/// A quick support app with a password the test sets and a switch for
/// "the supporter is connected".
struct FakeHost {
    applied: Mutex<Vec<ServerSettings>>,
    grants: Mutex<Option<Grants>>,
    password: Mutex<String>,
    /// Whether the device is registered at the applied server; true by
    /// default so a test that doesn't care gets the password handed over at
    /// once, as a quickly-registering device would.
    registered: AtomicBool,
    /// How often registered() was asked, to prove it isn't asked once the
    /// password is over (an IPC round-trip for the installed Companion).
    registered_calls: AtomicUsize,
    in_session: AtomicBool,
    shut_down: AtomicBool,
    asking: Mutex<Option<String>>,
    /// The caller channel as the run set it last, and every change
    channel: Mutex<Option<caller::Channel>>,
    channel_changes: Mutex<Vec<bool>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            applied: Default::default(),
            grants: Default::default(),
            password: Default::default(),
            registered: AtomicBool::new(true),
            registered_calls: AtomicUsize::new(0),
            in_session: Default::default(),
            shut_down: Default::default(),
            asking: Default::default(),
            channel: Default::default(),
            channel_changes: Default::default(),
        }
    }
}

impl SupportHost for FakeHost {
    fn device(&self) -> DeviceIdentity {
        DeviceIdentity {
            public_key: None,
            ..device()
        }
    }

    fn apply_server(&self, server: &ServerSettings) {
        self.applied.lock().unwrap().push(server.clone());
    }

    fn set_grants(&self, grants: Grants) {
        *self.grants.lock().unwrap() = Some(grants);
    }

    fn password(&self) -> String {
        self.password.lock().unwrap().clone()
    }

    fn registered(&self) -> bool {
        self.registered_calls.fetch_add(1, Ordering::SeqCst);
        self.registered.load(Ordering::SeqCst)
    }

    fn in_session(&self) -> bool {
        self.in_session.load(Ordering::SeqCst)
    }

    fn asking(&self) -> Option<String> {
        self.asking.lock().unwrap().clone()
    }

    fn caller_channel(&self, channel: Option<caller::Channel>) {
        self.channel_changes.lock().unwrap().push(channel.is_some());
        *self.channel.lock().unwrap() = channel;
    }

    fn shut_down(&self) {
        self.shut_down.store(true, Ordering::SeqCst);
    }
}

/// The session routes of a console with one support code, ABCDEF23.
struct SupportConsole {
    fake: FakeConsole,
    ended: Arc<AtomicBool>,
}

fn support_console(device_answer: (u16, Value)) -> SupportConsole {
    support_console_with(device_answer, Duration::ZERO)
}

/// The same console, slow to answer `/end` by `end_delay`.
fn support_console_with(device_answer: (u16, Value), end_delay: Duration) -> SupportConsole {
    let ended = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new("opened".to_owned()));
    let over = ended.clone();
    let fake = FakeConsole::start(move |request| {
        let session = |status: &str| json!({"success": true, "session": {"id": "s1", "status": status}});
        if request.path == "/api/support/session/end" {
            std::thread::sleep(end_delay);
        }
        if request.path == "/api/support/redeem" {
            return if request.body["code"] == "ABCDEF23" {
                (
                    200,
                    json!({
                        "success": true,
                        "session_token": "tok",
                        "session": {"id": "s1", "status": "opened", "expires_at": "", "device_id": ""},
                        "supporter": "Mara Jensen",
                        "company": "Fernhill IT",
                        "server": server_answer(),
                        "console": "http://127.0.0.1",
                    }),
                )
            } else {
                (404, json!({"success": false, "error": "invalid_or_expired"}))
            };
        }
        // The feedback routes take the token after the end too
        if request.path == super::feedback::PATH && request.bearer() == Some("tok") {
            return match request.method.as_str() {
                "GET" => (200, feedback_form()),
                _ => (200, json!({"success": true})),
            };
        }
        if request.bearer() != Some("tok") || over.load(Ordering::SeqCst) {
            return (401, json!({"success": false, "error": "invalid_session"}));
        }
        let mut status = status.lock().unwrap();
        match request.path.as_str() {
            "/api/support/session/device" => {
                if device_answer.0 == 200 {
                    *status = "asking".to_owned();
                }
                (device_answer.0, device_answer.1.clone())
            }
            "/api/support/session/consent" => {
                *status = if request.body["allowed"] == true {
                    "allowed"
                } else {
                    "declined"
                }
                .to_owned();
                (200, session(&status))
            }
            "/api/support/session/password" => (200, json!({"success": true})),
            "/api/support/session" => (200, session(&status)),
            "/api/support/session/end" => {
                over.store(true, Ordering::SeqCst);
                (200, json!({"success": true}))
            }
            _ => (404, Value::Null),
        }
    });
    SupportConsole { fake, ended }
}

struct Running {
    state: SharedState,
    host: Arc<FakeHost>,
    commands: mpsc::Sender<Command>,
    thread: std::thread::JoinHandle<()>,
}

fn run_support(console: &SupportConsole, code: &str) -> Running {
    // A long register wait so the cap never fires in tests that don't study
    // it; FakeHost reports registered by default, so the password still goes
    // over at once.
    run_support_with(
        console,
        code,
        Timing {
            poll: Duration::from_millis(50),
            tick: Duration::from_millis(10),
            register_wait: Duration::from_secs(10),
        },
    )
}

fn run_support_with(console: &SupportConsole, code: &str, timing: Timing) -> Running {
    let state = SharedState::default();
    let host = Arc::new(FakeHost::default());
    *host.password.lock().unwrap() = "pw-1".to_owned();
    let (commands, rx) = mpsc::channel();
    let thread = std::thread::spawn({
        let (state, host, console, code) = (
            state.clone(),
            host.clone(),
            console.fake.console(),
            code.to_owned(),
        );
        move || {
            support::run(console, code, &*host, &state, &rx, timing);
        }
    });
    Running {
        state,
        host,
        commands,
        thread,
    }
}

fn passwords(console: &SupportConsole) -> Vec<Value> {
    console
        .fake
        .requests_to("/api/support/session/password")
        .into_iter()
        .map(|r| r.body["password"].clone())
        .collect()
}

#[test]
fn quick_support_reports_the_device_waits_for_consent_and_hands_over_the_password() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");

    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    let state = run.state.get();
    assert_eq!(state.supporter_name.as_deref(), Some("Mara Jensen"));
    assert_eq!(state.company.as_deref(), Some("Fernhill IT"));
    assert_eq!(state.server.as_deref(), Some("127.0.0.1"));
    // The device is reported before the app reaches the ID server.
    let device = console.fake.requests_to("/api/support/session/device");
    assert_eq!(device.len(), 1);
    assert_eq!(device[0].body["device_id"], "123456789");
    assert_eq!(device[0].body.get("public_key"), None);
    assert_eq!(run.host.applied.lock().unwrap()[0].id_server, "desk.example.com");
    // The session waits for the person: no answer and no password go out
    // on their own.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(run.state.get().phase, Phase::SupportConsent);
    assert!(console.fake.requests_to("/api/support/session/consent").is_empty());
    assert!(passwords(&console).is_empty());

    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("password", || passwords(&console) == vec![json!("pw-1")]);
    assert_eq!(run.state.get().phase, Phase::SupportWaiting);
    let consent = console.fake.requests_to("/api/support/session/consent");
    assert_eq!(consent[0].body, json!({"allowed": true, "grants": []}));
    assert_eq!(*run.host.grants.lock().unwrap(), Some(Grants::default()));

    // The same password goes over once; a new one goes again.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(passwords(&console).len(), 1);
    *run.host.password.lock().unwrap() = "pw-2".to_owned();
    wait_for("new password", || passwords(&console).len() == 2);
    assert_eq!(passwords(&console)[1], json!("pw-2"));

    run.host.in_session.store(true, Ordering::SeqCst);
    wait_for("in session", || run.state.get().phase == Phase::SupportInSession);
    assert!(!console.fake.requests_to("/api/support/session").is_empty());

    // The supporter ends the session in the console: the next poll gets 401.
    console.ended.store(true, Ordering::SeqCst);
    run.thread.join().unwrap();
    assert_eq!(run.state.get().phase, Phase::SupportEnded);
    assert_eq!(run.state.get().error, None);
    assert!(run.host.shut_down.load(Ordering::SeqCst));
    assert!(console.fake.requests_to("/api/support/session/end").is_empty());
}

/// neo-stk/neodesk-client#520: after Allow the password waits until the
/// device is registered at the applied server, so the console doesn't send
/// the supporter to connect while the device still shows offline.
#[test]
fn quick_support_holds_the_password_until_the_device_is_registered() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23"); // register wait 10s, won't cap here
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);

    // The device hasn't registered at the applied server yet.
    run.host.registered.store(false, Ordering::SeqCst);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();

    // Allow went to the console, but the password is held back while offline.
    wait_for("consent sent", || !console.fake.requests_to("/api/support/session/consent").is_empty());
    std::thread::sleep(Duration::from_millis(200));
    assert!(passwords(&console).is_empty(), "no password before the device registers");

    // Once it registers, the password goes over.
    run.host.registered.store(true, Ordering::SeqCst);
    wait_for("password after registration", || passwords(&console) == vec![json!("pw-1")]);

    // Once the password is over, the loop stops asking whether it is
    // registered (that would be a pipe round-trip every tick for the
    // installed Companion).
    std::thread::sleep(Duration::from_millis(50));
    let calls = run.host.registered_calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        run.host.registered_calls.load(Ordering::SeqCst),
        calls,
        "registered() must not be asked after the password is handed over"
    );

    console.ended.store(true, Ordering::SeqCst);
    run.thread.join().unwrap();
}

/// If the registration never comes, the password still goes over at the cap,
/// so a server that doesn't confirm behaves as it did before.
#[test]
fn quick_support_hands_over_at_the_cap_when_registration_never_comes() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support_with(
        &console,
        "ABCDEF23",
        Timing {
            poll: Duration::from_millis(50),
            tick: Duration::from_millis(10),
            register_wait: Duration::from_millis(300),
        },
    );
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);

    run.host.registered.store(false, Ordering::SeqCst);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("consent sent", || !console.fake.requests_to("/api/support/session/consent").is_empty());

    // Still not registered, but the password goes over once the wait caps.
    wait_for("password at the cap", || passwords(&console) == vec![json!("pw-1")]);
    assert!(!run.host.registered.load(Ordering::SeqCst), "handed over without registering");

    console.ended.store(true, Ordering::SeqCst);
    run.thread.join().unwrap();
}

/// The console's feedback form as the fake console sends it.
fn feedback_form() -> Value {
    json!({"success": true, "given": false, "form": {"questions": [
        {"id": "q1", "kind": "rating", "label": "How was the help?", "required": true},
        {"id": "q2", "kind": "text", "label": "Anything else?", "required": false, "long": true},
    ]}})
}

/// When the supporter's session on this computer ends (Stop session in the
/// connection manager, or the supporter leaves), quick support ends with
/// it: the window shows the end, not "waiting" again, the console hears of
/// it, and the end screen gets the console's feedback questions.
#[test]
fn quick_support_ends_with_the_session_and_asks_for_feedback() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("waiting", || run.state.get().phase == Phase::SupportWaiting);
    assert_eq!(run.state.get().session_started, None);

    run.host.in_session.store(true, Ordering::SeqCst);
    wait_for("in session", || run.state.get().phase == Phase::SupportInSession);
    assert!(run.state.get().session_started.is_some());
    // No feedback is asked for while the session runs
    assert!(console.fake.requests_to(super::feedback::PATH).is_empty());

    run.host.in_session.store(false, Ordering::SeqCst);
    wait_for("ended", || run.state.get().phase == Phase::SupportEnded);
    run.thread.join().unwrap();
    let state = run.state.get();
    assert_eq!(state.phase, Phase::SupportEnded);
    assert!(run.host.shut_down.load(Ordering::SeqCst));
    assert_eq!(console.fake.requests_to("/api/support/session/end").len(), 1);
    assert!(state.session_ended >= state.session_started);
    let asked = console.fake.requests_to(super::feedback::PATH);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].method, "GET");
    assert_eq!(asked[0].bearer(), Some("tok"));
    let ids: Vec<_> = state.feedback.iter().map(|q| q["id"].clone()).collect();
    assert_eq!(ids, vec![json!("q1"), json!("q2")]);
}

/// Quick support that ends before any session took place asks for no
/// feedback: there was nothing to rate.
#[test]
fn quick_support_without_a_session_asks_for_no_feedback() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("waiting", || run.state.get().phase == Phase::SupportWaiting);
    run.commands.send(Command::End).unwrap();
    run.thread.join().unwrap();
    assert_eq!(run.state.get().phase, Phase::SupportEnded);
    assert!(run.state.get().feedback.is_empty());
    assert!(console.fake.requests_to(super::feedback::PATH).is_empty());
}

/// The end screen shows only questions it can show, at most ten, and none
/// when the console has feedback off or already has the answers.
#[test]
fn feedback_questions_are_taken_only_from_a_good_answer() {
    use super::feedback;
    let answer = |status: u16, body: Value| http::Answer { status, body, ..Default::default() };
    let form = |questions: Value| json!({"success": true, "form": {"questions": questions}});
    let got = feedback::questions(&answer(200, form(json!([
        {"id": "a", "kind": "rating", "label": " How was it? ", "required": true},
        {"id": "b", "kind": "choice", "label": "Pick", "options": ["One", "Two", ""]},
        {"id": "c", "kind": "choice", "label": "One option only", "options": ["One"]},
        {"id": "d", "kind": "slider", "label": "Unknown kind"},
        {"id": "e", "kind": "text", "label": "   "},
        {"id": "a", "kind": "yesno", "label": "Same id again"},
        {"id": "f", "kind": "yesno", "label": "Line\u{7}break"},
    ]))));
    assert_eq!(
        got,
        vec![
            json!({"id": "a", "kind": "rating", "label": "How was it?", "required": true}),
            json!({"id": "b", "kind": "choice", "label": "Pick", "required": false, "options": ["One", "Two"]}),
            json!({"id": "f", "kind": "yesno", "label": "Linebreak", "required": false}),
        ]
    );
    let many: Vec<Value> = (0..15)
        .map(|i| json!({"id": format!("q{i}"), "kind": "yesno", "label": "x"}))
        .collect();
    assert_eq!(feedback::questions(&answer(200, form(json!(many)))).len(), 10);
    let one = json!([{"id": "a", "kind": "yesno", "label": "x"}]);
    assert!(feedback::questions(&answer(404, json!({"success": false, "error": "feedback_off"}))).is_empty());
    assert!(feedback::questions(&answer(401, form(one.clone()))).is_empty());
    let mut given = form(one);
    given["given"] = json!(true);
    assert!(feedback::questions(&answer(200, given)).is_empty());
}

/// The answers go out only for the console's questions and as their kind
/// needs; a required question without an answer sends nothing.
#[test]
fn feedback_answers_fit_the_questions() {
    use super::feedback;
    let questions = vec![
        json!({"id": "stars", "kind": "rating", "label": "x", "required": true}),
        json!({"id": "note", "kind": "text", "label": "x", "required": false, "long": true}),
        json!({"id": "pick", "kind": "choice", "label": "x", "required": false, "options": ["A", "B"]}),
        json!({"id": "again", "kind": "yesno", "label": "x", "required": false}),
    ];
    assert_eq!(
        feedback::body(&questions, &json!({"stars": 4, "note": "  thanks  ", "pick": "B", "again": true, "other": 1})),
        Some(json!({"answers": {"stars": 4, "note": "thanks", "pick": "B", "again": true}}))
    );
    // Answers that don't fit are left out
    assert_eq!(
        feedback::body(&questions, &json!({"stars": 5, "note": "", "pick": "C", "again": "yes"})),
        Some(json!({"answers": {"stars": 5}}))
    );
    let long = "x".repeat(3000);
    let sent = feedback::body(&questions, &json!({"stars": 1, "note": long})).unwrap();
    assert_eq!(sent["answers"]["note"].as_str().unwrap().len(), feedback::MAX_TEXT_CHARS);
    // The required rating is missing or out of range: nothing goes out
    assert_eq!(feedback::body(&questions, &json!({"note": "hi"})), None);
    assert_eq!(feedback::body(&questions, &json!({"stars": 6})), None);
    assert_eq!(feedback::body(&questions, &json!({"stars": 0})), None);

    let answer = |status: u16, body: Value| http::Answer { status, body, ..Default::default() };
    assert_eq!(feedback::sent_state(&answer(200, json!({"success": true}))), "sent");
    assert_eq!(feedback::sent_state(&answer(409, json!({"error": "already_given"}))), "sent");
    assert_eq!(feedback::sent_state(&answer(400, json!({"error": "invalid_answers"}))), "failed");
    assert_eq!(feedback::sent_state(&answer(409, json!({"error": "wrong_state"}))), "failed");
}

/// While a connection waits for the person's answer in the connection
/// manager, the quick support window says so instead of "has not connected
/// yet" (L553).
#[test]
fn quick_support_says_when_a_request_waits_in_the_other_window() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("waiting", || run.state.get().phase == Phase::SupportWaiting);
    assert_eq!(run.state.get().asking, None);

    *run.host.asking.lock().unwrap() = Some("Mara Jensen".to_owned());
    wait_for("asking", || run.state.get().asking.as_deref() == Some("Mara Jensen"));
    assert_eq!(run.state.get().phase, Phase::SupportWaiting);

    *run.host.asking.lock().unwrap() = None;
    run.host.in_session.store(true, Ordering::SeqCst);
    wait_for("in session", || run.state.get().phase == Phase::SupportInSession);
    assert_eq!(run.state.get().asking, None);
    run.commands.send(Command::End).unwrap();
    run.thread.join().unwrap();
}

/// Quick support opens a session with the one-time password only; the
/// approve mode never lets a caller in by click. Only a connection the
/// server vouches for gets Allow (A271), which the connection decides.
#[test]
fn quick_support_takes_only_the_password_unless_the_server_vouches() {
    let options = super::quick_support_options();
    let get = |key: &str| options.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    assert_eq!(get("approve-mode"), Some("password"));
    assert_eq!(get("verification-method"), Some("use-temporary-password"));
    // In quick support Allow lets in only a vouched connection; elsewhere
    // the approve mode decides as before
    assert!(!caller::click_may_let_in(true, false));
    assert!(caller::click_may_let_in(true, true));
    assert!(caller::click_may_let_in(false, false));
}

/// An answer of the caller check, as the console sends it.
fn caller_answer(status: u16, body: Value) -> http::Answer {
    http::Answer { status, body, ..Default::default() }
}

fn vouched(device_id: &str, session: &str, helper: &str) -> Value {
    json!({"success": true, "vouched": true, "device_id": device_id, "session": session, "helper": helper})
}

/// The server's answer vouches for a caller only when it names this device,
/// the relay session the connection came through and a helper (A271). A
/// forged answer, one for another device or another connection, a refusal
/// (a replayed or a too old relay session) and an old server's 404 vouch
/// for nobody.
#[test]
fn the_caller_check_believes_only_an_answer_for_this_connection() {
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    // The good case: the helper's name comes from the server
    assert_eq!(
        caller::vouched_helper(&caller_answer(200, vouched(me, relay, "Olga Operator")), me, relay).as_deref(),
        Some("Olga Operator")
    );
    for (why, answer) in [
        ("another device", caller_answer(200, vouched("987654321", relay, "Olga Operator"))),
        ("another relay session", caller_answer(200, vouched(me, "other-relay", "Olga Operator"))),
        ("no helper", caller_answer(200, vouched(me, relay, "  "))),
        (
            "not vouched",
            caller_answer(200, json!({"success": true, "vouched": false, "device_id": me, "session": relay, "helper": "x"})),
        ),
        ("vouched as text", caller_answer(200, json!({"success": true, "vouched": "true", "device_id": me, "session": relay, "helper": "x"}))),
        ("a replayed relay session", caller_answer(409, json!({"success": false, "error": "not_vouched", "reason": "already_used"}))),
        ("a relay session over a minute old", caller_answer(409, json!({"success": false, "error": "not_vouched", "reason": "too_late"}))),
        ("a server without the route", caller_answer(404, Value::Null)),
        ("a 200 that is no JSON", caller_answer(200, Value::Null)),
        ("a 201 with a good body", caller_answer(201, vouched(me, relay, "Olga Operator"))),
    ] {
        assert_eq!(caller::vouched_helper(&answer, me, relay), None, "{why}");
    }
    // A connection that names no relay session or a device without an ID
    assert_eq!(caller::vouched_helper(&caller_answer(200, vouched(me, "", "x")), me, ""), None);
    assert_eq!(caller::vouched_helper(&caller_answer(200, vouched("", relay, "x")), "", relay), None);
    // The name is shown as text: no control characters, at most 128 of them
    let long = format!("Olga\u{7}\nOperator{}", "x".repeat(300));
    let shown = caller::vouched_helper(&caller_answer(200, vouched(me, relay, &long)), me, relay).unwrap();
    assert!(shown.starts_with("OlgaOperator"), "{shown}");
    assert_eq!(shown.chars().count(), 128);
}

/// The helper's picture comes with the server's answer: a PNG, JPEG or
/// WebP data URL of at most the server's 48,000 bytes. Anything else (an address the computer
/// would fetch, another type, a picture too large or not base64) is no
/// picture, and the helper is still vouched for.
#[test]
fn the_caller_check_takes_only_a_small_picture_from_the_server() {
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    let with = |avatar: Value| {
        let mut body = vouched(me, relay, "Olga Operator");
        body["helper_avatar"] = avatar;
        caller::vouched(&caller_answer(200, body), me, relay).unwrap()
    };
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    assert_eq!(with(json!(png)), caller::Helper { name: "Olga Operator".to_owned(), avatar: Some(png.to_owned()) });
    assert!(with(json!("data:image/jpeg;base64,/9j/4AAQ")).avatar.is_some());
    let largest = format!("data:image/png;base64,{}", "A".repeat(48_000 - 22));
    assert_eq!(largest.len(), 48_000);
    assert_eq!(with(json!(largest)).avatar, Some(largest.clone()), "a picture at the limit");
    for (why, avatar) in [
        ("an address", json!("https://example.com/olga.png")),
        ("another type", json!("data:image/svg+xml;base64,PHN2Zz4=")),
        ("not base64", json!("data:image/png;base64,<script>")),
        ("empty data", json!("data:image/png;base64,")),
        ("too large", json!(format!("data:image/png;base64,{}", "A".repeat(48_000 - 21)))),
        ("no text", json!(42)),
    ] {
        assert_eq!(with(avatar).avatar, None, "{why}");
    }
    assert_eq!(caller::vouched(&caller_answer(200, vouched(me, relay, "Olga Operator")), me, relay).unwrap().avatar, None);
}

/// The server sends a helper picture of at most 48,000 bytes
/// (helperAvatarMaxLen in the server's console/routes/onboard/caller.go,
/// pinned there by TestTheHelperPictureLimitIsTheApps). A smaller limit here
/// drops pictures the server sends; change both sides together.
#[test]
fn the_helper_picture_limit_is_the_servers() {
    assert_eq!(caller::AVATAR_MAX_BYTES, 48_000);
}

/// The check goes to the console's route with the session token and the
/// relay session, and takes the helper from the answer. A console that does
/// not know the route, or does not answer in time, vouches for nobody.
#[test]
fn the_caller_check_asks_the_console_with_the_session_token() {
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    let good = FakeConsole::start(move |request| {
        if request.path == caller::PATH
            && request.bearer() == Some("tok")
            && request.body["session"] == relay
            && request.body["secret"] == "s3cr3t"
        {
            (200, vouched(me, relay, "Olga Operator"))
        } else {
            (409, json!({"success": false, "error": "not_vouched", "reason": "session_not_open"}))
        }
    });
    let channel = |console: &FakeConsole, token: &str| caller::Channel {
        console: console.console(),
        token: token.to_owned(),
    };
    let wait = Duration::from_secs(5);
    assert_eq!(
        block_on(caller::ask(&channel(&good, "tok"), me, relay, "s3cr3t", wait)).map(|h| h.name).as_deref(),
        Some("Olga Operator")
    );
    let sent = good.requests_to(caller::PATH);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].body, json!({"session": relay, "secret": "s3cr3t"}));
    // Another token or another relay session: not vouched
    assert_eq!(block_on(caller::ask(&channel(&good, "other"), me, relay, "s3cr3t", wait)), None);
    assert_eq!(block_on(caller::ask(&channel(&good, "tok"), me, "forged", "s3cr3t", wait)), None);
    assert_eq!(block_on(caller::ask(&channel(&good, "tok"), me, relay, "guessed", wait)), None);
    // No secret: the console is not asked at all
    let asked = good.requests_to(caller::PATH).len();
    assert_eq!(block_on(caller::ask(&channel(&good, "tok"), me, relay, "", wait)), None);
    assert_eq!(good.requests_to(caller::PATH).len(), asked);

    let old = FakeConsole::start(|_| (404, Value::Null));
    assert_eq!(block_on(caller::ask(&channel(&old, "tok"), me, relay, "s3cr3t", wait)), None);

    let slow = FakeConsole::start(move |_| {
        std::thread::sleep(Duration::from_millis(1500));
        (200, vouched(me, relay, "Olga Operator"))
    });
    let start = Instant::now();
    assert_eq!(block_on(caller::ask(&channel(&slow, "tok"), me, relay, "s3cr3t", Duration::from_millis(300))), None);
    assert!(start.elapsed() < Duration::from_millis(1200), "{:?}", start.elapsed());
}

/// A console on plain HTTP is never asked about a caller (A273): the
/// connection needs the password, and the console hears nothing.
#[test]
fn the_caller_check_never_asks_a_console_on_plain_http() {
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    let console = FakeConsole::start(move |_| (200, vouched(me, relay, "Olga Operator")));
    let plain = caller::Channel {
        console: console.console(),
        token: "tok".to_owned(),
    };
    assert!(!caller::may_ask(&plain));
    assert!(caller::may_ask(&caller::Channel {
        console: Console {
            https: true,
            ..console.console()
        },
        token: "tok".to_owned(),
    }));
    caller::open(plain);
    let check = caller::CallerCheck { session: relay.to_owned(), secret: "s3cr3t".to_owned() };
    assert_eq!(block_on(caller::vouched_caller(me, &check)), None);
    caller::close();
    assert!(console.requests_to(caller::PATH).is_empty());
}

/// The run lets connections ask about their caller only after the person
/// allowed quick support, with the session's console and token, and takes
/// that away once the session is over here.
#[test]
fn quick_support_opens_the_caller_check_only_after_allow() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*run.host.channel.lock().unwrap(), None);
    assert!(run.host.channel_changes.lock().unwrap().is_empty());

    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("waiting", || run.state.get().phase == Phase::SupportWaiting);
    wait_for("channel", || run.host.channel.lock().unwrap().is_some());
    let channel = run.host.channel.lock().unwrap().clone().unwrap();
    assert_eq!(channel.token, "tok");
    assert_eq!(channel.console, console.fake.console());

    run.commands.send(Command::End).unwrap();
    run.thread.join().unwrap();
    assert_eq!(*run.host.channel.lock().unwrap(), None);
    assert_eq!(*run.host.channel_changes.lock().unwrap(), vec![true, false]);
}

/// A declined session never lets a connection ask.
#[test]
fn a_declined_quick_support_never_opens_the_caller_check() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(false, Grants::default())).unwrap();
    run.thread.join().unwrap();
    assert!(run.host.channel_changes.lock().unwrap().is_empty());
}

/// The connections that wait for the person to accept: one goes once it is
/// accepted or closed, and the window names the newest that still waits.
#[test]
fn waiting_requests_follow_the_connections() {
    let requests = super::Requests::default();
    assert_eq!(requests.newest(), None);
    requests.note(1, "admin", false);
    requests.note(2, "Mara Jensen", false);
    assert_eq!(requests.newest().as_deref(), Some("Mara Jensen"));
    requests.note(2, "Mara Jensen", true);
    assert_eq!(requests.newest().as_deref(), Some("admin"));
    requests.gone(1);
    assert_eq!(requests.newest(), None);
}

/// A computer the console refuses for a reason it names (a revoked or
/// blocked ID, L550) gets the client's own words for it, in the app's
/// language, and what to do; the server's English words are only the
/// fallback for a reason the client does not know.
#[test]
fn a_refusal_with_a_reason_is_said_in_the_clients_own_words() {
    let answer = |reason: &str| http::Answer {
        status: 403,
        body: json!({"success": false, "error": "device_refused", "reason": reason,
                     "message": "This computer's ID was revoked on this server."}),
        ..Default::default()
    };
    match answer("device_revoked").common_error() {
        Some(OnboardError::Refused(words)) => {
            assert!(words.contains("revoked"), "{words}");
            assert!(words.contains("unblock"), "{words}");
            assert_ne!(words, "This computer's ID was revoked on this server.");
        }
        other => panic!("{other:?}"),
    }
    match answer("something_new").common_error() {
        Some(OnboardError::Refused(words)) => {
            assert_eq!(words, "This computer's ID was revoked on this server.")
        }
        other => panic!("{other:?}"),
    }
    for reason in [
        "device_revoked", "device_blocked", "device_banned", "device_removed",
        "device_rejected", "other_machine", "key_changed", "join_proof",
    ] {
        let de = http::refusal_words_in(reason, "x", "de");
        assert!(de != "x" && !de.starts_with("nd-"), "{reason}: {de}");
        assert_ne!(de, http::refusal_words_in(reason, "x", "en"), "{reason}");
    }
}

/// The join errors come from the language files, with the server and the
/// detail put in, for the join notice and the command line.
#[test]
fn join_errors_are_in_the_app_language() {
    let refused = OnboardError::Refused("Device is banned".to_owned());
    assert_eq!(
        refused.message_in("127.0.0.1", "en"),
        "127.0.0.1 didn't accept this computer: Device is banned"
    );
    assert_eq!(
        refused.message_in("127.0.0.1", "de"),
        "127.0.0.1 hat diesen Computer nicht angenommen: Device is banned"
    );
    assert_eq!(
        OnboardError::Server(502).message_in("desk.example.com", "en"),
        "desk.example.com couldn't finish the request (HTTP 502). Try again later."
    );
    for err in [
        OnboardError::NotALink,
        OnboardError::NeedsServer,
        OnboardError::InvalidOrExpired,
        OnboardError::Unreachable,
        OnboardError::Certificate,
        OnboardError::Insecure,
        OnboardError::RateLimited,
        OnboardError::Refused(String::new()),
        OnboardError::WrongState,
        OnboardError::SessionEnded,
        OnboardError::NoDeviceId,
        OnboardError::NoService,
        OnboardError::Server(500),
    ] {
        let (en, de) = (err.message_in("s", "en"), err.message_in("s", "de"));
        assert!(!en.starts_with("nd-") && !en.contains("{}"), "{err:?}: {en}");
        assert_ne!(en, de, "{err:?}");
    }
}

/// A computer refused for its join proof gets both ways out the server's
/// own text names: update NeoDesk, or have the old device deleted. The
/// join screen's next line ("When your administrator has done that, try
/// the same invite again") needs the second.
#[test]
fn a_refused_join_proof_names_the_administrator_too() {
    let en = http::refusal_words_in("join_proof", "x", "en");
    assert!(en.contains("Update NeoDesk"), "{en}");
    assert!(en.contains("delete the old device"), "{en}");
    let de = http::refusal_words_in("join_proof", "x", "de");
    assert!(de.contains("Aktualisiere NeoDesk"), "{de}");
    assert!(de.contains("das alte Gerät löschen"), "{de}");
}

#[test]
fn quick_support_declined_tells_the_console_and_hands_over_nothing() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(false, Grants::default())).unwrap();
    run.thread.join().unwrap();

    let state = run.state.get();
    assert_eq!(state.phase, Phase::SupportEnded);
    assert_eq!(state.error.as_deref(), Some("declined"));
    let consent = console.fake.requests_to("/api/support/session/consent");
    assert_eq!(consent.len(), 1);
    assert_eq!(consent[0].body, json!({"allowed": false}));
    assert!(passwords(&console).is_empty());
    assert!(run.host.shut_down.load(Ordering::SeqCst));
}

#[test]
fn quick_support_ended_by_the_person_calls_end() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands.send(Command::Consent(true, Grants::default())).unwrap();
    wait_for("password", || !passwords(&console).is_empty());
    run.commands.send(Command::End).unwrap();
    run.thread.join().unwrap();

    assert_eq!(run.state.get().phase, Phase::SupportEnded);
    let end = console.fake.requests_to("/api/support/session/end");
    assert_eq!(end.len(), 1);
    assert_eq!(end[0].bearer(), Some("tok"));
    assert!(run.host.shut_down.load(Ordering::SeqCst));
}

#[test]
fn quick_support_sends_what_the_person_ticked_and_the_app_keeps_to_it() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    let clipboard = Grants {
        clipboard: true,
        ..Grants::default()
    };
    run.commands.send(Command::Consent(true, clipboard)).unwrap();
    wait_for("password", || !passwords(&console).is_empty());

    let consent = console.fake.requests_to("/api/support/session/consent");
    assert_eq!(
        consent[0].body,
        json!({"allowed": true, "grants": ["clipboard"]})
    );
    assert_eq!(*run.host.grants.lock().unwrap(), Some(clipboard));
    run.commands.send(Command::End).unwrap();
    run.thread.join().unwrap();

    let both = Grants {
        clipboard: true,
        file_transfer: true,
    };
    assert_eq!(
        support::consent_body(true, both),
        json!({"allowed": true, "grants": ["clipboard", "file_transfer"]})
    );
    // A decline names nothing, whatever was ticked.
    assert_eq!(support::consent_body(false, both), json!({"allowed": false}));
}

#[test]
fn a_supporter_session_gets_only_what_the_person_allowed() {
    use hbb_common::config::keys;
    let none = Grants::default();
    assert!(none.allow(keys::OPTION_ENABLE_KEYBOARD));
    for option in [
        keys::OPTION_ENABLE_CLIPBOARD,
        keys::OPTION_ENABLE_FILE_TRANSFER,
        keys::OPTION_ENABLE_AUDIO,
        keys::OPTION_ENABLE_CAMERA,
        keys::OPTION_ENABLE_TERMINAL,
        keys::OPTION_ENABLE_TUNNEL,
        keys::OPTION_ENABLE_REMOTE_RESTART,
        keys::OPTION_ENABLE_RECORD_SESSION,
        keys::OPTION_ENABLE_BLOCK_INPUT,
        keys::OPTION_ENABLE_PRIVACY_MODE,
        keys::OPTION_ENABLE_REMOTE_PRINTER,
    ] {
        assert!(!none.allow(option), "{option}");
    }
    let both = Grants {
        clipboard: true,
        file_transfer: true,
    };
    assert!(both.allow(keys::OPTION_ENABLE_CLIPBOARD));
    assert!(both.allow(keys::OPTION_ENABLE_FILE_TRANSFER));
    assert!(!both.allow(keys::OPTION_ENABLE_AUDIO));
    // Outside quick support nothing changes.
    assert!(super::quick_support_allows(keys::OPTION_ENABLE_AUDIO));
}

#[test]
fn stop_cuts_the_supporter_off_before_the_console_hears_of_it() {
    let console = support_console_with(
        (200, json!({"success": true, "session": {"status": "asking"}})),
        Duration::from_secs(3),
    );
    let run = run_support(&console, "ABCDEF23");
    wait_for("consent screen", || run.state.get().phase == Phase::SupportConsent);
    run.commands
        .send(Command::Consent(true, Grants::default()))
        .unwrap();
    wait_for("password", || !passwords(&console).is_empty());
    run.host.in_session.store(true, Ordering::SeqCst);
    wait_for("in session", || run.state.get().phase == Phase::SupportInSession);

    let stopped = Instant::now();
    run.commands.send(Command::End).unwrap();
    while !run.host.shut_down.load(Ordering::SeqCst) {
        assert!(
            stopped.elapsed() < Duration::from_millis(1500),
            "Stop waited for the console"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(run.state.get().phase, Phase::SupportEnded);
    run.thread.join().unwrap();
    assert_eq!(console.fake.requests_to("/api/support/session/end").len(), 1);
}

#[test]
fn file_lines_name_the_file_or_count_them() {
    let one = super::FileLine::of(
        true,
        r"C:\Users\tester",
        &[("to-win.txt".to_owned(), 36)],
    );
    assert!(one.to_this_computer);
    assert_eq!((one.name.as_str(), one.count, one.size), ("to-win.txt", 1, 36));
    assert_eq!(one.path, r"C:\Users\tester");
    let file = super::FileLine::of(
        false,
        r"C:\Users\tester\Desktop\from-win.txt",
        &[(String::new(), 31)],
    );
    assert!(!file.to_this_computer);
    assert_eq!(file.name, "from-win.txt");
    let folder = super::FileLine::of(
        false,
        "/home/tester/Documents/",
        &[("a.txt".to_owned(), 10), ("b/c.txt".to_owned(), 20)],
    );
    assert_eq!((folder.name.as_str(), folder.count, folder.size), ("", 2, 30));

    let mut state = State::default();
    state.add_file(one);
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(value["files"][0]["toThisComputer"], true);
    assert_eq!(value["files"][0]["name"], "to-win.txt");
    assert_eq!(value["files"][0]["size"], 36);
}

#[test]
fn an_expired_support_code_changes_nothing() {
    let console = support_console((200, json!({"success": true, "session": {"status": "asking"}})));
    let run = run_support(&console, "ZZZZZZZZ");
    run.thread.join().unwrap();

    assert_eq!(run.state.get().phase, Phase::SupportExpired);
    assert_eq!(console.fake.requests().len(), 1);
    assert!(run.host.applied.lock().unwrap().is_empty());
    assert!(!run.host.shut_down.load(Ordering::SeqCst));
}

#[test]
fn a_refused_device_never_reaches_the_id_server() {
    let console = support_console((
        403,
        json!({"success": false, "error": "device_refused", "message": "Device is banned"}),
    ));
    let run = run_support(&console, "ABCDEF23");
    run.thread.join().unwrap();

    let state = run.state.get();
    assert_eq!(state.phase, Phase::SupportEnded);
    assert_eq!(state.error.as_deref(), Some("refused"));
    assert_eq!(
        state.error_text,
        Some(OnboardError::Refused("Device is banned".to_owned()).message("127.0.0.1"))
    );
    assert!(run.host.applied.lock().unwrap().is_empty());
    assert_eq!(console.fake.requests_to("/api/support/session/end").len(), 1);
}

#[test]
fn the_state_has_the_ui_names() {
    let state = State {
        phase: Phase::SupportInSession,
        server: Some("desk.example.com".to_owned()),
        supporter_name: Some("Mara Jensen".to_owned()),
        ..State::default()
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(value["phase"], "supportInSession");
    assert_eq!(value["supporterName"], "Mara Jensen");
    assert_eq!(value["server"], "desk.example.com");
    assert_eq!(value["error"], Value::Null);
    assert_eq!(serde_json::to_value(Phase::NotSetUp).unwrap(), "notSetUp");
    assert_eq!(serde_json::to_value(Phase::JoinFailed).unwrap(), "joinFailed");
}

#[test]
fn quick_support_uses_its_own_ipc_names() {
    assert_eq!(
        super::namespaced_ipc_path("/tmp/neodesk-1000/ipc"),
        "/tmp/neodesk-qs-1000/ipc"
    );
    assert_eq!(
        super::namespaced_ipc_path("/tmp/neodesk-service/ipc_service"),
        "/tmp/neodesk-qs-service/ipc_service"
    );
    assert_eq!(
        super::namespaced_ipc_path(r"\\.\pipe\neodesk\query_cm"),
        r"\\.\pipe\neodesk-qs\query_cm"
    );
}

#[test]
fn join_and_support_links_are_read_from_the_arguments() {
    let args = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    assert_eq!(
        super::invite_argument(&args(&["--join", "https://desk.example.com/join/ABCDEF23"])),
        Some("https://desk.example.com/join/ABCDEF23")
    );
    assert_eq!(
        super::invite_argument(&args(&["neodesk://support/desk.example.com/ABCDEF23"])),
        Some("neodesk://support/desk.example.com/ABCDEF23")
    );
    assert_eq!(super::invite_argument(&args(&["--join"])), None);
    assert_eq!(super::invite_argument(&args(&["--server"])), None);
    assert_eq!(
        super::invite_argument(&args(&["--connect", "123456789"])),
        None
    );
}

#[test]
fn a_handed_over_token_keeps_the_status_it_came_with() {
    let payload = |status: Option<&str>, device_id: &str| {
        let mut value = json!({
            "token": "t0ken",
            "device_id": device_id,
            "api": "http://desk.example.com:21114",
        });
        if let Some(status) = status {
            value["status"] = json!(status);
        }
        value.to_string()
    };
    let read = |payload: String| super::read_device_token(&payload, "123456789");

    let joined = read(payload(None, "123456789")).expect("a joined token was refused");
    assert_eq!(joined.status, "approved");
    assert_eq!(joined.token, "t0ken");
    assert_eq!(joined.api, "http://desk.example.com:21114");
    assert_eq!(
        read(payload(Some("pending"), "123456789")).map(|t| t.status),
        Some("pending")
    );
    assert_eq!(
        read(payload(Some("approved"), "123456789")).map(|t| t.status),
        Some("approved")
    );
    assert_eq!(read(payload(Some("rejected"), "123456789")), None);
    assert_eq!(read(payload(None, "987654321")), None);
}

/// The app's own state, which these steps share; one test runs them in turn.
#[test]
fn the_setup_screen_sees_each_join_and_can_leave_a_failed_one() {
    let _config = crate::ipc::device_key_tests::lock();
    // A join failed; its screen is up, or the setup screen after Try another
    // code.
    super::STATE.update(|s| {
        s.phase = Phase::JoinFailed;
        s.fail(&OnboardError::Unreachable);
    });
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let link = format!("http://127.0.0.1:{closed}/join/ABCDEF23");
    super::redeem_join(link.clone());
    // The next join shows at once, so a quick second failure is a change the
    // screens see.
    let state = super::STATE.get();
    assert_eq!(state.phase, Phase::Joining);
    assert_eq!(state.error, None);
    assert_eq!(state.link.as_deref(), Some(link.as_str()));
    wait_for("second failure", || super::STATE.get().phase == Phase::JoinFailed);
    assert!(super::STATE.get().error.is_some());

    // Set up by hand leaves the failed join behind.
    super::dismiss_failed_join();
    let state = super::STATE.get();
    assert_eq!(state.phase, Phase::NotSetUp);
    assert_eq!(state.error, None);

    super::STATE.update(|s| s.phase = Phase::Joining);
    super::dismiss_failed_join();
    assert_eq!(super::STATE.get().phase, Phase::Joining);
    super::STATE.update(|s| *s = State::default());
}

/// The join runs in the installed Companion's window and a session in its
/// service. The window shows both, a session first.
#[test]
fn the_companions_window_shows_its_join_and_the_services_session() {
    let service = |phase: Phase| {
        let mut state = serde_json::to_value(State { phase, ..Default::default() }).unwrap();
        state["hasServer"] = json!(true);
        state["unattended"] = json!({ "schedule": null });
        state
    };
    let own = |phase: Phase| {
        let mut state = State { phase, link: Some("the link".to_owned()), ..Default::default() };
        if phase == Phase::JoinFailed {
            state.fail(&OnboardError::NoRights);
        }
        state
    };
    let idle = service(Phase::NotSetUp);
    for (phase, name) in [
        (Phase::Joining, "joining"),
        (Phase::Joined, "joined"),
        (Phase::JoinFailed, "joinFailed"),
    ] {
        let shown = super::shown_in_window(idle.clone(), &own(phase));
        assert_eq!(shown["phase"], name);
        assert_eq!(shown["link"], "the link");
        // Get help reads these, which only the service knows
        assert_eq!(shown["hasServer"], true);
        assert_eq!(shown["unattended"], idle["unattended"]);
        for session in [Phase::SupportConsent, Phase::SupportInSession, Phase::SupportEnded] {
            let session = service(session);
            assert_eq!(super::shown_in_window(session.clone(), &own(phase)), session);
        }
    }
    let failed = super::shown_in_window(idle.clone(), &own(Phase::JoinFailed));
    assert_eq!(failed["error"], OnboardError::NoRights.code());
    // Before a join, after leaving a failed one, and after a session that
    // this window started
    for phase in [Phase::NotSetUp, Phase::SupportConnecting] {
        assert_eq!(super::shown_in_window(idle.clone(), &own(phase)), idle);
    }
    let refused = json!({ "ok": false });
    assert_eq!(super::shown_in_window(refused.clone(), &own(Phase::Joined)), refused);

    // A session behind a finished or failed join makes the window forget it,
    // so it does not come back once the session ends
    for session in [
        Phase::SupportWaiting,
        Phase::SupportConsent,
        Phase::SupportConnecting,
        Phase::SupportInSession,
        Phase::SupportEnded,
        Phase::SupportExpired,
    ] {
        assert!(super::forgets_own(&service(session), &own(Phase::Joined)));
        assert!(super::forgets_own(&service(session), &own(Phase::JoinFailed)));
        // A join still running stays
        assert!(!super::forgets_own(&service(session), &own(Phase::Joining)));
    }
    // With no session the join still shows (the overlay above)
    assert!(!super::forgets_own(&idle, &own(Phase::Joined)));
    // A service that gives no answer or refuses one has no session phase, so
    // the window keeps its join rather than forgetting it
    assert!(!super::forgets_own(&json!({ "ok": false }), &own(Phase::Joined)));
    assert!(!super::forgets_own(&json!({}), &own(Phase::JoinFailed)));
}

/// Get help in the installed Companion fails before the service has a
/// session: the window says why, with the link for Try again, until the
/// person leaves it or a session runs (#568).
#[test]
fn the_companions_window_shows_why_its_session_did_not_start() {
    // As the tests of the policy take them
    let _policy = super::companion::tests::POLICY_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _config = crate::ipc::device_key_tests::lock();
    let _window = crate::ipc::device_key_tests::NotSecretsHolder::new();
    let _here = super::companion::test_installed();
    struct Companion;
    impl Drop for Companion {
        fn drop(&mut self) {
            super::config::HARD_SETTINGS.write().unwrap().remove("companion");
        }
    }
    let _companion = Companion;
    super::config::HARD_SETTINGS.write().unwrap().insert("companion".to_owned(), "Y".to_owned());
    assert!(super::companion::forwards_to_service());
    let service = |phase: Phase| serde_json::to_value(State { phase, ..Default::default() }).unwrap();
    let idle = service(Phase::NotSetUp);
    let console = super::Config::get_option(super::OPTION_CONSOLE);
    super::Config::set_option(super::OPTION_CONSOLE.to_owned(), String::new());
    super::STATE.update(|s| *s = State::default());

    // A code alone, and no server is known
    super::redeem_support(" 7KQ4-M2XD ".to_owned());
    let shown = super::shown_in_window(idle.clone(), &super::STATE.get());
    super::Config::set_option(super::OPTION_CONSOLE.to_owned(), console);
    assert_eq!(shown["phase"], "supportConnecting");
    assert_eq!(shown["error"], OnboardError::NeedsServer.code());
    assert_eq!(shown["link"], "7KQ4-M2XD");

    // Cancel goes back to the start
    super::end_support();
    assert_eq!(super::shown_in_window(idle.clone(), &super::STATE.get()), idle);

    // The service's own session goes first, and the failure doesn't come
    // back behind it
    let mut failed = State { phase: Phase::SupportConnecting, ..Default::default() };
    assert!(!super::forgets_own(&service(Phase::SupportEnded), &failed));
    failed.fail(&OnboardError::NoService);
    assert_eq!(super::shown_in_window(idle.clone(), &failed)["error"], OnboardError::NoService.code());
    for session in [Phase::SupportConnecting, Phase::SupportConsent, Phase::SupportEnded] {
        let session = service(session);
        assert_eq!(super::shown_in_window(session.clone(), &failed), session);
        assert!(super::forgets_own(&session, &failed));
    }
    assert!(!super::forgets_own(&idle, &failed));
    super::STATE.update(|s| *s = State::default());
}

#[test]
fn quick_support_chat_keeps_the_lines_of_both_sides() {
    let state = SharedState::default();
    let mut sent = Vec::new();
    super::chat_to_supporter(&state, "It is the printer".to_owned(), |text| {
        sent.push(text.to_owned());
        true
    });
    super::chat_to_supporter(&state, "  ".to_owned(), |_| panic!("an empty line went out"));
    super::chat_to_supporter(&state, "nobody gets this".to_owned(), |_| false);
    state.update(|s| s.add_chat(true, "Which one?".to_owned()));

    assert_eq!(sent, ["It is the printer"]);
    let lines: Vec<(bool, String)> = state
        .get()
        .messages
        .into_iter()
        .map(|line| (line.from_supporter, line.text))
        .collect();
    assert_eq!(
        lines,
        [
            (false, "It is the printer".to_owned()),
            (true, "Which one?".to_owned())
        ]
    );
    let value = serde_json::to_value(state.get()).unwrap();
    assert_eq!(value["messages"][1]["fromSupporter"], true);
    assert_eq!(value["messages"][1]["text"], "Which one?");
    assert!(value["messages"][1]["time"].as_i64().unwrap() > 0);

    for n in 0..super::CHAT_LINES_KEPT {
        state.update(|s| s.add_chat(true, n.to_string()));
    }
    let messages = state.get().messages;
    assert_eq!(messages.len(), super::CHAT_LINES_KEPT);
    assert_eq!(messages[0].text, "0");
}

#[test]
fn the_packed_exe_name_carries_the_invite() {
    let extracted = r"C:\Users\anna\AppData\Local\neodesk\neodesk.exe";
    let packed = "NeoDesk-Setup-desk.example.com-ABCDEF23 (1).exe";
    let started = super::started_file(Some(extracted), Some(packed));
    assert_eq!(started, Some(packed));
    let invite = super::link::parse_file_name(started.unwrap()).unwrap();
    assert_eq!(invite.kind, Some(super::Kind::Join));
    assert_eq!(invite.code, "ABCDEF23");

    assert_eq!(super::started_file(Some(extracted), None), Some(extracted));
    assert_eq!(super::started_file(Some(extracted), Some("")), Some(extracted));
}

const PROOF_HEADERS: [&str; 3] = [
    "x-nd-enrollment-timestamp",
    "x-nd-enrollment-nonce",
    "x-nd-enrollment-signature",
];

/// A console that lets every join in.
fn joining_console() -> FakeConsole {
    FakeConsole::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/onboard/join") => (
            200,
            json!({
                "success": true,
                "server": server_answer(),
                "device_token": "ab".repeat(32),
                "device": {"id": "123456789", "name": "", "folder_id": null},
                "console": "http://127.0.0.1",
            }),
        ),
        _ => (405, Value::Null),
    })
}

/// Sends a join for `device` with `proof` to a console and returns the
/// request the console read.
fn sent_join(device: &DeviceIdentity, proof: &[(String, String)]) -> Request {
    let console = joining_console();
    block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ABCDEF23", device, proof).await
    })
    .unwrap();
    let mut sent = console.requests_to("/api/onboard/join");
    assert_eq!(sent.len(), 1);
    sent.remove(0)
}

/// Checks a join's key proof the way the console does: the signature
/// verifies with the body's public key over the nd-enrollment-v1 payload of
/// the request's method, path and the body's device ID.
fn proof_verifies(request: &Request) -> bool {
    use hbb_common::sodiumoxide::crypto::sign;
    let header = |name: &str| request.headers.get(name).cloned().unwrap_or_default();
    let body = |key: &str| request.body[key].as_str().unwrap_or("").to_owned();
    let Some(public_key) = crate::decode64(body("public_key"))
        .ok()
        .and_then(|key| sign::PublicKey::from_slice(&key))
    else {
        return false;
    };
    let Some(signature) = crate::decode64(header("x-nd-enrollment-signature"))
        .ok()
        .and_then(|bytes| sign::Signature::from_bytes(&bytes).ok())
    else {
        return false;
    };
    let payload = crate::hbbs_http::enrollment::proof_payload(
        &request.method,
        &request.path,
        &body("device_id"),
        &body("public_key"),
        &header("x-nd-enrollment-timestamp"),
        &header("x-nd-enrollment-nonce"),
    );
    sign::verify_detached(&signature, payload.as_bytes(), &public_key)
}

// The server refuses a join for a device ID it knows unless the request
// proves the key it holds for the ID (L483). The device's server process
// makes the proof; the join sends it with that process's key.
#[test]
fn a_join_proves_the_key_its_body_sends() {
    use hbb_common::sodiumoxide::crypto::sign;
    const TIMESTAMP: &str = "2026-11-25T10:00:00Z";
    const NONCE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    let (public, secret) = sign::keypair_from_seed(&sign::Seed([7; 32]));
    let service_key = crate::encode64(public.0);
    let service_proof: Vec<(String, String)> = crate::hbbs_http::enrollment::proof_headers(
        "POST",
        "/api/onboard/join",
        "123456789",
        &public.0,
        &secret.0,
        TIMESTAMP,
        NONCE,
    )
    .unwrap()
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();

    let (device, proof) = DeviceIdentity::for_join(
        "123456789".to_owned(),
        Some((service_key.clone(), service_proof.clone())),
    );
    assert_eq!(device.device_id, "123456789");
    assert_eq!(
        device.public_key.as_deref(),
        Some(service_key.as_str()),
        "the join does not send the key the server process proved"
    );
    assert_eq!(proof, service_proof);

    let sent = sent_join(&device, &proof);
    for name in PROOF_HEADERS {
        assert!(sent.headers.contains_key(name), "the join went out without {name}");
    }
    assert_eq!(sent.headers["x-nd-enrollment-timestamp"], TIMESTAMP);
    assert_eq!(sent.headers["x-nd-enrollment-nonce"], NONCE);
    assert_eq!(sent.path, "/api/onboard/join");
    assert_eq!(sent.body["device_id"], "123456789");
    assert_eq!(sent.body["public_key"], json!(service_key));
    assert!(proof_verifies(&sent), "the join's proof does not verify");
}

// A client that runs its server in the window's process (not installed)
// holds the device's key and signs the join itself.
#[test]
fn a_join_without_a_server_process_is_signed_with_the_key_of_this_process() {
    use crate::ipc::device_key_tests::*;
    let _lock = DEVICE_KEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let _files = ConfigFilesGuard::new();
    let (_, public) = own_key_pair();

    // No server process answers in this test
    let (device, proof) = DeviceIdentity::for_join("123456789".to_owned(), None);
    assert_eq!(device.public_key, Some(crate::encode64(&public)));
    assert!(!proof.is_empty(), "the holder of the key sent its join unproved");

    let sent = sent_join(&device, &proof);
    for name in PROOF_HEADERS {
        assert!(sent.headers.contains_key(name), "the join went out without {name}");
    }
    assert_eq!(sent.body["public_key"], json!(crate::encode64(&public)));
    assert!(proof_verifies(&sent), "the join's proof does not verify");
}

// A window that got no proof from the service (none runs, it is an older
// one, or the main pipe's server is not the service) still sends its join,
// unsigned. For an ID the server knows, the server refuses it and the person
// sees why; the client does not hold the join back itself (L483).
#[test]
fn a_join_without_a_proof_from_the_service_goes_out_unsigned() {
    use crate::ipc::device_key_tests::*;
    const REASON: &str = "This computer's ID is already enrolled. The join has to prove its key.";
    let _lock = DEVICE_KEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let _files = ConfigFilesGuard::new();
    let _not_holder = NotSecretsHolder::new();
    let (_, service_public) = test_key_pair();
    hbb_common::config::Config::set_holder_public_key(service_public.clone());

    let (device, proof) = DeviceIdentity::for_join("123456789".to_owned(), None);
    assert!(proof.is_empty(), "the window signed the join");
    let console = FakeConsole::start(|request| {
        if request.headers.contains_key("x-nd-enrollment-signature") {
            (500, Value::Null)
        } else {
            (
                403,
                json!({"success": false, "error": "device_refused", "message": REASON}),
            )
        }
    });
    let result = block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ABCDEF23", &device, &proof).await
    });
    assert_eq!(result, Err(OnboardError::Refused(REASON.to_owned())));
    let sent = console.requests_to("/api/onboard/join");
    assert_eq!(sent.len(), 1, "the join did not go out");
    for name in PROOF_HEADERS {
        assert!(!sent[0].headers.contains_key(name), "the window sent {name}");
    }
    assert_eq!(sent[0].body["public_key"], json!(crate::encode64(&service_public)));
}

/// The service of an installed client keeps the settings and the device token
/// of a join. While it doesn't answer, the join says so and leaves its code
/// unused.
#[test]
fn a_join_without_the_service_fails_before_its_code_is_used() {
    use crate::ipc::device_key_tests::*;
    let _lock = lock();
    let _files = ConfigFilesGuard::new();
    let _not_holder = NotSecretsHolder::new();
    let console = FakeConsole::start(|_| (500, Value::Null));
    let result = super::join_with(Some(console.console()), "ABCDEF23", &|_, _| Ok(true));
    assert_eq!(result.err(), Some(OnboardError::NoService));
    assert!(console.requests_to("/api/onboard/join").is_empty(), "the code was sent");
}

// The window of an installed client does not hold the device's secrets (L442).
// When no server process answers, its join sends the service's public key it
// learned earlier, or none: never a key of the window's own, which nobody
// signs with (L438), and never the copy an older version left in the profile.
// It sends no proof either; the server then refuses an ID it knows (L483).
#[test]
fn a_join_from_a_window_without_the_device_key_sends_no_key_of_its_own() {
    use crate::ipc::device_key_tests::*;
    let _lock = DEVICE_KEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let _files = ConfigFilesGuard::new();
    let legacy = test_key_pair();
    let _not_holder = NotSecretsHolder::new();
    write_key_pair_to_file(&legacy);

    // No server process answers in this test
    let (device, proof) = DeviceIdentity::for_join("123456789".to_owned(), None);
    assert!(
        device.public_key.is_none(),
        "the join sent a key no server process signs with"
    );
    assert!(proof.is_empty(), "the window signed the join");
    let sent = sent_join(&device, &proof);
    for name in PROOF_HEADERS {
        assert!(!sent.headers.contains_key(name), "the window sent {name}");
    }
    assert!(sent.body.get("public_key").is_none());

    let (_, service_public) = test_key_pair();
    hbb_common::config::Config::set_holder_public_key(service_public.clone());
    let (device, proof) = DeviceIdentity::for_join("123456789".to_owned(), None);
    assert_eq!(device.public_key, Some(crate::encode64(&service_public)));
    assert!(proof.is_empty(), "the window signed the join");
    let sent = sent_join(&device, &proof);
    for name in PROOF_HEADERS {
        assert!(!sent.headers.contains_key(name), "the window sent {name}");
    }
    assert_eq!(sent.body["public_key"], json!(crate::encode64(&service_public)));
    assert!(
        reveals(&key_pair_of_file(), &legacy.0),
        "the join changed the key pair in the profile"
    );
}

/// Companion mode comes from the signed config's `companion=Y` (or the
/// `receiver=Y` of a config from before the rename), in a debug build also
/// from NEODESK_COMPANION=1, and never in quick support.
#[test]
fn the_companion_flag_comes_from_the_signed_config_and_debug_builds_only_take_the_variable() {
    use super::companion_mode;
    assert!(companion_mode(Some("Y"), None, false, false));
    assert!(companion_mode(Some("y"), None, false, false));
    assert!(!companion_mode(Some("N"), None, false, false));
    assert!(!companion_mode(Some(""), None, false, false));
    assert!(!companion_mode(None, None, true, false));
    assert!(companion_mode(None, Some("1"), true, false), "debug build with the variable");
    assert!(
        !companion_mode(None, Some("1"), false, false),
        "a release build ignores the variable"
    );
    assert!(!companion_mode(None, Some("0"), true, false));
    assert!(
        !companion_mode(Some("Y"), Some("1"), true, true),
        "Get help starts quick support, which is not the Companion"
    );
}

/// The mode a process starts in, for each file it may be started as and
/// each config: Desktop, its outgoing-only mode, an incoming-only app, the
/// Companion or quick support. Quick support files and links from before
/// the rename work as before.
#[test]
fn the_start_mode_follows_the_file_name_and_the_config() {
    use super::{start_mode, StartFacts, StartMode::*};
    let configs: [(&str, &[(&str, &str)]); 6] = [
        ("receiver=Y", &[("receiver", "Y"), ("conn-type", "incoming")]),
        ("companion=Y", &[("companion", "Y"), ("conn-type", "incoming")]),
        ("both", &[("companion", "Y"), ("receiver", "Y")]),
        ("neither", &[]),
        ("conn-type incoming", &[("conn-type", "incoming")]),
        ("conn-type outgoing", &[("conn-type", "outgoing")]),
    ];
    let by_config = |name: &str| match name {
        "receiver=Y" | "companion=Y" | "both" => Companion,
        "conn-type incoming" => IncomingOnly,
        "conn-type outgoing" => OutgoingOnly,
        _ => Desktop,
    };
    const QS_OLD: &str = "NeoDesk-QuickSupport-desk.example.com-ABCDEF23.exe";
    const QS_NEW: &str = "NeoDesk-Companion-desk.example.com-ABCDEF23.exe";
    // (what was started, the packed file's name, quick support)
    let files: [(&str, Option<&str>, bool); 13] = [
        (r"C:\Program Files\NeoDesk Desktop\neodesk.exe", None, false),
        (r"C:\Program Files\NeoDesk Companion\neodesk.exe", None, false),
        (r"C:\Program Files\NeoDesk Client\neodesk.exe", None, false),
        (r"C:\Program Files\NeoDesk Support Agent\neodesk.exe", None, false),
        (r"C:\Users\ana\Downloads\NeoDesk-Companion-0.0.13-x64.exe", None, false),
        (r"C:\Users\ana\Downloads\NeoDesk-Support-0.0.12-x64.exe", None, false),
        (r"C:\Users\ana\Downloads\neodesk-support-generic-windows-x86_64.exe", None, false),
        (r"C:\Users\ana\Downloads\NeoDesk-Setup-desk.example.com-ABCDEF23.exe", None, false),
        // Quick support files, old and new names, also as a browser's copy
        (QS_OLD, None, true),
        (QS_NEW, None, true),
        (r"C:\Users\ana\Downloads\NeoDesk-Companion-desk.lan_http-ABCDEF23 (1).exe", None, true),
        // The portable packer's exe, which passes on the name it was started as
        (r"C:\Users\ana\AppData\Local\Temp\neodesk\neodesk.exe", Some(QS_OLD), true),
        (r"C:\Users\ana\AppData\Local\Temp\neodesk\neodesk.exe", Some(QS_NEW), true),
    ];
    let nobody_takes = |_: &super::Invite| false;
    for (config, pairs) in configs {
        let hard: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        for (exe, packed, quick) in files {
            let facts = StartFacts {
                exe: Some(exe),
                packed,
                args: &[],
                quick_env: false,
                hard: &hard,
                companion_env: None,
                debug: false,
                companion_build: false,
                windows: true,
                companion_takes: &nobody_takes,
            };
            let (mode, invite, file_name) = start_mode(&facts);
            let want = if quick { QuickSupport } else { by_config(config) };
            assert_eq!(mode, want, "{exe} (packed {packed:?}) with {config}");
            if quick {
                let invite = invite.expect("the quick support invite");
                assert_eq!(invite.code, "ABCDEF23", "{exe}");
                assert!(file_name.is_some(), "{exe}");
            }
            // Outside Windows a file name is no invite
            let (mode, _, _) = start_mode(&StartFacts {
                windows: false,
                ..facts
            });
            assert_eq!(mode, by_config(config), "{exe} on another system with {config}");
        }
        // A support link: the app's link as the only argument, the
        // console's after --join
        for args in [
            vec!["neodesk://support/desk.example.com/ABCDEF23".to_owned()],
            vec!["--join".to_owned(), "https://desk.example.com/s/ABCDEF23".to_owned()],
        ] {
            let link = args.join(" ");
            let (mode, _, _) = start_mode(&StartFacts {
                exe: Some("neodesk"),
                packed: None,
                args: &args,
                quick_env: false,
                hard: &hard,
                companion_env: None,
                debug: false,
                companion_build: false,
                windows: false,
                companion_takes: &nobody_takes,
            });
            assert_eq!(mode, QuickSupport, "{link} with {config}");
        }
        // From a browser that quick support opened: the variable is there, but
        // it is a start of its own
        for args in [vec![], vec!["neodesk://connect/123456789".to_owned()]] {
            let (mode, _, _) = start_mode(&StartFacts {
                exe: Some("neodesk.exe"),
                packed: None,
                args: &args,
                quick_env: true,
                hard: &hard,
                companion_env: None,
                debug: false,
                companion_build: false,
                windows: true,
                companion_takes: &nobody_takes,
            });
            assert_eq!(mode, by_config(config), "{args:?} with {config}");
        }
        // A process quick support started (connection manager and the like)
        let (mode, _, _) = start_mode(&StartFacts {
            exe: Some("neodesk.exe"),
            packed: None,
            args: &["--cm".to_owned()],
            quick_env: true,
            hard: &hard,
            companion_env: None,
            debug: false,
            companion_build: false,
            windows: true,
            companion_takes: &nobody_takes,
        });
        assert_eq!(mode, QuickSupport, "--cm of quick support with {config}");
        // The offer's install runs as the app, also under the old argument
        for arg in ["--install-companion", "--install-receiver"] {
            let args = [arg.to_owned(), "request.txt".to_owned()];
            let (mode, invite, _) = start_mode(&StartFacts {
                exe: Some(QS_NEW),
                packed: None,
                args: &args,
                quick_env: false,
                hard: &hard,
                companion_env: None,
                debug: false,
                companion_build: false,
                windows: true,
                companion_takes: &nobody_takes,
            });
            assert_eq!(mode, by_config(config), "{arg} with {config}");
            assert!(invite.is_none());
        }
    }
    // The installed Companion runs a quick support file of its own server
    // itself; one of another server is quick support
    let hard: HashMap<String, String> = [("companion".to_owned(), "Y".to_owned())].into();
    let own_server = |invite: &super::Invite| {
        invite.console.as_ref().map(|c| c.host.as_str()) == Some("desk.example.com")
    };
    for (exe, want) in [
        (QS_OLD, Companion),
        (QS_NEW, Companion),
        ("NeoDesk-Companion-other.example.com-ABCDEF23.exe", QuickSupport),
    ] {
        let (mode, _, _) = start_mode(&StartFacts {
            exe: Some(exe),
            packed: None,
            args: &[],
            quick_env: false,
            hard: &hard,
            companion_env: None,
            debug: false,
            companion_build: false,
            windows: true,
            companion_takes: &own_server,
        });
        assert_eq!(mode, want, "{exe} with the installed Companion");
    }
    // A debug build takes NEODESK_COMPANION
    let none = HashMap::new();
    let (mode, _, _) = start_mode(&StartFacts {
        exe: Some("neodesk"),
        packed: None,
        args: &[],
        quick_env: false,
        hard: &none,
        companion_env: Some("1"),
        debug: true,
        companion_build: false,
        windows: false,
        companion_takes: &nobody_takes,
    });
    assert_eq!(mode, Companion);
}

/// The offer to keep the app after quick support (A277): only when the
/// redeem answer allowed it, and its install carries the session's server
/// and the one-time admission.
#[test]
fn the_offer_installs_the_companion_with_the_sessions_admission() {
    let admission = "3f9c0d".repeat(8);
    let answer = |offer: Value| http::Answer {
        status: 200,
        body: json!({
            "success": true,
            "session_token": "ab".repeat(32),
            "session": {"id": "0123456789abcdef", "status": "opened"},
            "supporter": "Mara Jensen",
            "company": "Fernhill IT",
            "server": {"id_server": "desk.example.com", "relay_server": "desk.example.com:21117",
                       "api_server": "https://desk.example.com:21121", "key": "a2V5"},
            "console": "https://desk.example.com",
            "receiver_offer": offer,
        }),
        ..Default::default()
    };
    let console = Console::from_base("https://desk.example.com").unwrap();
    let redeemed = support::redeem_result(&answer(
        json!({"allowed": true, "admission": admission, "expires_at": "2026-11-28T14:05:00Z"}),
    ))
    .unwrap();
    super::AppHost.redeemed(&console, &redeemed);
    let offer = super::OFFER.lock().unwrap().clone().expect("an offer");
    assert!(!offer.over_http);
    let file = offer.file;
    assert!(file.companion);
    assert_eq!(file.server, "desk.example.com");
    assert_eq!(file.key, "a2V5");
    assert_eq!(file.api, "https://desk.example.com:21121");
    assert_eq!(file.console, "https://desk.example.com");
    assert_eq!(file.admission, admission);
    assert_eq!(file.token, "");
    // What the install gets: the same file, admission included
    let request = super::install_file::offer_request(&file.render()).unwrap();
    assert_eq!(request.admission, admission);
    assert_eq!(
        request.enrollment_fields(),
        vec![("admission", admission.clone())]
    );

    // Not allowed: nothing is offered
    let redeemed = support::redeem_result(&answer(
        json!({"allowed": false, "admission": null, "expires_at": null}),
    ))
    .unwrap();
    super::AppHost.redeemed(&console, &redeemed);
    assert!(super::OFFER.lock().unwrap().is_none());
}

// ------------------------------------------------ unattended access (A279)

use super::{
    companion_policy::AccessPolicy,
    unattended::{self, Login, OrgPolicy, Policy},
};

const UA_ME: &str = "123456789";
const UA_RELAY: &str = "6f1c2a9e-relay";
const UA_SECRET: &str = "q3Jx_9vT-2mYc8LwPz0aRk5NdE7uFhGsVbI4oA1eWnU";
/// Monday 2026-11-16 09:00 UTC, 10:00 in Berlin.
const UA_MONDAY_MORNING: i64 = 1_794_819_600;

fn ua_login() -> Login<'static> {
    Login {
        companion: true,
        support_session: false,
        relay_session: Some(UA_RELAY),
        secret: UA_SECRET,
        https: true,
        device_id: UA_ME,
    }
}

fn ua_vouched(device_id: &str, session: &str) -> http::Answer {
    caller_answer(
        200,
        json!({"success": true, "vouched": true, "device_id": device_id, "session": session,
               "helper": "Olga Operator", "helper_username": "olga", "via": "desktop"}),
    )
}

fn ua_policy(mode: &str, access: AccessPolicy) -> Policy {
    Policy {
        org: Some(OrgPolicy { mode: Some(mode.to_owned()), ..Default::default() }),
        access: Some(Some(access)),
    }
}

fn ua_office() -> AccessPolicy {
    AccessPolicy {
        unattended_enabled: true,
        schedule_enabled: true,
        schedule_days: ["mon", "tue", "wed", "thu", "fri"].map(String::from).to_vec(),
        schedule_start: "08:00".into(),
        schedule_end: "18:00".into(),
        schedule_timezone: "Europe/Berlin".into(),
        ..Default::default()
    }
}

/// The decision for one case, as the connection gets it.
fn ua_decide(login: &Login, answer: Option<&http::Answer>, policy: &Policy, now: i64) -> Result<String, &'static str> {
    unattended::unattended_may_let_in(login, answer, policy, now).map(|u| u.helper.name)
}

/// A vouched caller under the device's rule gets in without Allow, with
/// the server's name for the helper and how it vouched.
#[test]
fn unattended_access_lets_in_a_vouched_caller_the_rule_allows() {
    let policy = ua_policy("attended", ua_office());
    let answer = ua_vouched(UA_ME, UA_RELAY);
    let caller = unattended::unattended_may_let_in(&ua_login(), Some(&answer), &policy, UA_MONDAY_MORNING).unwrap();
    assert_eq!(caller.helper.name, "Olga Operator");
    assert_eq!(caller.username, "olga");
    assert_eq!(caller.via, "desktop");
}

/// Every caller the server does not vouch for, for this device and this
/// relay session, keeps the Allow prompt.
#[test]
fn unattended_access_needs_the_servers_proof_for_this_connection() {
    let policy = ua_policy("unattended", AccessPolicy::default());
    let now = UA_MONDAY_MORNING;
    let refused = |reason: &str| {
        caller_answer(409, json!({"success": false, "error": "not_vouched", "reason": reason}))
    };
    for (why, answer, want) in [
        ("no answer", None, "no_answer"),
        ("another device", Some(ua_vouched("987654321", UA_RELAY)), "not_for_this_connection"),
        ("another relay session", Some(ua_vouched(UA_ME, "other-relay")), "not_for_this_connection"),
        ("too late", Some(refused("too_late")), "too_late"),
        ("already used", Some(refused("already_used")), "already_used"),
        ("the server's rule", Some(refused("outside_schedule")), "outside_schedule"),
        ("an old server", Some(caller_answer(404, Value::Null)), "no_vouch"),
        ("a 401 for a banned device", Some(caller_answer(401, json!({"error": "unauthorized"}))), "no_vouch"),
        (
            "vouched as text",
            Some(caller_answer(200, json!({"success": true, "vouched": "true", "device_id": UA_ME,
                "session": UA_RELAY, "helper": "Olga Operator", "helper_username": "olga"}))),
            "not_for_this_connection",
        ),
    ] {
        assert_eq!(ua_decide(&ua_login(), answer.as_ref(), &policy, now), Err(want), "{why}");
    }
    assert!(ua_decide(&ua_login(), Some(&ua_vouched(UA_ME, UA_RELAY)), &policy, now).is_ok());
}

/// Nobody gets in without Allow, but the server knows who asks (#1184): the
/// refusal by its rule names the caller for the prompt, and so does a vouch
/// the device's own rule turns down. Every other answer names nobody.
#[test]
fn a_caller_who_needs_allow_is_named_only_by_an_answer_for_this_connection() {
    let refusal = |reason: &str, confirmed: Value, device: &str, session: &str| {
        caller_answer(
            409,
            json!({"success": false, "error": "not_vouched", "reason": reason, "confirmed": confirmed,
                "device_id": device, "session": session, "helper": "Olga Operator", "via": "desktop"}),
        )
    };
    let name = |answer: &http::Answer| unattended::named_without_vouch(answer, UA_ME, UA_RELAY).map(|n| n.name);
    let olga = Some("Olga Operator".to_owned());
    assert_eq!(name(&refusal("operator_not_allowed", json!(true), UA_ME, UA_RELAY)), olga);
    assert_eq!(name(&ua_vouched(UA_ME, UA_RELAY)), olga);
    for (why, answer) in [
        ("another device", refusal("outside_schedule", json!(true), "987654321", UA_RELAY)),
        ("another relay session", refusal("outside_schedule", json!(true), UA_ME, "other-relay")),
        ("not confirmed", refusal("no_permission", Value::Null, UA_ME, UA_RELAY)),
        ("confirmed as text", refusal("outside_schedule", json!("true"), UA_ME, UA_RELAY)),
        ("a vouch for another device", ua_vouched("987654321", UA_RELAY)),
        ("an older server's refusal", caller_answer(409, json!({"error": "not_vouched", "reason": "ask_always"}))),
    ] {
        assert_eq!(name(&answer), None, "{why}");
    }
}

/// Where the device's rule refuses whoever calls, the unattended route
/// isn't asked: it would spend the relay session's one answer, which the
/// Allow prompt needs for the caller's name (#1184).
#[test]
fn the_unattended_route_is_skipped_only_when_nobody_gets_in() {
    let refused = |policy: &Policy, now| unattended::refused_for_everyone(policy, now);
    let day = 86_400;
    assert_eq!(refused(&ua_policy("ask_always", ua_office()), UA_MONDAY_MORNING), Some("ask_always"));
    assert_eq!(refused(&ua_policy("attended", AccessPolicy::default()), UA_MONDAY_MORNING), Some("not_enabled"));
    assert_eq!(refused(&ua_policy("attended", ua_office()), UA_MONDAY_MORNING - day), Some("outside_schedule"));
    // It depends on the caller, or isn't known yet: the server is asked
    assert_eq!(refused(&ua_policy("attended", ua_office()), UA_MONDAY_MORNING), None);
    let mut named = ua_office();
    named.allowed_operators = vec!["anna".to_owned()];
    assert_eq!(refused(&ua_policy("attended", named), UA_MONDAY_MORNING), None);
    assert_eq!(refused(&Policy::default(), UA_MONDAY_MORNING), None);
}

/// A vouched caller still needs the device's own rule: ask_always, the
/// schedule, the allowed operators and a policy it has not read yet each
/// keep the Allow prompt.
#[test]
fn unattended_access_needs_the_devices_own_rule_too() {
    let answer = ua_vouched(UA_ME, UA_RELAY);
    let decide = |policy: &Policy, now| ua_decide(&ua_login(), Some(&answer), policy, now);
    assert_eq!(decide(&ua_policy("ask_always", ua_office()), UA_MONDAY_MORNING), Err("ask_always"));
    assert_eq!(
        decide(&ua_policy("attended", AccessPolicy::default()), UA_MONDAY_MORNING),
        Err("not_enabled")
    );
    // Saturday, and Monday 18:30 in Berlin
    assert_eq!(
        decide(&ua_policy("attended", ua_office()), UA_MONDAY_MORNING + 5 * 86_400),
        Err("outside_schedule")
    );
    assert_eq!(
        decide(&ua_policy("unattended", ua_office()), UA_MONDAY_MORNING + 8 * 3600 + 1800),
        Err("outside_schedule")
    );
    let mut device_list = ua_office();
    device_list.allowed_operators = vec!["anna".into()];
    assert_eq!(decide(&ua_policy("attended", device_list), UA_MONDAY_MORNING), Err("operator_not_allowed"));
    let mut org_list = ua_policy("unattended", AccessPolicy::default());
    org_list.org.as_mut().unwrap().operators = vec!["anna".into()];
    assert_eq!(decide(&org_list, UA_MONDAY_MORNING), Err("operator_not_allowed"));
    org_list.org.as_mut().unwrap().operators = vec!["OLGA".into()];
    assert_eq!(decide(&org_list, UA_MONDAY_MORNING), Err("operator_not_allowed"), "no case folding");
    org_list.org.as_mut().unwrap().operators = vec![" olga ".into()];
    assert!(decide(&org_list, UA_MONDAY_MORNING).is_ok());
    // A policy of the wrong shape lets nobody in
    let mut bad_org = ua_policy("unattended", AccessPolicy::default());
    bad_org.org.as_mut().unwrap().malformed = true;
    assert_eq!(decide(&bad_org, UA_MONDAY_MORNING), Err("malformed_policy"));
    let bad_access = ua_policy("unattended", AccessPolicy { malformed: true, ..Default::default() });
    assert_eq!(decide(&bad_access, UA_MONDAY_MORNING), Err("malformed_policy"));
    // Nothing read yet from the server: no unattended access
    let unread = Policy { org: None, ..ua_policy("unattended", AccessPolicy::default()) };
    assert_eq!(decide(&unread, UA_MONDAY_MORNING), Err("no_policy"));
    let no_heartbeat = Policy { access: None, ..ua_policy("unattended", AccessPolicy::default()) };
    assert_eq!(decide(&no_heartbeat, UA_MONDAY_MORNING), Err("no_access_policy"));
}

/// Only the Companion outside a Get help session asks, for a relayed login
/// without a password, over HTTPS; anywhere else even a good proof lets
/// nobody in without Allow.
#[test]
fn unattended_access_is_only_for_the_companion_on_https() {
    let policy = ua_policy("unattended", AccessPolicy::default());
    let answer = ua_vouched(UA_ME, UA_RELAY);
    assert!(unattended::may_ask(&ua_login()));
    for (why, login) in [
        ("plain HTTP", Login { https: false, ..ua_login() }),
        ("not a Companion", Login { companion: false, ..ua_login() }),
        ("a Get help session", Login { support_session: true, ..ua_login() }),
        ("a direct connection", Login { relay_session: None, ..ua_login() }),
        ("an empty relay session", Login { relay_session: Some(""), ..ua_login() }),
        ("no caller secret", Login { secret: "", ..ua_login() }),
        ("no device ID", Login { device_id: "", ..ua_login() }),
    ] {
        assert!(!unattended::may_ask(&login), "{why}");
        assert_eq!(ua_decide(&login, Some(&answer), &policy, UA_MONDAY_MORNING), Err("not_asked"), "{why}");
    }
}

/// The check goes to the API address with the device token and the device
/// ID, and gives up after the wait.
#[test]
fn unattended_access_asks_with_the_device_token() {
    let console = FakeConsole::start(move |request| {
        if request.path == unattended::PATH
            && request.bearer() == Some("device-tok")
            && request.headers.get("x-device-id").map(String::as_str) == Some(UA_ME)
            && request.body == json!({"session": UA_RELAY, "secret": UA_SECRET})
        {
            (200, json!({"success": true, "vouched": true, "device_id": UA_ME, "session": UA_RELAY,
                         "helper": "Olga Operator", "helper_username": "olga", "via": "console"}))
        } else {
            (409, json!({"success": false, "error": "not_vouched", "reason": "session_not_open"}))
        }
    });
    let wait = Duration::from_secs(5);
    let answer = block_on(unattended::ask(&console.console(), "device-tok", UA_ME, UA_RELAY, UA_SECRET, wait)).unwrap();
    assert_eq!(answer.status, 200);
    let sent = console.requests_to(unattended::PATH);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "POST");
    let other = block_on(unattended::ask(&console.console(), "other-tok", UA_ME, UA_RELAY, UA_SECRET, wait)).unwrap();
    assert_eq!(other.status, 409);
    let guessed = block_on(unattended::ask(&console.console(), "device-tok", UA_ME, UA_RELAY, "guessed", wait)).unwrap();
    assert_eq!(guessed.status, 409);

    let slow = FakeConsole::start(|_| {
        std::thread::sleep(Duration::from_millis(1500));
        (200, Value::Null)
    });
    let start = Instant::now();
    assert!(block_on(unattended::ask(&slow.console(), "device-tok", UA_ME, UA_RELAY, UA_SECRET, Duration::from_millis(300))).is_none());
    assert!(start.elapsed() < Duration::from_millis(1200), "{:?}", start.elapsed());
}

/// The shared test vectors of the rule
/// (neodesk-server/policy/unattended/testdata/rule-vectors.json, copied
/// unchanged): the Companion decides each case as the server does.
#[test]
fn unattended_rule_matches_the_shared_vectors() {
    let text = include_str!("testdata/unattended-rule-vectors.json");
    let parsed: Value = serde_json::from_str(text).unwrap();
    let vectors = parsed
        .as_array()
        .or_else(|| parsed.get("vectors").and_then(Value::as_array))
        .expect("a list of vectors");
    assert!(vectors.len() >= 40, "{} vectors", vectors.len());
    let mut failed = Vec::new();
    for v in vectors {
        let name = v["name"].as_str().unwrap_or("?");
        let now = chrono::DateTime::parse_from_rfc3339(v["now"].as_str().unwrap())
            .unwrap_or_else(|err| panic!("{name}: {err}"))
            .timestamp();
        let access = match &v["access"] {
            Value::Null => None,
            access => Some(unattended::access_policy_of(access)),
        };
        let Some(org) = unattended::names_of(v.get("org_operators")) else {
            failed.push(format!("{name}: org_operators is not a list"));
            continue;
        };
        let got = super::companion_policy::unattended_rule(
            v["mode"].as_str(),
            &org,
            access.as_ref(),
            v["caller"].as_str().unwrap_or(""),
            now,
            &unattended::offset_of,
        );
        let got = match got {
            Ok(()) => "allow",
            Err(refusal) => refusal.reason(),
        };
        if got != v["want"].as_str().unwrap_or("") {
            failed.push(format!("{name}: got {got}, want {}", v["want"]));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Which login the connection asks the server about (both the unattended
/// path and quick support's): only one without a password, through the
/// relay, with the caller secret signal gave the real caller. The relay
/// UUID alone travels in plain text, so a login without the secret, or
/// with a password, or a direct one, is never asked about, and the person
/// decides as before. This is the decision connection.rs takes.
#[test]
fn only_a_relayed_login_with_the_caller_secret_and_no_password_is_asked_about() {
    use hbb_common::message_proto::LoginRequest;
    let login = |password: &[u8], secret: &str| LoginRequest {
        password: password.to_vec().into(),
        nd_caller_secret: secret.to_owned(),
        ..Default::default()
    };
    let check = |lr: &LoginRequest, relay: Option<&str>, terminal: bool| {
        super::caller_check_of(true, &lr.password, &lr.nd_caller_secret, relay, terminal)
    };
    assert_eq!(
        check(&login(b"", UA_SECRET), Some(UA_RELAY), false),
        Some(super::CallerCheck { session: UA_RELAY.to_owned(), secret: UA_SECRET.to_owned() })
    );
    assert_eq!(check(&login(b"", &format!(" {UA_SECRET} ")), Some(UA_RELAY), false).unwrap().secret, UA_SECRET);
    // A connection without encryption: its login could have been read on the way
    let lr = login(b"", UA_SECRET);
    assert_eq!(super::caller_check_of(false, &lr.password, &lr.nd_caller_secret, Some(UA_RELAY), false), None);
    for (why, lr, relay, terminal) in [
        ("a password", login(b"hashed-password", UA_SECRET), Some(UA_RELAY), false),
        ("no secret", login(b"", ""), Some(UA_RELAY), false),
        ("a blank secret", login(b"", "   "), Some(UA_RELAY), false),
        ("a secret that isn't base64url", login(b"", "a b\"c"), Some(UA_RELAY), false),
        ("a secret too long", login(b"", &"A".repeat(300)), Some(UA_RELAY), false),
        ("a direct connection", login(b"", UA_SECRET), None, false),
        ("an empty relay session", login(b"", UA_SECRET), Some(" "), false),
        ("a terminal's OS login", login(b"", UA_SECRET), Some(UA_RELAY), true),
    ] {
        assert_eq!(check(&lr, relay, terminal), None, "{why}");
    }
}

/// The UI loads the signed client config again once a quick support process
/// runs. The Companion's package names itself NeoDesk Companion there; a
/// quick support process started from it keeps the name of quick support's
/// config folder, so it never stores its options into the config of a
/// Companion installed on the same computer (B's macOS runs, 03:50).
#[test]
fn quick_support_keeps_its_own_config_folder_when_the_config_loads_again() {
    use std::sync::{OnceLock, RwLock};
    let app_name = RwLock::new("NeoDesk Quick Support".to_owned());
    let full = OnceLock::new();
    super::take_config_app_name_in("NeoDesk Companion", true, &app_name, &full);
    assert_eq!(*app_name.read().unwrap(), "NeoDesk Quick Support");
    assert_eq!(full.get().map(String::as_str), Some("NeoDesk Companion"));
    // The name from before quick support stays the app's own
    super::take_config_app_name_in("Other", true, &app_name, &full);
    assert_eq!(full.get().map(String::as_str), Some("NeoDesk Companion"));
    // Outside quick support the config names the app
    let app_name = RwLock::new("NeoDesk Desktop".to_owned());
    super::take_config_app_name_in("NeoDesk Companion", false, &app_name, &OnceLock::new());
    assert_eq!(*app_name.read().unwrap(), "NeoDesk Companion");
    // A config's hard settings don't make quick support installable
    let mut hard: HashMap<String, String> = [
        ("conn-type".to_owned(), "both".to_owned()),
        ("disable-installation".to_owned(), "N".to_owned()),
    ]
    .into();
    super::keep_quick_support_settings(&mut hard);
    assert_eq!(hard["conn-type"], "incoming");
    assert_eq!(hard["disable-installation"], "Y");
}

/// The session rules of the device policy: features switched off are off
/// whatever else says, on and missing leave them to the computer, printing
/// is its own switch, and the allowed IP ranges let in only their
/// addresses; values of the wrong kind close rather than open.
#[test]
fn session_rules_come_from_the_policys_features_and_ip_ranges() {
    use super::companion::session_rules_of;
    let ip = |text: &str| text.parse::<std::net::IpAddr>().unwrap();
    let rules = session_rules_of(&json!({
        "device_id": "123456789",
        "org_id": "org-1",
        "policies": {
            "features": {"allow_file_transfer": false, "allow_clipboard": true, "allow_printing": false},
            "network": {"block_direct_p2p": true, "ip_allowlist": ["10.0.1.0/24", "2001:db8::/32"],
                "ip_blocklist": ["10.0.1.66", "2001:db8:bad::/48"]},
            "security": {"allow_uninstall": true}
        },
        "shell": {}
    }));
    assert_eq!(rules.off, vec!["enable-file-transfer", "enable-remote-printer"]);
    assert!(rules.allows("enable-clipboard"));
    assert!(rules.allows("enable-audio"));
    assert!(!rules.allows_switch("file"));
    assert!(rules.allows_switch("clipboard"));
    assert!(rules.allows_ip(ip("10.0.1.9")));
    assert!(rules.allows_ip(ip("::ffff:10.0.1.9")));
    assert!(!rules.allows_ip(ip("10.0.2.9")));
    assert!(rules.allows_ip(ip("2001:db8::1")));
    assert!(rules.blocks_ip(ip("::ffff:10.0.1.66")) && rules.blocks_ip(ip("2001:db8:bad::1")));
    assert!(!rules.blocks_ip(ip("10.0.1.9")) && !rules.blocks_ip(ip("2001:db8::1")));

    let none = session_rules_of(&json!({"policies": {"security": {"allow_uninstall": true}}}));
    assert!(none.is_empty());
    assert!(none.allows("enable-file-transfer"));
    assert!(none.allows_ip(ip("203.0.113.1")) && !none.blocks_ip(ip("203.0.113.1")));
    let blocked = session_rules_of(&json!({"policies": {"network": {"ip_blocklist": "10.0.0.0/8"}}}));
    assert!(blocked.blocks_ip(ip("203.0.113.1")), "a list nobody can read opens nothing");

    let broken = session_rules_of(&json!({"policies": {
        "features": {"allow_audio": "no"},
        "network": {"ip_allowlist": "10.0.0.0/8"}
    }}));
    assert_eq!(broken.off, vec!["enable-audio"]);
    assert!(!broken.allows_ip(ip("10.0.0.1")));
}

#[test]
fn a_setup_file_with_a_join_invite_hands_its_server_on() {
    // A reinstall from an invite's setup file on a computer that was on
    // another server (neodeskapp/neodesk#437): the installer, which runs as
    // administrator, presets the invite's server as SERVER= does, so the
    // join that follows asks for no Unlock
    let invite = super::link::parse_file_name("NeoDesk-Setup-desk.example.com_8443-ABCDEF23.exe").unwrap();
    let file = super::invite_install_file(&invite, false).expect("an install-time file");
    assert!(!file.companion, "Desktop's setup file makes a Companion");
    assert_eq!(file.server, "desk.example.com");
    assert_eq!(file.console, "https://desk.example.com:8443");
    assert!(!file.has_secrets());

    let old = "10.0.0.5:21116";
    let link_host = invite.console.as_ref().unwrap().host_port();
    assert!(super::join_rights::join_refusal(true, false, old, Some(&link_host)).is_some());
    let (changes, _) = super::companion::preset_changes(&file, false, "").expect("a preset");
    let server = changes
        .iter()
        .find(|(key, _)| *key == hbb_common::config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
        .map(|(_, value)| value.clone())
        .unwrap();
    assert_eq!(
        super::join_rights::join_refusal(true, false, &server, Some(&link_host)),
        None,
        "the join after the install still needs Unlock"
    );

    // A quick support file hands nothing on
    let support = super::link::parse_file_name("NeoDesk-QuickSupport-desk.example.com-ABCDEF23.exe").unwrap();
    assert_eq!(super::invite_install_file(&support, false), None);
    assert_eq!(super::invite_install_file(&support, true), None);
}

/// The Companion of a setup file's invite is the managed one: it has the
/// rules and runs its server's support links. What the server may do without the
/// person waits until an administrator allows it on this computer, however the
/// settings came about.
#[test]
fn the_companion_of_an_invite_waits_for_an_administrator() {
    use super::{companion, install_file::InstallFile, unattended};
    use crate::server_rights::{allow, granted, settle_before_ipc, test_installed, Shown, OPEN, OPTION};
    use hbb_common::config::{Config, HARD_SETTINGS};
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER_KEY: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";
    // As the tests of the policy take them
    let _policy = companion::tests::POLICY_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let _service = test_installed(true);
    let _here = companion::test_installed();
    struct Forget;
    impl Drop for Forget {
        fn drop(&mut self) {
            companion::set_test_install_file(None);
            HARD_SETTINGS.write().unwrap().remove("companion");
        }
    }
    let _forget = Forget;
    let set = |name: &str, value: &str| Config::set_option(name.to_owned(), value.to_owned());
    let invite = super::link::parse_file_name("NeoDesk-Setup-desk.example.com-ABCDEF23.exe").unwrap();
    let made = || InstallFile::parse(&super::invite_install_file(&invite, true).unwrap().render());
    // The settings of an app that was removed: the server with an administrator's word
    set("custom-rendezvous-server", "desk.example.com");
    set("key", KEY);
    set(OPTION, KEY);
    // What that server had set with it, over the computer's own values
    use crate::hbbs_http::sync::{OPTION_SERVER_MANAGED, OPTION_SERVER_MANAGED_OWN, OPTION_UPDATE_CHANNEL};
    set("allow-auto-update", "N");
    set(OPTION_UPDATE_CHANNEL, "beta");
    set(crate::idle_time::OPTION, "Y");
    set(OPTION_SERVER_MANAGED, &format!("allow-auto-update,{},{OPTION_UPDATE_CHANNEL}", crate::idle_time::OPTION));
    set(OPTION_SERVER_MANAGED_OWN, r#"{"allow-auto-update":"Y"}"#);
    companion::adopt(made());
    assert!(super::is_installed_companion() && super::relay_only());
    // An install takes over an administrator's profile
    crate::server_rights::note_import(true, true);
    let start = || settle_before_ipc(crate::POSTFIX_SERVICE);
    let waits = |why: &str| {
        assert!(super::waits_for_administrator() && !granted(), "{why}");
        assert!(super::waits_in(&Config::get_options()), "{why}");
        assert!(!unattended::vouches_here(), "{why}: unattended access");
        assert!(!super::is_allowed_companion(), "{why}: tasks and commands");
        assert!(!crate::fleet::device_identity().companion, "{why}: scheduled tasks");
        assert!(crate::telemetry::refused_in(true, "collect.processes"), "{why}: commands");
        assert!(!crate::telemetry::refused_in(true, "collect.metrics"), "{why}");
        assert!(crate::telemetry::fleet_refused_in(true), "{why}: tasks");
        assert!(!crate::response::takes_actions_in(true), "{why}: response actions");
        assert!(super::unattended_line().is_null(), "{why}: Get help");
        assert!(!super::server_stands_for_callers(), "{why}");
        assert!(!super::server_stands_for_callers_in(&Config::get_options()), "{why}");
        assert!(super::click_only(), "{why}: a password");
        let told = crate::hbbs_http::neodesk::device_identity_fields();
        assert_eq!((&told["companion"], &told["waits_for_administrator"]), (&json!(false), &json!(true)), "{why}");
    };
    start();
    assert_eq!(Config::get_option(OPTION), OPEN);
    let own = ["allow-auto-update", OPTION_UPDATE_CHANNEL, crate::idle_time::OPTION, OPTION_SERVER_MANAGED].map(Config::get_option);
    assert_eq!(own, ["Y", "", "", ""], "what the server had set stays without its word");
    waits("the first start");
    // Its own server's support links, once the file follows the join
    assert!(!companion::takes_link_of("desk.example.com"));
    set("neodesk-console", "https://desk.example.com");
    companion::follow_server();
    assert!(companion::takes_link_of("desk.example.com"));
    assert!(!companion::takes_link_of("other.example.com"));
    let file = companion::install_file().unwrap();
    assert!(file.key.is_empty() && !file.invited.is_empty(), "{file:?}");
    // Read again, as after a restart or an update
    companion::adopt(InstallFile::parse(&file.render()));
    start();
    waits("a restart");
    // A key in there is no administrator's word either, nor is the server fixed
    companion::adopt(InstallFile { key: KEY.to_owned(), ..file.clone() });
    waits("a file with a key");
    assert_eq!(companion::fixed_by_joining("custom-rendezvous-server"), None);
    companion::adopt(file.clone());
    // The person's window can neither say it nor take the number away
    let current = Config::get_options();
    let mut sent = current.clone();
    sent.insert(OPTION.to_owned(), KEY.to_owned());
    sent.remove(crate::server_rights::INVITED_TAKEN);
    crate::ipc::keep_service_owned(&mut sent, &current);
    assert_eq!(sent, current);

    // The policy blocks removing the app from the yes on, not before
    let policy = |removing: bool| {
        companion::apply_policy(&json!({"policies": {"security": {"allow_uninstall": removing}}}));
        companion::removing_allowed()
    };
    assert_eq!(policy(false), Some(true));
    assert!(allow(&Shown::of(&Config::get_options()).unwrap().to_text()));
    assert_eq!(companion::removing_allowed(), Some(false));
    let allowed = || {
        assert!(!super::waits_for_administrator() && granted());
        assert!(unattended::vouches_here() && super::is_allowed_companion());
        assert!(crate::fleet::device_identity().companion);
        assert!(!crate::telemetry::refused_in(true, "collect.processes"));
        assert!(!crate::telemetry::fleet_refused_in(true) && crate::response::takes_actions_in(true));
        assert!(super::server_stands_for_callers());
        let told = crate::hbbs_http::neodesk::device_identity_fields();
        assert!(told["companion"] == json!(true) && told.get("waits_for_administrator").is_none(), "{told}");
    };
    allowed();
    companion::adopt(InstallFile::parse(&file.render()));
    start();
    allowed();
    // Another server waits again, and so does a new install with an invite
    set("key", OTHER_KEY);
    waits("another server");
    companion::follow_server();
    assert_eq!(companion::removing_allowed(), Some(true), "another server blocks removing the app");
    set("key", KEY);
    allowed();
    companion::adopt(made());
    crate::server_rights_audit::take_test_reported();
    start();
    waits("a new install");
    // The server that loses its word hears of it
    let reported = crate::server_rights_audit::take_test_reported();
    assert_eq!(reported.iter().map(|(_, record)| record["typ"].as_i64()).collect::<Vec<_>>(), [Some(14)]);
    // One that brings its own yes takes the place of the invite
    companion::adopt(InstallFile::parse(&format!("companion=Y\nserver=desk.example.com\nkey={KEY}")));
    allowed();
    assert_eq!(policy(false), Some(false));
    assert_eq!(policy(true), Some(true));
}

/// A join in the window is the person's, also in a window with administrator
/// rights: it doesn't allow the server of an invite's Companion.
#[test]
fn the_window_of_an_invites_companion_allows_no_server() {
    use super::{companion, install_file::InstallFile};
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let joined = super::Joined {
        server: ServerSettings::default(),
        device_token: "token".to_owned(),
        device_name: String::new(),
        folder_id: None,
        console: String::new(),
    };
    let accepts = |console: &str| {
        super::accept_in_window(&joined, &Console::from_base(console).unwrap()).unwrap()
    };
    assert!(accepts("https://desk.example") && !accepts("http://desk.example"));
    companion::set_test_install_file(Some(InstallFile::parse("invited=17")));
    let https = accepts("https://desk.example");
    companion::set_test_install_file(None);
    assert!(!https);
}

/// That join says how the server's key came all the same, for whoever allows the
/// server later: over plain HTTP nothing proved it.
#[test]
fn an_invites_companion_notes_only_a_join_over_plain_http() {
    use super::{companion, install_file::InstallFile};
    use crate::server_rights::{came_over_http, granted, test_installed, OPEN, OPTION};
    use hbb_common::config::Config;
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let _installed = test_installed(true);
    // Also in a window with administrator rights
    let _administrator = crate::core_main::test_administrator();
    struct Forget;
    impl Drop for Forget {
        fn drop(&mut self) {
            companion::set_test_install_file(None);
        }
    }
    let _forget = Forget;
    companion::set_test_install_file(Some(InstallFile::parse("invited=17")));
    let joined = super::Joined {
        server: ServerSettings { id_server: "desk.example".to_owned(), key: KEY.to_owned(), ..Default::default() },
        device_token: "token".to_owned(),
        device_name: String::new(),
        folder_id: None,
        console: String::new(),
    };
    for link in ["https://desk.example", "http://desk.example:3375"] {
        Config::set_options(HashMap::from([(OPTION.to_owned(), OPEN.to_owned())]));
        let answered = Console::from_base(link).unwrap();
        let vouched = super::accept_in_window(&joined, &answered).unwrap();
        super::apply_join(&joined, "123456789", &answered, vouched).unwrap();
        assert_eq!(Config::get_option("key"), KEY, "{link}");
        assert_eq!(came_over_http(KEY), !answered.https, "{link}");
        assert!(!granted(), "{link}");
        assert_eq!(Config::get_option(OPTION), OPEN, "{link}");
    }
}

/// The answer of `POST /api/nd/session/caller` as the server sends it for a
/// caller let in with the device password (#673).
fn named(device_id: &str, session: &str, helper: &str, via: &str) -> Value {
    json!({"success": true, "confirmed": true, "device_id": device_id, "session": session,
        "helper": helper, "helper_username": "e2e_operator", "via": via})
}

/// Only a password login through the relay with the caller secret asks who
/// the caller is (#673); a login without a password is the vouch checks'.
#[test]
fn only_a_relayed_password_login_with_the_secret_asks_for_the_callers_name() {
    use super::password_caller::check_of;
    let relay = Some("6f1c2a9e-relay");
    let check = check_of(true, true, "s3cr3t", relay).unwrap();
    assert_eq!((check.session.as_str(), check.secret.as_str()), ("6f1c2a9e-relay", "s3cr3t"));
    assert_eq!(check_of(true, false, "s3cr3t", relay), None, "no password");
    assert_eq!(check_of(false, true, "s3cr3t", relay), None, "not encrypted");
    assert_eq!(check_of(true, true, "", relay), None, "no secret");
    assert_eq!(check_of(true, true, "s3cr3t", None), None, "a direct connection");
    assert_eq!(check_of(true, true, "not base64!", relay), None, "a secret of the wrong shape");
}

/// The server's answer names the caller only for this device and this relay
/// session; a refusal and every other answer name nobody (#673).
#[test]
fn the_password_caller_is_named_only_by_an_answer_for_this_connection() {
    use super::named_caller::{NamedCaller, Via};
    use super::password_caller::named_of;
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    assert_eq!(
        named_of(&caller_answer(200, named(me, relay, "Olga Operator", "console")), me, relay),
        Some(NamedCaller { name: "Olga Operator".to_owned(), avatar: None, via: Via::Console })
    );
    assert_eq!(
        named_of(&caller_answer(200, named(me, relay, "Olga Operator", "desktop")), me, relay).map(|n| n.via),
        Some(Via::Desktop)
    );
    let mut with_picture = named(me, relay, "Olga Operator", "console");
    with_picture["helper_avatar"] = json!("data:image/png;base64,iVBORw0K");
    assert_eq!(
        named_of(&caller_answer(200, with_picture), me, relay).and_then(|n| n.avatar).as_deref(),
        Some("data:image/png;base64,iVBORw0K")
    );
    for (why, answer) in [
        ("another device", caller_answer(200, named("987654321", relay, "Olga Operator", "console"))),
        ("another relay session", caller_answer(200, named(me, "other-relay", "Olga Operator", "console"))),
        ("no name", caller_answer(200, named(me, relay, " ", "console"))),
        (
            "not confirmed",
            caller_answer(200, json!({"success": true, "confirmed": false, "device_id": me, "session": relay, "helper": "x"})),
        ),
        // The vouch routes' answer is no answer of this route
        ("a vouch", caller_answer(200, vouched(me, relay, "Olga Operator"))),
        ("too late", caller_answer(409, json!({"error": "not_confirmed", "reason": "too_late"}))),
        ("already used", caller_answer(409, json!({"error": "not_confirmed", "reason": "already_used"}))),
        ("a server without the route", caller_answer(404, Value::Null)),
    ] {
        assert_eq!(named_of(&answer, me, relay), None, "{why}");
    }
}

/// The question goes to the route with the device token, the relay session
/// and the caller secret; a slow server names nobody in time (#673).
#[test]
fn the_password_caller_is_asked_with_the_device_token() {
    use super::password_caller::{ask, PATH};
    let (me, relay) = ("123456789", "6f1c2a9e-relay");
    let server = FakeConsole::start(move |request| {
        if request.path == PATH
            && request.bearer() == Some("devtok")
            && request.headers.get("x-device-id").map(String::as_str) == Some(me)
            && request.body == json!({"session": relay, "secret": "s3cr3t"})
        {
            (200, named(me, relay, "Olga Operator", "console"))
        } else {
            (409, json!({"error": "not_confirmed", "reason": "wrong_secret"}))
        }
    });
    let check = |secret: &str| caller::CallerCheck { session: relay.to_owned(), secret: secret.to_owned() };
    let wait = Duration::from_secs(5);
    assert_eq!(
        block_on(ask(&server.console(), "devtok", me, &check("s3cr3t"), false, wait)).map(|n| n.name).as_deref(),
        Some("Olga Operator")
    );
    assert_eq!(server.requests_to(PATH).len(), 1);
    assert_eq!(block_on(ask(&server.console(), "devtok", me, &check("guessed"), false, wait)), None);
    assert_eq!(block_on(ask(&server.console(), "other", me, &check("s3cr3t"), false, wait)), None);

    // For the Allow prompt the question says so, and the server checks that
    // the account may connect (#1184)
    let prompt = FakeConsole::start(move |request| {
        if request.path == PATH && request.body == json!({"session": relay, "secret": "s3cr3t", "prompt": true}) {
            (200, named(me, relay, "Olga Operator", "desktop"))
        } else {
            (409, json!({"error": "not_confirmed", "reason": "no_permission"}))
        }
    });
    assert_eq!(
        block_on(ask(&prompt.console(), "devtok", me, &check("s3cr3t"), true, wait)).map(|n| n.name).as_deref(),
        Some("Olga Operator")
    );
    assert_eq!(block_on(ask(&prompt.console(), "devtok", me, &check("s3cr3t"), false, wait)), None);

    let slow = FakeConsole::start(move |_| {
        std::thread::sleep(Duration::from_millis(1500));
        (200, named(me, relay, "Olga Operator", "console"))
    });
    let start = Instant::now();
    assert_eq!(block_on(ask(&slow.console(), "devtok", me, &check("s3cr3t"), false, Duration::from_millis(300))), None);
    assert!(start.elapsed() < Duration::from_millis(1200), "{:?}", start.elapsed());
}

/// The generic Companion build is the Companion's package installed or not
/// (#718), and never in quick support.
#[test]
fn the_package_is_the_generic_build_or_the_installed_companion_but_never_quick_support() {
    use super::companion_package;
    assert!(companion_package(false, true, false), "the generic build before it is installed");
    assert!(companion_package(true, false, false), "the installed Companion");
    assert!(companion_package(true, true, false));
    assert!(!companion_package(false, false, false), "Desktop and incoming-only bundles");
    assert!(!companion_package(false, true, true), "quick support started from the package");
    assert!(!companion_package(true, true, true));
}

/// The generic Companion's program files open the Companion's home on each
/// system without anything installed (#718): the program .exe, the
/// portable zip, the app from the dmg and the Linux tar.gz. A support
/// invite in the file's name or a support link still starts quick support,
/// and the same files of an incoming-only bundle keep their own window.
#[test]
fn the_companions_program_opens_its_home_also_before_it_is_installed() {
    use super::{start_mode, StartFacts, StartMode::*};
    // The generic Companion's config, compiled in (common.rs): no
    // companion=Y, which only the install-time file adds
    let generic: HashMap<String, String> = [
        ("app-name", "NeoDesk Companion"),
        ("conn-type", "incoming"),
        ("disable-settings", "N"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let nobody_takes = |_: &super::Invite| false;
    const PROGRAM: &str = "NeoDesk-Companion-0.0.16-x64.exe";
    const TEMP_EXE: &str = r"C:\Users\ana\AppData\Local\Temp\neodesk\neodesk.exe";
    // (Windows, what was started, the packed file's name)
    let programs: [(bool, &str, Option<&str>); 8] = [
        (true, r"C:\Users\ana\Downloads\NeoDesk-Companion-0.0.16-x64.exe", None),
        (true, TEMP_EXE, Some(PROGRAM)),
        (true, r"C:\Users\ana\Downloads\NeoDesk-Companion-0.0.16-x64\neodesk.exe", None),
        (true, r"C:\Program Files\NeoDesk Companion\neodesk.exe", None),
        (false, "/Volumes/NeoDesk Companion/NeoDesk Companion.app/Contents/MacOS/NeoDesk Companion", None),
        (false, "/Users/ana/Downloads/NeoDesk Companion.app/Contents/MacOS/NeoDesk Companion", None),
        (false, "/Applications/NeoDesk Companion.app/Contents/MacOS/NeoDesk Companion", None),
        (false, "/home/ana/Downloads/NeoDesk-Companion-0.0.16-Linux-x64/usr/share/neodesk/neodesk", None),
    ];
    for (windows, exe, packed) in programs {
        let facts = StartFacts {
            exe: Some(exe),
            packed,
            args: &[],
            quick_env: false,
            hard: &generic,
            companion_env: None,
            debug: false,
            companion_build: true,
            windows,
            companion_takes: &nobody_takes,
        };
        let (mode, invite, _) = start_mode(&facts);
        assert_eq!(mode, Companion, "{exe}");
        assert!(invite.is_none(), "{exe}");
        let (mode, _, _) = start_mode(&StartFacts {
            companion_build: false,
            ..facts
        });
        assert_eq!(mode, IncomingOnly, "{exe} of an incoming-only bundle");
        for args in [
            vec!["neodesk://support/desk.example.com/ABCDEF23".to_owned()],
            vec!["--join".to_owned(), "https://desk.example.com/s/ABCDEF23".to_owned()],
        ] {
            let (mode, invite, _) = start_mode(&StartFacts {
                args: &args,
                ..facts
            });
            assert_eq!(mode, QuickSupport, "{exe} {args:?}");
            assert_eq!(invite.map(|i| i.code), Some("ABCDEF23".to_owned()));
        }
        let (mode, _, _) = start_mode(&StartFacts {
            args: &["--cm".to_owned()],
            quick_env: true,
            ..facts
        });
        assert_eq!(mode, QuickSupport, "--cm of quick support from {exe}");
        let install = ["--install-companion".to_owned(), "request.txt".to_owned()];
        let (mode, _, _) = start_mode(&StartFacts {
            args: &install,
            ..facts
        });
        assert_eq!(mode, Companion, "Install from {exe}");
    }
    // A support invite in the name of the Companion's file: quick support,
    // also through the packer and as a browser's copy
    for (exe, packed) in [
        ("NeoDesk-Companion-desk.example.com-ABCDEF23.exe", None),
        (TEMP_EXE, Some("NeoDesk-Companion-desk.example.com-ABCDEF23.exe")),
        (r"C:\Users\ana\Downloads\NeoDesk-Companion-desk.lan_http-ABCDEF23 (1).exe", None),
    ] {
        let (mode, invite, file_name) = start_mode(&StartFacts {
            exe: Some(exe),
            packed,
            args: &[],
            quick_env: false,
            hard: &generic,
            companion_env: None,
            debug: false,
            companion_build: true,
            windows: true,
            companion_takes: &nobody_takes,
        });
        assert_eq!(mode, QuickSupport, "{exe}");
        assert_eq!(invite.map(|i| i.code), Some("ABCDEF23".to_owned()), "{exe}");
        assert!(file_name.is_some(), "{exe}");
    }
    // NeoDesk Desktop, also installed by its MSI with SERVER=, whose
    // install-time file has no companion=Y: Desktop
    let none = HashMap::new();
    let (mode, _, _) = start_mode(&StartFacts {
        exe: Some(r"C:\Program Files\NeoDesk Desktop\neodesk.exe"),
        packed: None,
        args: &[],
        quick_env: false,
        hard: &none,
        companion_env: None,
        debug: false,
        companion_build: false,
        windows: true,
        companion_takes: &nobody_takes,
    });
    assert_eq!(mode, Desktop);
}

/// What the Companion's window says about installing it, on each system.
#[test]
fn the_companion_offers_its_install_where_it_can_be_installed() {
    use super::{install_offer, InstallOffer::*, System::*};
    // (system, installed here, this is that install, has a server to install for)
    let cases = [
        (Windows, false, false, true, Install),
        (Windows, false, false, false, WhileOpen),
        (Windows, true, false, true, OpenInstalled),
        (Windows, true, true, true, Nothing),
        (MacOs, false, false, true, MoveToApplications),
        (MacOs, true, true, true, Nothing),
        (Linux, false, false, true, WhileOpen),
        (Linux, true, true, true, Nothing),
    ];
    for (system, here, this_is_it, can, want) in cases {
        assert_eq!(
            install_offer(true, false, system, here, this_is_it, can),
            want,
            "{system:?} installed {here} this {this_is_it} server {can}"
        );
        assert_eq!(
            install_offer(true, true, system, here, this_is_it, can),
            Nothing,
            "the installed Companion on {system:?}"
        );
        assert_eq!(
            install_offer(false, false, system, here, this_is_it, can),
            Nothing,
            "not the Companion on {system:?}"
        );
    }
}

/// Install writes the server the program joined into the install-time file,
/// as the installer takes it; without a server and key there is nothing to
/// install for.
#[test]
fn install_takes_the_server_the_program_joined() {
    use super::own_install_file_of;
    let file = own_install_file_of(
        " desk.example.com:21116 ",
        "a2V5PQ==",
        "https://desk.example.com",
        "https://desk.example.com:3375",
    )
    .expect("a file to install with");
    assert!(file.companion);
    assert_eq!(file.server, "desk.example.com:21116");
    assert_eq!(file.key, "a2V5PQ==");
    assert_eq!(file.api, "https://desk.example.com");
    assert_eq!(file.console, "https://desk.example.com:3375");
    assert!(!file.has_secrets(), "no token, no admission");
    assert!(own_install_file_of("", "a2V5PQ==", "", "").is_none());
    assert!(own_install_file_of("desk.example.com", "", "", "").is_none());
}

/// The service's update writes the server of the settings into the install-time
/// file when the service's note allows it, or has nothing to say about one yet.
#[test]
fn an_update_writes_only_a_server_that_is_allowed() {
    use super::update_server;
    use crate::server_rights::{OPEN, OPTION};
    use hbb_common::config::Config;
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    for (note, writes) in [(OPEN, false), ("b3RoZXI=", false), ("a2V5PQ==", true), ("", true)] {
        Config::set_options(HashMap::from([
            ("custom-rendezvous-server".to_owned(), "desk.example.com".to_owned()),
            ("key".to_owned(), "a2V5PQ==".to_owned()),
            (OPTION.to_owned(), note.to_owned()),
        ]));
        assert_eq!(update_server(true).is_some(), writes, "{note:?}");
        assert!(update_server(false).is_none(), "another account's settings, {note:?}");
    }
}

/// Resets the generic build of this thread when a test ends.
struct GenericBuild;

impl GenericBuild {
    fn set(generic: bool) -> Self {
        super::GENERIC_BUILD_FOR_TEST.with(|g| g.set(Some(generic)));
        GenericBuild
    }
}

impl Drop for GenericBuild {
    fn drop(&mut self) {
        super::GENERIC_BUILD_FOR_TEST.with(|g| g.set(None));
    }
}

/// A new install that runs as the service's account takes the server in the
/// service's settings when it is allowed there. A person's install takes theirs.
#[test]
fn an_install_as_the_service_takes_only_a_server_that_is_allowed() {
    use crate::server_rights::{OPEN, OPTION};
    use hbb_common::config::Config;
    struct Forget;
    impl Drop for Forget {
        fn drop(&mut self) {
            super::TEST_SERVICE.with(|cell| cell.set(None));
        }
    }
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let _generic = GenericBuild::set(true);
    let _forget = Forget;
    for (note, takes) in [(OPEN, false), ("b3RoZXI=", false), ("a2V5PQ==", true), ("", true)] {
        Config::set_options(HashMap::from([
            ("custom-rendezvous-server".to_owned(), "desk.example.com".to_owned()),
            ("key".to_owned(), "a2V5PQ==".to_owned()),
            (OPTION.to_owned(), note.to_owned()),
        ]));
        for (service, takes) in [(true, takes), (false, true)] {
            super::TEST_SERVICE.with(|cell| cell.set(Some(service)));
            assert_eq!(super::install_time_file(None, false).is_some(), takes, "{note:?}, {service}");
        }
    }
}

/// The two meanings of "the Companion" (#718): the package opens the
/// Companion's window and lets a caller in by a click only; what an
/// installed, managed computer does stays off until it is installed.
#[test]
fn before_it_is_installed_the_companion_takes_a_click_and_nothing_of_a_managed_computer() {
    use super::companion_policy;
    // click_only()/refuses_unencrypted() read in_support_session() and the
    // console password, which other tests change; hold the lock they hold and
    // read an isolated config, so none of them runs alongside this one.
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let generic = GenericBuild::set(true);
    assert!(super::is_companion_package());
    assert!(!super::is_installed_companion());
    // The Companion's window: no password, only the person's click
    assert!(super::click_only());
    assert!(super::refuses_unencrypted(false));
    assert!(!super::logon_screen_password_allowed(true, true));
    assert_eq!(
        super::full_client_approval(),
        companion_policy::FullClientApproval::AsToday
    );
    assert!(super::companion::lifts_pause(super::is_companion_package(), "Y"));
    // Nothing of an installed, managed computer
    assert!(!super::relay_only());
    assert!(super::unattended_line().is_null());
    assert!(!super::unattended::may_vouch_here(
        super::is_companion_package(),
        false,
        super::is_quick_support(),
        companion_policy::FullClientApproval::Vouched,
    ));
    assert!(companion_policy::telemetry_command_refused(
        true,
        super::is_installed_companion(),
        "fleet.inventory"
    ));
    assert!(companion_policy::fleet_refused(true, super::is_installed_companion()));
    // The same app without the generic build is an incoming-only bundle
    drop(generic);
    let _bundle = GenericBuild::set(false);
    assert!(!super::is_companion_package());
    assert!(!super::click_only());
    assert_eq!(super::refuses_unencrypted(false), super::in_support_session());
    assert!(super::logon_screen_password_allowed(true, true));
}

/// The state the window reads names the offer: on Linux, where nothing
/// installs the Companion, it works while its window is open.
#[cfg(target_os = "linux")]
#[test]
fn the_state_of_the_companions_program_names_its_offer() {
    let generic = GenericBuild::set(true);
    let state: Value = serde_json::from_str(&super::local_state_json()).unwrap();
    assert_eq!(state["companionInstall"], "whileOpen");
    drop(generic);
    let _bundle = GenericBuild::set(false);
    let state: Value = serde_json::from_str(&super::local_state_json()).unwrap();
    assert_eq!(state["companionInstall"], "");
}

/// A join with no app running, on settings without the note about the server
/// (server_rights.rs): the joined server isn't allowed by it, and one the
/// computer had before stays allowed.
#[test]
fn a_join_allows_no_server_and_keeps_the_one_from_before() {
    use crate::server_rights::{import_allows, OPEN, OPTION};
    use hbb_common::config::Config;
    if crate::core_main::is_root() {
        return; // An administrator's join is another matter
    }
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    for (had, joined, noted, allowed) in [
        ("", "NEW", OPEN, false),
        ("OLD", "OLD", "OLD", true),
        ("OLD", "NEW", "OLD", false),
    ] {
        let mut options = Config::get_options();
        options.remove(OPTION);
        options.insert("key".to_owned(), had.to_owned());
        Config::set_options(options);
        super::take_join_options(vec![("key".to_owned(), joined.to_owned())], true).unwrap();
        assert_eq!(Config::get_option("key"), joined);
        assert_eq!(Config::get_option(OPTION), noted, "{had:?} {joined}");
        // What an administrator's install makes of these settings
        assert_eq!(import_allows(true, &Config::get_option(OPTION), joined), allowed, "{had:?} {joined}");
    }
}

/// An administrator's join: the console's answer over plain HTTP sets the
/// server, and `--allow-server` allows it. A server that is allowed already
/// stays so with its key and API address.
#[test]
fn a_join_over_plain_http_leaves_the_server_to_the_administrators_word() {
    use crate::server_rights::{allow, granted, test_installed, Shown, OPEN, OPTION};
    use hbb_common::config::Config;
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";
    const API: &str = "http://desk.example:21121";
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let _installed = test_installed(true);
    let _administrator = crate::core_main::test_administrator();
    let console = FakeConsole::start(|_| {
        let server = json!({"id_server": "desk.example", "api_server": API, "key": KEY});
        (200, json!({"success": true, "server": server, "device_token": "t0k"}))
    });
    let joined = block_on(async {
        let http = Http::new(console.console()).await?;
        redeem_join(&http, "ABCDEF23", &device(), &[]).await
    })
    .unwrap();
    for (noted, key, api, https, allowed) in [
        (OPEN, "", "", false, false),
        (OPEN, "", "", true, true),
        (KEY, KEY, API, false, true),
        (OTHER, OTHER, API, false, false),
        (KEY, KEY, "http://other.example:21121", false, false),
        (OTHER, OTHER, API, true, true),
        // Before the service started for the first time
        ("", "", "", false, false),
        ("", KEY, API, false, true),
    ] {
        let mut options = Config::get_options();
        for (name, value) in [
            ("custom-rendezvous-server", "desk.example"),
            ("key", key),
            ("api-server", api),
            (OPTION, noted),
        ] {
            options.insert(name.to_owned(), value.to_owned());
        }
        Config::set_options(options);
        let answered = Console { https, ..console.console() };
        super::apply_join(&joined, "123456789", &answered, https).unwrap();
        assert_eq!(Config::get_option("key"), KEY);
        crate::server_rights::settle_before_ipc(crate::POSTFIX_SERVICE);
        assert_eq!(granted(), allowed, "{noted:?} {key:?} {api} {https}");
        assert_eq!(Config::get_option(OPTION), if allowed { KEY } else { OPEN });
        assert!(super::server_to_compare(&Config::get_options()).starts_with(&format!("Server: {API}\nKey: {KEY}\n")));
        assert!(allow(&Shown::of(&Config::get_options()).unwrap().to_text()));
        assert!(granted());
    }
    assert_eq!(super::server_to_compare(&HashMap::new()), "");
}

/// Where a code without a link goes after a join: to the console the answer
/// named, but over plain HTTP to none that says https.
#[test]
fn a_later_code_goes_to_the_console_as_it_answered() {
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    const LINK: &str = "http://10.0.0.5:3375";
    for (link, named, known) in [
        (LINK, "https://desk.example", Some(LINK)),
        (LINK, "https://10.0.0.5:5443", Some(LINK)),
        (LINK, "http://desk.example:3375", Some("http://desk.example:3375")),
        (LINK, "HTTPS://desk.example", Some(LINK)),
        (LINK, "desk.example", Some(LINK)),
        (LINK, "", None),
        ("https://desk.example", "https://desk.example:8443", Some("https://desk.example:8443")),
        ("https://desk.example", "http://desk.example", Some("http://desk.example")),
        ("https://desk.example", "", None),
    ] {
        let joined = super::Joined {
            server: ServerSettings { id_server: "desk.example".to_owned(), ..Default::default() },
            device_token: "t0k".to_owned(),
            device_name: String::new(),
            folder_id: None,
            console: named.to_owned(),
        };
        hbb_common::config::Config::set_options(HashMap::new());
        let answered = Console::from_base(link).unwrap();
        super::apply_join(&joined, "123456789", &answered, answered.https).unwrap();
        assert_eq!(super::known_console().map(|console| console.base()).as_deref(), known, "{link} {named}");
    }
}

/// The question after a join over plain HTTP ends by itself.
#[test]
fn only_a_yes_in_time_allows_the_joined_server() {
    let soon = Duration::from_secs(20);
    let says = |line: Option<&'static str>| super::said_yes(soon, move || line.map(str::to_owned));
    assert!(says(Some("y\n")) && says(Some(" Yes\r\n")));
    assert!(!says(Some("n\n")) && !says(Some("\n")) && !says(Some("")) && !says(None));
    let (_open, never) = std::sync::mpsc::channel::<String>();
    assert!(!super::said_yes(Duration::from_millis(50), move || never.recv().ok()));
}

/// `--join <link> --key <key>`: the key is compared before anything is stored,
/// and a key that is none before the code is used.
#[test]
fn a_join_with_a_key_counts_only_at_the_server_that_has_it() {
    use hbb_common::config::Config;
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    Config::set_id("123456789");
    // All settings, the account of the Headless shell among them, and how the last join came
    let stored = || (Config::get_options(), [KEY, OTHER].map(crate::server_rights::came_over_http));
    let console = FakeConsole::start(|_| {
        let server = json!({"id_server": "127.0.0.1", "api_server": "http://127.0.0.1:21121", "key": KEY});
        (200, json!({"success": true, "server": server, "device_token": "t0k"}))
    });
    let join = |key: &str, api: Option<&str>| {
        let asked = super::Asked {
            key: Some(key.to_owned()),
            api: api.and_then(crate::server_rights::plain_address),
            shell: Some(crate::headless::JoinShell { user: "ops".to_owned(), root: true }),
        };
        super::join_with(Some(console.console()), "ABCDEF23", &|joined, answered| {
            super::accept_asked(joined, answered, &asked, None)
        })
    };
    const API: &str = "http://10.0.0.5:21121";
    // Without what a test before this one left there
    Config::set_option(crate::server_rights::OVER_HTTP.to_owned(), String::new());
    let before = stored();
    for (key, api, both) in [(OTHER, None, [KEY, OTHER]), (KEY, Some(API), ["http://127.0.0.1:21121", API])] {
        let why = match join(key, api) {
            Err(OnboardError::NotSaved(why)) => why,
            other => panic!("another server was taken: {:?}", other.map(|_| ())),
        };
        assert!(both.iter().all(|one| why.contains(one)), "{why}");
        assert!(why.contains(&console.console().host_port()), "{why}");
        assert_eq!(stored(), before);
    }
    assert_eq!(super::printable("\u{1b}[2J\u{202e}\n"), r"\u{1b}[2J\u{202e}\n");
    assert!(join(KEY, None).is_ok());
    assert_eq!(Config::get_option("key"), KEY);
    // An administrator's join allows the server with its key, and not without it
    let _administrator = crate::core_main::test_administrator();
    for (key, allowed) in [(None, crate::server_rights::OPEN), (Some(KEY.to_owned()), KEY)] {
        let asked = super::Asked { key, ..Default::default() };
        super::join_with(Some(console.console()), "ABCDEF23", &|joined, answered| {
            super::accept_asked(joined, answered, &asked, None)
        }).unwrap();
        assert_eq!(Config::get_option(crate::server_rights::OPTION), allowed);
        // Kept with the server's settings: whoever allows it later is told
        assert_eq!(crate::server_rights::came_over_http(KEY), allowed != KEY);
    }

    let with = |args: &[&str], link: bool| {
        let args: Vec<_> = ["--join", "INVITE"].iter().chain(args).map(|arg| arg.to_string()).collect();
        super::join_server(&args, link).map(|asked| (asked.key, asked.api))
    };
    let of = |args: &[&str]| with(args, true);
    let key = Some(KEY.to_owned());
    assert_eq!(of(&[]), Ok((None, None)));
    assert_eq!(of(&["--key", KEY]), Ok((key.clone(), None)));
    assert_eq!(of(&["--shell-user", "ops", "--key", KEY]), Ok((key.clone(), None)));
    assert_eq!(of(&["--key", KEY, "--shell-user", "ops"]), Ok((key.clone(), None)));
    assert_eq!(of(&["--api", &format!("{API}/"), "--key", KEY]), Ok((key, Some(API.to_owned()))));
    for wrong in [
        &["--key"][..],
        &["--key", "--shell-user", "ops"],
        &["--key", "abc"],
        &["--key", &KEY[..43]],
        &["--key", KEY, "--api"],
        &["--key", KEY, "--api", "10.0.0.5:21121"],
        &["--key", KEY, "--api", "http://10.0.0.5:21121/client-api"],
        &["--api", API],
        &["--key", KEY, "--key", KEY],
        &["--key", KEY, "--api", API, "--api", API],
    ] {
        assert!(of(wrong).is_err(), "{wrong:?}");
    }
    assert!(of(&["--api", API]).unwrap_err().contains("--key"));
    // A code alone goes to the console of an earlier join, whatever that is
    assert!(with(&["--key", KEY], false).unwrap_err().contains("join link"));
    assert_eq!(with(&[], false), Ok((None, None)));
}

/// A `--join` that may move the installed Companion asks when nothing vouches for
/// the server, and what the administrator says counts.
#[test]
fn a_command_asks_about_a_server_that_nothing_vouches_for() {
    let joined = super::Joined {
        server: ServerSettings {
            id_server: "desk.example".to_owned(),
            key: "KEY".to_owned(),
            ..Default::default()
        },
        device_token: "t0k".to_owned(),
        device_name: String::new(),
        folder_id: None,
        console: String::new(),
    };
    for (link, key, asks) in [
        ("http://desk.example:3375", None, true),
        ("http://desk.example:3375", Some("KEY"), false),
        ("http://10.0.0.5:3375", Some("KEY"), true),
        ("https://desk.example", None, false),
        ("http://desk.example:3375", Some("OTHER"), false),
    ] {
        let asked = super::Asked { key: key.map(str::to_owned), ..Default::default() };
        let answered = Console::from_base(link).unwrap();
        for yes in [true, false] {
            let count = std::cell::Cell::new(0);
            let question = |_: &super::Joined, why: &str, _: &str| {
                assert!(!why.is_empty());
                count.set(count.get() + 1);
                if yes { Ok(true) } else { Err(OnboardError::NotAllowed) }
            };
            let word = super::accept_asked(&joined, &answered, &asked, Some(&question));
            assert_eq!(count.get(), usize::from(asks), "{link} {key:?}");
            assert_eq!(word.is_ok(), key != Some("OTHER") && (yes || !asks), "{link} {key:?} {yes}");
            assert!(word.map_or(true, |allows| allows));
        }
    }
}

/// The right key over plain HTTP allows the server when its answer stays on the
/// link's host or names the API address after `--api`. Over HTTPS both are
/// compared, and the addresses are the server's.
#[test]
fn the_key_vouches_for_a_server_on_the_links_host() {
    let vouched_at = |link: &str, api: &str, console: &str, key: Option<&str>, asked_api: Option<&str>| {
        let joined = super::Joined {
            server: ServerSettings {
                id_server: "desk.example:21116".to_owned(),
                api_server: api.to_owned(),
                key: "KEY".to_owned(),
                ..Default::default()
            },
            device_token: "t0k".to_owned(),
            device_name: String::new(),
            folder_id: None,
            console: console.to_owned(),
        };
        let asked = super::Asked {
            key: key.map(str::to_owned),
            api: asked_api.map(|api| crate::server_rights::plain_address(api).unwrap()),
            shell: None,
        };
        super::vouched(&joined, &Console::from_base(link).unwrap(), &asked)
    };
    let vouched = |link: &str, api: &str, console: &str, key: Option<&str>| vouched_at(link, api, console, key, None);
    const LINK: &str = "http://desk.example:3375";
    for (api, console, right) in [
        ("http://desk.example:21121", "http://desk.example:3375", true),
        // Without an API address the ID server's host has it
        ("", "", true),
        ("https://DESK.example", LINK, true),
        ("https://desk.example/client-api", LINK, false),
        ("https://other.example", LINK, false),
        ("http://desk.example:21121", "https://other.example", false),
        ("http://desk.example.other.example", LINK, false),
        ("http://desk.example@other.example", LINK, false),
        (r"http://other.example\@desk.example", LINK, false),
        ("desk.example:21121", LINK, false),
    ] {
        assert_eq!(vouched(LINK, api, console, Some("KEY")), Ok(right), "{api} {console}");
        assert_eq!(vouched(LINK, api, console, None), Ok(false));
        assert_eq!(vouched("https://desk.example", api, console, Some("KEY")), Ok(true));
        assert_eq!(vouched("https://desk.example", api, console, None), Ok(true));
        for link in [LINK, "https://desk.example"] {
            assert!(vouched(link, api, console, Some("OTHER")).is_err());
        }
    }
    // The ID server and the relay as well, with and without `--api`
    const API: &str = "http://10.0.0.5:21121";
    let answer = |link: &str, id_server: &str, relay: &str, api: &str, given: Option<&str>| {
        let server = ServerSettings {
            id_server: id_server.to_owned(),
            relay_server: relay.to_owned(),
            api_server: api.to_owned(),
            key: "KEY".to_owned(),
        };
        let joined = super::Joined {
            server,
            device_token: "t0k".to_owned(),
            device_name: String::new(),
            folder_id: None,
            console: String::new(),
        };
        let asked = super::Asked { key: Some("KEY".to_owned()), api: given.map(str::to_owned), shell: None };
        super::vouched(&joined, &Console::from_base(link).unwrap(), &asked)
    };
    for (id_server, relay, given, right) in [
        ("desk.example:21116", "desk.example:21117", None, true),
        ("DESK.example", "", None, true),
        ("other.example", "", None, false),
        ("other.example", "", Some(API), false),
        ("desk.example", "other.example:21117", None, false),
        ("desk.example", "other.example:21117", Some(API), false),
        ("10.0.0.5:21116", "10.0.0.5:21117", None, false),
        ("10.0.0.5:21116", "10.0.0.5:21117", Some(API), true),
        ("10.0.0.5", "desk.example", Some(API), true),
        ("other@desk.example", "", None, false),
        ("desk.example/x", "", None, false),
        ("", "", None, false),
    ] {
        let api = given.unwrap_or("http://desk.example:21121");
        assert_eq!(answer(LINK, id_server, relay, api, given), Ok(right), "{id_server} {relay} {given:?}");
        assert_eq!(answer("https://desk.example", id_server, relay, api, given), Ok(true));
    }
    // An address in brackets, and another one of the same server
    for (api, right) in [("http://[fd00::5]:21121", true), (API, false)] {
        for id_server in ["fd00::5", "[FD00:0::5]:21116"] {
            assert_eq!(answer("http://[fd00::5]:3375", id_server, "[fd00::5]:21117", api, None), Ok(right), "{id_server} {api}");
        }
    }

    let named = |link: &str, api: &str, console: &str| vouched_at(link, api, console, Some("KEY"), Some(API));
    assert_eq!(named(LINK, API, LINK), Ok(true));
    assert_eq!(named(LINK, &format!("{API}/"), LINK), Ok(true));
    assert_eq!(named(LINK, "HTTP://10.0.0.5:21121", LINK), Ok(true));
    assert!(named(LINK, &format!("{API}/client-api"), LINK).is_err());
    assert_eq!(named(LINK, API, "http://10.0.0.6:3375"), Ok(false));
    for link in [LINK, "https://desk.example"] {
        for api in ["http://10.0.0.5:21122", "https://10.0.0.5:21121", "http://desk.example:21121", ""] {
            let Err(OnboardError::NotSaved(why)) = named(link, api, LINK) else {
                panic!("{link} with {api}");
            };
            assert!(why.contains("another API address"), "{why}");
        }
    }
}

/// `--join` names the address that kept the server waiting, and `--api` where that
/// would help, without the address of the answer.
#[test]
fn a_join_that_waits_names_the_address() {
    let because = |key: Option<&str>, given: Option<&str>, [api, id_server, relay, console]: [&str; 4]| {
        let joined = super::Joined {
            server: ServerSettings {
                id_server: id_server.to_owned(),
                relay_server: relay.to_owned(),
                api_server: api.to_owned(),
                key: "KEY".to_owned(),
            },
            device_token: String::new(),
            device_name: String::new(),
            folder_id: None,
            console: console.to_owned(),
        };
        let asked = super::Asked {
            key: key.map(str::to_owned),
            api: given.map(str::to_owned),
            shell: None,
        };
        super::waits_because(&joined, &Console::from_base("http://desk.example:3375").unwrap(), &asked)
    };
    const API: &str = "http://10.0.0.5:21121";
    const HERE: &str = "http://desk.example:21121";
    const KEY: Option<&str> = Some("KEY");
    for (key, given, answer, why, api_helps) in [
        (None, None, [API, "10.0.0.5", "", ""], "The join went over plain HTTP", false),
        (KEY, None, [API, "10.0.0.5", "", ""], "API address http://10.0.0.5:21121 is on another host than the link", true),
        (KEY, None, ["http://desk.example/api", "desk.example", "", ""], "API address http://desk.example/api has more", false),
        (KEY, None, ["http://$(id).example", "desk.example", "", ""], "API address http://$(id).example is on another", false),
        (KEY, None, [HERE, "other.example", "", ""], "ID server other.example is on another host than the link", false),
        (KEY, Some(API), [API, "10.0.0.5", "a\u{1b}[2J", ""], r"relay server a\u{1b}[2J is on another host", false),
        (KEY, Some(API), [API, "10.0.0.5", "", "http://10.0.0.6"], "console http://10.0.0.6 is on another host", false),
    ] {
        let (said, helps) = because(key, given, answer);
        assert!(said.contains(why), "{said}");
        assert_eq!(helps, api_helps, "{said}");
    }
}

/// The Companion that is offered after quick support: the install asks about a
/// server whose console was reached over plain HTTP.
#[test]
fn the_offer_after_quick_support_knows_how_its_server_was_reached() {
    let answer = |admission: &str| support::Redeemed {
        token: "t0k".to_owned(),
        session_id: "7".to_owned(),
        supporter: "Mara".to_owned(),
        company: String::new(),
        server: ServerSettings {
            id_server: "desk.example".to_owned(),
            // Whatever the answer names doesn't count
            api_server: "https://desk.example".to_owned(),
            key: "a2V5PQ==".to_owned(),
            ..Default::default()
        },
        console: "https://desk.example".to_owned(),
        offer_admission: admission.to_owned(),
    };
    for https in [true, false] {
        let console = Console { https, host: "desk.example".to_owned(), port: None };
        let offer = super::Offer::of(&console, &answer("adm1t")).unwrap();
        assert_eq!(offer.over_http, !https);
        assert_eq!(offer.file.console, console.base());
        assert_eq!((offer.file.key.as_str(), offer.file.admission.as_str()), ("a2V5PQ==", "adm1t"));
        assert!(super::Offer::of(&console, &answer("")).is_none());
    }
}

/// The Companion's own package asks about a server this person joined over
/// plain HTTP, and about no other: not about one over HTTPS, one whose key came
/// another way, or the one of a Companion that is installed.
#[test]
fn the_companions_package_asks_about_a_server_joined_over_plain_http() {
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let joined = |https: bool| {
        let (name, value) = crate::server_rights::way("MINE", https);
        hbb_common::config::Config::set_option(name.to_owned(), value);
    };
    joined(false);
    assert!(super::install_asks_about_server("MINE", false));
    assert!(!super::install_asks_about_server("MINE", true));
    assert!(!super::install_asks_about_server("GIVEN", false));
    joined(true);
    assert!(!super::install_asks_about_server("MINE", false));
}

/// The Companion on a Mac offers to let its server manage the computer when the
/// server came over HTTPS, whatever API address it names.
#[test]
fn the_offer_on_a_mac_leaves_out_a_server_joined_over_plain_http() {
    use hbb_common::config::Config;
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    let _turn = crate::ipc::device_key_tests::lock();
    let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
    let _companion = GenericBuild::set(true);
    for (name, value) in [("custom-rendezvous-server", "desk.example"), ("key", KEY), ("api-server", "https://desk.example")] {
        Config::set_option(name.to_owned(), value.to_owned());
    }
    for https in [false, true] {
        let (name, value) = crate::server_rights::way(KEY, https);
        Config::set_option(name.to_owned(), value);
        assert_eq!(super::mac_managed_file(false).is_some(), https);
    }
}

/// The offer's install asks about its server when that was reached over plain HTTP.
#[test]
fn the_install_after_quick_support_is_told_to_ask() {
    let request = std::path::Path::new("request.txt");
    let told = |over_http: bool| {
        let arguments = super::install_companion_arguments(request, over_http);
        assert_eq!(arguments[..2], [super::INSTALL_COMPANION_ARG, "request.txt"]);
        arguments.get(2).cloned()
    };
    assert_eq!(told(true), Some(super::ASK_ARG.into()));
    assert_eq!(told(false), None);
}

/// The question of the elevated install, from the file it installs.
#[test]
fn the_install_asks_about_the_server_in_its_file() {
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    let ask = |text: String, answer: bool| {
        let mut asked = None;
        let agreed = super::ask_about_server(&text, |hosts, key, confirmed| {
            asked = Some((hosts.to_owned(), key.to_owned(), confirmed));
            answer
        });
        (agreed, asked)
    };
    let file = format!("companion=Y\nserver=desk.example\nkey={KEY}\napi=http://desk.example:21121\n");
    let question = Some(("http://desk.example:21121".to_owned(), KEY.to_owned(), false));
    assert_eq!(ask(file.clone(), true), (true, question.clone()));
    assert_eq!(ask(file.clone(), false), (false, question));
    // The same with an address on https, which came the same way
    let secure = file.replace("http://", "https://");
    let question = Some(("desk.example:21121".to_owned(), KEY.to_owned(), false));
    assert_eq!(ask(secure, true), (true, question));
    // Nothing the administrator could read, so nothing is installed
    for unclear in [String::new(), file.replace(KEY, "a2V5"), file.replace("http://", "http://desk@")] {
        assert_eq!(ask(unclear, true), (false, None));
    }
}

/// neodeskapp/neodesk#1017: the server's decision about unattended access
/// sits in the service's option. Only a sealed answer's field changes it,
/// an answer without the field (an older server, or none while the device
/// is offline) keeps it, and the window can neither change nor drop it.
#[test]
fn the_servers_decision_closes_the_permanent_password_until_the_server_opens_it() {
    use super::unattended_off::OPTION;
    use hbb_common::config::Config;
    // Tests under this lock put the whole config back at their end
    let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = Config::get_option(OPTION);
    Config::set_option(OPTION.to_owned(), String::new());
    assert!(!super::permanent_password_refused(), "never decided: as before");
    super::note_unattended_access(None);
    assert!(!super::permanent_password_refused(), "an older server decides nothing");

    super::note_unattended_access(Some(&json!("off")));
    assert!(super::permanent_password_refused());
    super::note_unattended_access(None);
    assert!(super::permanent_password_refused(), "no field: the last decision holds");

    let current = Config::get_options();
    let mut opened: HashMap<String, String> = [
        (OPTION.to_owned(), "on".to_owned()),
        ("other".to_owned(), "x".to_owned()),
    ]
    .into();
    super::keep_service_options(&mut opened, &current);
    assert_eq!(opened.get(OPTION).map(String::as_str), Some("off"), "the window opened it");
    assert_eq!(opened.get("other").map(String::as_str), Some("x"));
    let mut dropped: HashMap<String, String> = HashMap::new();
    super::keep_service_options(&mut dropped, &current);
    assert_eq!(dropped.get(OPTION).map(String::as_str), Some("off"), "the window dropped it");

    super::note_unattended_access(Some(&json!("on")));
    assert!(!super::permanent_password_refused());
    super::note_unattended_access(Some(&json!(true)));
    assert!(super::permanent_password_refused(), "a field of another kind is off");
    super::note_unattended_access(Some(&json!("none")));
    assert!(!super::permanent_password_refused());
    assert_eq!(Config::get_option(OPTION), "");
    let mut added: HashMap<String, String> = [(OPTION.to_owned(), "off".to_owned())].into();
    super::keep_service_options(&mut added, &Config::get_options());
    assert_eq!(added.get(OPTION), None, "nor can the window close it");
    Config::set_option(OPTION.to_owned(), before);
}

/// W109: an administrator's clear of the server's decision is in the
/// device audit file, with the value it removed; a clear when there was
/// none writes nothing.
#[test]
fn the_clear_of_the_servers_decision_is_in_the_device_audit_file() {
    use super::unattended_off::OPTION;
    use hbb_common::audit::{AccessChange, DeviceEvent, ServerDecision};
    use hbb_common::config::Config;
    // Tests under this lock put the whole config back at their end
    let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = Config::get_option(OPTION);
    crate::device_audit::take_test_emitted();
    for (kept, old) in [("off", ServerDecision::Off), ("on", ServerDecision::On), ("garbled", ServerDecision::Off)] {
        Config::set_option(OPTION.to_owned(), kept.to_owned());
        assert!(super::clear_unattended_access(), "{kept}");
        assert_eq!(Config::get_option(OPTION), "");
        assert_eq!(
            crate::device_audit::take_test_emitted(),
            vec![DeviceEvent::UnattendedChanged(AccessChange::ServerDecision { old })],
            "{kept}"
        );
    }
    assert!(!super::clear_unattended_access(), "nothing to clear");
    assert!(crate::device_audit::take_test_emitted().is_empty(), "a clear of nothing writes nothing");
    Config::set_option(OPTION.to_owned(), before);
}

/// Only a Desktop --join as root from a join link makes the computer managed.
/// A bare code as root is turned away (use the link), and a join that is not a
/// root Desktop on the command line just joins.
#[cfg(target_os = "linux")]
#[test]
fn only_a_root_desktop_join_from_an_https_link_manages_the_computer() {
    use super::{managed_join, ManagedJoin::*};
    // managed_join(headless, companion, root, has_console, console_https)
    // Desktop (not Headless, not a Companion) as root: only an https link
    // manages; an http link and a bare code join as before.
    assert_eq!(managed_join(false, false, true, true, true), Manage);
    assert_eq!(managed_join(false, false, true, true, false), Ordinary);
    assert_eq!(managed_join(false, false, true, false, false), Ordinary);
    // A Companion stays an ordinary join even from an https link as root.
    assert_eq!(managed_join(false, true, true, true, true), Ordinary);
    // Not root (a person's join), whatever the invite: an ordinary join, so a
    // join in a window writes no managed file. Nothing changes for it.
    assert_eq!(managed_join(false, false, false, true, true), Ordinary);
    assert_eq!(managed_join(false, false, false, true, false), Ordinary);
    assert_eq!(managed_join(false, false, false, false, false), Ordinary);
    // NeoDesk Headless never manages a desktop this way; it enrolls.
    assert_eq!(managed_join(true, false, true, true, true), Ordinary);
}

#[cfg(target_os = "linux")]
#[test]
fn leave_server_takes_only_a_clear_no_as_nothing_to_leave() {
    use super::{leave_first_step as step, LeaveFirst::*};
    // With no file of its own, the service's word decides.
    assert_eq!(step(false, Some(false)), NothingToLeave);
    assert_eq!(step(false, Some(true)), Proceed);
    // Silence (the service is down) is not a "no": ask for the service rather
    // than report success while the server may still be allowed.
    assert_eq!(step(false, None), ServiceUnreachable);
    // A file of its own always means there is something to leave.
    assert_eq!(step(true, Some(false)), Proceed);
    assert_eq!(step(true, None), Proceed);
}

#[cfg(target_os = "linux")]
#[test]
fn the_needs_https_hint_shows_only_for_a_desktop_as_root_that_did_not_manage() {
    use super::{managed_join, managing_desktop_as_root, ManagedJoin::*};
    // The hint prints when the join did not manage and this is a Desktop as
    // root. Args: headless, companion, root, has_console, console_https.
    let hint = |h, c, r, hc, s| managed_join(h, c, r, hc, s) == Ordinary && managing_desktop_as_root(h, c, r);
    // Desktop as root from an http link or a bare code: the hint.
    assert!(hint(false, false, true, true, false));
    assert!(hint(false, false, true, false, false));
    // Desktop as root from an https link: manages, so the managed notice, not the hint.
    assert_eq!(managed_join(false, false, true, true, true), Manage);
    assert!(!hint(false, false, true, true, true));
    // A Companion as root, https or http: nothing (its one-line install joins this way everywhere).
    assert!(!hint(false, true, true, true, true));
    assert!(!hint(false, true, true, true, false));
    // Not root, and Headless: no hint.
    assert!(!hint(false, false, false, true, false));
    assert!(!hint(true, false, true, true, false));
}

/// A join that moves a managed desktop to another server counts as a change,
/// so --join points to --service-key instead of showing a key that may still
/// be the former server's. A fresh join or the same server does not.
#[cfg(target_os = "linux")]
#[test]
fn a_join_to_another_server_is_a_change() {
    use super::{install_file::InstallFile, join_changes_server};
    let desktop =
        |server: &str, key: &str| InstallFile::parse(&format!("product=desktop\nserver={server}\nkey={key}"));
    let a = desktop("a.example.com:21116", "key-a");
    assert!(join_changes_server(&a, "b.example.com:21116", "key-b"), "A to B");
    assert!(!join_changes_server(&a, "a.example.com:21116", "key-a"), "the very same server");
    // Same address but a new key (a server set up anew): the service makes a
    // new key, so it is a change.
    assert!(join_changes_server(&a, "a.example.com:21116", "key-new"), "same address, new key");
    assert!(!join_changes_server(&desktop("", ""), "b.example.com:21116", "key-b"), "no former server");
    // A Headless or legacy file (no product=desktop) is not this Desktop's.
    assert!(!join_changes_server(&InstallFile::parse("server=a.example.com:21116\nkey=key-a"), "b.example.com:21116", "key-b"));
}

/// A Desktop --join run as root marks its install-time file product=desktop
/// and keeps no token in it, so Headless leaves it alone and every app
/// process may read the fixed server (root_channel.rs).
#[cfg(target_os = "linux")]
#[test]
fn a_desktop_join_as_root_marks_the_managed_file_its_own() {
    let joined = super::join::Joined {
        server: super::join::ServerSettings {
            id_server: "desk.example.com:21116".to_owned(),
            relay_server: String::new(),
            api_server: "https://desk.example.com".to_owned(),
            key: "a2V5".to_owned(),
        },
        device_token: "tok-secret".to_owned(),
        device_name: String::new(),
        folder_id: None,
        console: "https://console.example.com".to_owned(),
    };
    let file = super::desktop_managed_file(&joined);
    assert!(file.is_desktop(), "its own marker");
    assert!(!file.is_headless(), "Headless must leave a Desktop file alone");
    assert!(!file.companion, "a managed desktop is no Companion");
    assert!(!file.has_secrets(), "no token in a world-readable file");
    let text = file.render();
    assert!(text.contains("product=desktop\n"), "{text}");
    assert!(text.contains("server=desk.example.com:21116\n"), "{text}");
    assert!(!text.contains("tok-secret"), "{text}");
}

/// One message on a Linux desktop that isn't managed: why at most once, and the
/// link that manages it only where one can.
#[test]
fn an_unmanaged_desktop_reads_one_message() {
    let elsewhere = "The key is right, but the server's API address http://10.0.0.6:21121 is on another host than the link";
    for (why, right_key) in [(Some("The join went over plain HTTP"), false), (Some(elsewhere), true), (None, true), (None, false)] {
        let waits = why.is_some();
        let desktop = super::unmanaged_notice(why, right_key, false);
        assert_eq!(desktop.matches("https://").count(), 1, "{desktop}");
        assert_eq!(desktop.matches("plain HTTP").count(), usize::from(waits && !right_key), "{desktop}");
        assert_eq!(desktop.contains("may not run tasks"), waits, "{desktop}");
        assert_eq!(desktop.contains("The key is right"), right_key, "{desktop}");
        assert!(!super::unmanaged_notice(why, right_key, true).contains("https://"));
    }
}

/// A Support Agent that upgrades in place sits in Desktop's old bundle, so it
/// is not a Desktop and the Companion keeps the computer's ID. A real Desktop
/// beside the Companion still counts, and a bundle that can't be told apart
/// counts as a Desktop, as before (#597 follow-up).
#[test]
fn a_support_agent_in_the_old_bundle_is_not_a_desktop() {
    let client = "/Applications/NeoDesk Client.app".to_owned();
    let desktop = "/Applications/NeoDesk Desktop.app".to_owned();
    assert!(!super::a_present_bundle_is_a_desktop(&[client.clone()], Some(&client)));
    assert!(super::a_present_bundle_is_a_desktop(&[desktop.clone()], Some(&client)));
    assert!(super::a_present_bundle_is_a_desktop(
        &[client.clone(), desktop],
        Some(&client)
    ));
    assert!(super::a_present_bundle_is_a_desktop(&[client], None));
}
