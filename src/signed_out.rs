//! Terminal and file sessions on a managed Mac while nobody is signed in
//! (docs/root-channel.md, "While nobody is signed in").
//!
//! At the login window the app is root, started from root's own copy. A
//! relayed session without a password gets in when the server vouches for its
//! account ([`login`]), which it does only for a question that carries a
//! signature of the Mac's background service. That key is root's alone, so
//! the app of a signed-in person can't ask.
//!
//! The session runs as an account of the Mac: the one the server names, which
//! is the console's or the one in root's install-time file. Root's own step
//! looks it up and gives root's rights up (platform/macos/as_account.rs). The
//! session ends when somebody signs in, with everything it started
//! (platform/macos/session_mark.rs).

use crate::headless::{refusal_words, valid_user, Decision, Kind};
use hbb_common::{
    base64::{
        engine::general_purpose::URL_SAFE_NO_PAD,
        Engine,
    },
    hybrid,
    sodiumoxide::crypto::{hash::sha256, sign},
};
use serde_json::{json, Value};
use std::time::Duration;

const CHALLENGE_LABEL: &str = "neodesk shell challenge";
const PROOF_LABEL: &str = "neodesk shell caller";
/// How long the server takes the answer to a challenge.
const CHALLENGE_MAX_AGE: Duration = Duration::from_secs(60);
/// How long an answer of the server may take.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const WAIT: Duration = Duration::from_secs(8);

/// What the server signed for this session, and the caller's account in it.
#[derive(Debug, PartialEq)]
struct Challenge {
    account: i64,
}

/// The challenge in `text` when the server with `key` made it for this
/// computer, this session and this kind, not long ago. The service signs
/// nothing else.
fn read_challenge(
    text: &str,
    key: &sign::PublicKey,
    device_id: &str,
    session: &str,
    kind: Kind,
    now_ms: i64,
) -> Option<Challenge> {
    let (said, signature) = text.split_once('.')?;
    let said = URL_SAFE_NO_PAD.decode(said).ok()?;
    let signature = sign::Signature::from_bytes(&URL_SAFE_NO_PAD.decode(signature).ok()?).ok()?;
    if !sign::verify_detached(&signature, &hybrid::frame(CHALLENGE_LABEL, &[&said]), key) {
        return None;
    }
    let said: Value = serde_json::from_slice(&said).ok()?;
    let is = |name: &str, want: &str| said.get(name).and_then(Value::as_str) == Some(want);
    // The clocks may differ; the server looks at the time itself
    let age = now_ms - said.get("at")?.as_i64()?;
    let recent = age.unsigned_abs() <= 24 * 3600 * 1000 + CHALLENGE_MAX_AGE.as_millis() as u64;
    let account = said.get("account")?.as_i64()?;
    (is("device", device_id) && is("session", session) && is("kind", kind.wire()) && recent)
        .then(|| Challenge { account })
}

/// What the service signs: the challenge as it came, and the caller's secret.
fn proof_text(challenge: &str, secret: &str) -> Vec<u8> {
    hybrid::frame(PROOF_LABEL, &[challenge.as_bytes(), &sha256::hash(secret.as_bytes()).0])
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn question(session: &str, secret: &str, kind: Kind, proof: Option<(&str, &str)>) -> Value {
    let mut body = json!({"session": session, "secret": secret, "kind": kind.wire(), "signed_out": true});
    if let Some((challenge, proof)) = proof {
        body["challenge"] = json!(challenge);
        body["proof"] = json!(proof);
    }
    body
}

/// The challenge in the server's first answer; Err is what the caller hears
/// when the server decided already, or doesn't know such sessions.
fn first_answer(status: u16, body: &Value, kind: Kind) -> Result<String, String> {
    let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or("");
    match (status, text("error")) {
        (409, "proof_required") if !text("challenge").is_empty() => Ok(text("challenge").to_owned()),
        (409, _) => Err(words(text("reason"), kind)),
        _ => Err(words("", kind)),
    }
}

/// The account in the server's second answer, which has to be about this
/// session. There is no other way in: neither a password nor an older
/// server's answer opens one.
fn second_answer(status: u16, body: &Value, device_id: &str, session: &str, kind: Kind) -> Result<(String, String), String> {
    match crate::headless::decide(Some((status, body)), device_id, session, kind) {
        Decision::Allow { helper, run_as } => Ok((helper, run_as)),
        Decision::Refuse(_) | Decision::Password => {
            Err(words(body.get("reason").and_then(Value::as_str).unwrap_or(""), kind))
        }
    }
}

fn words(reason: &str, kind: Kind) -> String {
    let why = match reason {
        "signed_out_off" => "the organization's policy doesn't allow it while nobody is signed in",
        "no_approved_key" => "the key of this Mac's background service isn't approved",
        "proof_invalid" => "the server didn't take this Mac's proof",
        "root_not_allowed" => ROOT_NOT_ALLOWED,
        // The server of a device without a desktop says this to a Mac it
        // doesn't take, and an older one to every Mac
        "" | "not_headless" => "nobody is signed in. Connect to the screen and sign in there first",
        "password_login" => "the organization asks for a device password, and none opens this",
        _ => return refusal_words(reason, kind),
    };
    match kind {
        Kind::Terminal => format!("Can't open a shell here: {why}."),
        Kind::Files => format!("Can't open the files here: {why}."),
    }
}

/// Why a Mac whose login window shows still refuses.
pub const SESSION_OPEN: &str = "somebody still has a session open on this Mac, maybe in the background";

/// Why a Mac refuses while somebody works as the session's account.
pub fn on_ssh(account: &str) -> String {
    format!("somebody is signed in over SSH as {account}, and the end of this session would end their programs. Use an account of its own for this")
}

const ROOT_NOT_ALLOWED: &str = "this Mac allows no session as root. Install its service again with --allow-root-shell";

/// An account of this Mac, as the system has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: std::path::PathBuf,
    pub shell: std::path::PathBuf,
    /// macOS lets nobody sign in as it: it is disabled, or has expired
    pub shut_out: bool,
}

/// Whether a session may run as the account the system found under `name`.
/// The user ID decides who is root: account names don't depend on the case on
/// a Mac, and any account can have the ID 0.
pub fn may_run_as(name: &str, found: Option<&Account>, allow_root: bool) -> Result<(), String> {
    if !valid_user(name) {
        return Err(format!("\"{name}\" is no account name"));
    }
    let Some(account) = found else {
        return Err(format!("the account {name} doesn't exist on this Mac"));
    };
    if account.uid == 0 {
        // Root itself is disabled on a new Mac, which is about signing in
        return if allow_root { Ok(()) } else { Err(ROOT_NOT_ALLOWED.to_owned()) };
    }
    if account.shut_out {
        return Err(format!("the account {name} is disabled on this Mac or has expired"));
    }
    Ok(())
}

/// Whether a login may be asked about at all: through the relay, encrypted,
/// with the caller's secret and without a password. Everything else hears
/// why, before anything of it counts.
pub fn may_ask(secured: bool, session: &str, secret: &str, password: &[u8]) -> Result<(), &'static str> {
    if session.is_empty() || !secured {
        return Err("Nobody is signed in there. Then a terminal and files open only through the server's relay with an encrypted connection.");
    }
    if !password.is_empty() {
        return Err("Nobody is signed in there. Then no password opens a terminal or files. Connect without one.");
    }
    if secret.is_empty() {
        return Err("Nobody is signed in there, and this app is too old to open a terminal or files then.");
    }
    Ok(())
}

/// A session the server vouched for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Granted {
    /// Who connects, as the server names them
    pub helper: String,
    pub run_as: String,
    /// The start of the names of its notes (session_mark.rs)
    pub mark: String,
    /// How often somebody had signed in while this app ran
    pub sign_ins: u32,
}

#[cfg(target_os = "macos")]
pub use on_a_mac::*;

#[cfg(target_os = "macos")]
mod on_a_mac {
    use super::*;
    use crate::{hbbs_http::signed_answer, platform::macos::as_account};
    use hbb_common::{config::Config, log, tokio};
    use std::sync::{
        atomic::{AtomicU32, Ordering},
        Mutex, Once,
    };

    /// How often somebody signed in while this process, the app at the login
    /// window, ran. A session is over once that goes up.
    static SIGN_INS: AtomicU32 = AtomicU32::new(0);
    static STARTED: AtomicU32 = AtomicU32::new(0);
    /// The session of each terminal service
    static TERMINALS: Mutex<Vec<(String, Granted)>> = Mutex::new(Vec::new());

    pub fn note(service_id: &str, granted: &Granted) {
        TERMINALS.lock().unwrap().push((service_id.to_owned(), granted.clone()));
    }

    pub fn granted(service_id: &str) -> Option<Granted> {
        let terminals = TERMINALS.lock().unwrap();
        terminals.iter().find(|(id, _)| id == service_id).map(|(_, granted)| granted.clone()).filter(|granted| !over(granted))
    }

    /// What the install-time file of root says about such sessions.
    pub fn own_word() -> (String, bool) {
        let file = crate::platform::macos::companion_install_file_text()
            .map(|text| crate::onboard::install_file::InstallFile::parse(&text))
            .unwrap_or_default();
        (file.shell_user.trim().to_owned(), file.allow_root_shell)
    }

    /// Asks the server about the relayed session; Err is what the caller
    /// hears.
    pub async fn login(session: &str, secret: &str, kind: Kind) -> Result<Granted, String> {
        let refused = |why: &str| {
            log::warn!("signed out: {why}");
            words("", kind)
        };
        watch();
        let sign_ins = SIGN_INS.load(Ordering::SeqCst);
        if tokio::task::spawn_blocking(anybody_has_a_session).await.unwrap_or(true) {
            log::warn!("signed out: refused {}: {SESSION_OPEN}", kind.wire());
            return Err(words_of(SESSION_OPEN, kind));
        }
        let server = crate::root_channel::managing_server().ok_or_else(|| refused("no server manages this Mac"))?;
        let device_id = Config::get_id();
        let (status, answer) =
            ask(&server, &device_id, &question(session, secret, kind, None)).await.map_err(|err| refused(&err))?;
        let challenge = first_answer(status, &answer, kind)?;
        let made = read_challenge(&challenge, &server.key, &device_id, session, kind, hbb_common::get_time())
            .ok_or_else(|| refused("the challenge is not this server's for this session"))?;
        let proof = crate::root_channel::service_signature(&proof_text(&challenge, secret))
            .ok_or_else(|| refused("the service's key can't be read"))?;
        let body = question(session, secret, kind, Some((&challenge, &proof)));
        let (status, answer) = ask(&server, &device_id, &body).await.map_err(|err| refused(&err))?;
        let (helper, run_as) = second_answer(status, &answer, &device_id, session, kind)?;
        // Looked up before the caller is let in, so they hear why not. The
        // step that gives root's rights up looks again
        let found = as_account::find(&run_as);
        let may = may_run_as(&run_as, found.as_ref(), own_word().1).and_then(|()| match &found {
            Some(account) if as_account::is_on_ssh(account) => Err(on_ssh(&account.name)),
            _ => Ok(()),
        });
        may.map_err(|why| {
            log::warn!("signed out: refused {}: {why}", kind.wire());
            words_of(&why, kind)
        })?;
        log::info!("signed out: the server vouched for {helper} (account {}), {} as {run_as}", made.account, kind.wire());
        Ok(Granted { helper, run_as, mark: new_mark(), sign_ins })
    }

    fn words_of(why: &str, kind: Kind) -> String {
        match kind {
            Kind::Terminal => format!("Can't open a shell here: {why}."),
            Kind::Files => format!("Can't open the files here: {why}."),
        }
    }

    async fn ask(server: &crate::root_channel::ManagingServer, device_id: &str, body: &Value) -> Result<(u16, Value), String> {
        let access = crate::nd_chat::access().ok_or("this Mac holds no device token")?;
        let console = crate::onboard::Console::from_base(&server.api).ok_or("the server's address reads as none")?;
        if !console.https {
            return Err("the server is not reached over https".to_owned());
        }
        let (nonce, nonce_text) = signed_answer::nonce();
        let request = serde_json::to_vec(body).map_err(|err| err.to_string())?;
        let asked = async {
            let http = crate::onboard::http_for(console).await.ok_or("no connection to the server")?;
            http.post_with_headers(
                &format!("{}?nonce={nonce_text}", crate::headless::PATH),
                body,
                Some(&access.token),
                &[("X-Device-Id".to_owned(), device_id.to_owned())],
            )
            .await
            .map_err(|_| "no answer from the server".to_owned())
        };
        let answer = tokio::time::timeout(WAIT, asked).await.map_err(|_| "the server took too long".to_owned())??;
        // Only what the server in root's file signed counts here, whatever
        // the settings say
        let verdict = signed_answer::check(
            &server.key,
            signed_answer::Kind::ShellCaller,
            device_id,
            &nonce,
            &request,
            answer.status,
            &answer.signature,
            &answer.signed_at,
            answer.raw.as_bytes(),
        );
        if verdict != signed_answer::Verdict::Trusted {
            return Err(format!("the server's answer is not signed (HTTP {})", answer.status));
        }
        Ok((answer.status, answer.body))
    }

    fn new_mark() -> String {
        hbb_common::rand::Rng::sample_iter(hbb_common::rand::thread_rng(), &hbb_common::rand::distributions::Alphanumeric)
            .take(20)
            .map(char::from)
            .collect()
    }

    /// The program and arguments that run a login shell, or the file helper
    /// of the connection `files`, as the account of `granted`.
    pub fn command(granted: &Granted, files: Option<i32>) -> hbb_common::ResultType<(std::path::PathBuf, Vec<String>)> {
        let service = std::env::current_exe()?.with_file_name("service");
        let name = format!("{}{}", granted.mark, STARTED.fetch_add(1, Ordering::SeqCst));
        let mut args = vec![as_account::ARG.to_owned(), granted.run_as.clone(), name];
        match files {
            None => args.push("shell".to_owned()),
            Some(conn) => args.extend(["files".to_owned(), conn.to_string()]),
        }
        Ok((service, args))
    }

    pub fn anybody_has_a_session() -> bool {
        crate::platform::macos::anybody_has_a_session()
    }

    /// Looks for a sign-in at the screen every time, and for a session
    /// elsewhere now and then: that asks other programs.
    #[derive(Default)]
    struct Look {
        last: Option<std::time::Instant>,
        found: bool,
    }

    impl Look {
        fn anybody(&mut self) -> bool {
            if crate::platform::macos::somebody_is_signed_in() {
                self.found = true;
                self.last = None;
                return true;
            }
            if self.last.map_or(true, |at| at.elapsed() >= Duration::from_secs(5)) {
                self.found = anybody_has_a_session();
                self.last = Some(std::time::Instant::now());
            }
            self.found
        }
    }

    /// Whether somebody signed in since the session was let in.
    pub fn over(granted: &Granted) -> bool {
        SIGN_INS.load(Ordering::SeqCst) != granted.sign_ins
    }

    /// The app at the login window ends its sessions itself, at once. Root's
    /// service does it too ([`start_in_service`]).
    fn watch() {
        static WATCH: Once = Once::new();
        WATCH.call_once(|| {
            std::thread::spawn(|| {
                let (mut before, mut look) = (false, Look::default());
                loop {
                    // Without a session here only the screen counts, which
                    // tells the next one that somebody was there
                    let signed_in = if as_account::has_notes() {
                        look.anybody()
                    } else {
                        look = Look::default();
                        crate::platform::macos::somebody_is_signed_in()
                    };
                    if signed_in {
                        if !before {
                            log::info!("signed out: somebody signed in, the sessions end");
                            SIGN_INS.fetch_add(1, Ordering::SeqCst);
                        }
                        say(as_account::end_those_over(true));
                    }
                    before = signed_in;
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        });
    }

    fn say(wrong: Vec<String>) {
        for why in wrong {
            hbb_common::throttled_log!(Duration::from_secs(60), error, "signed out: {why}");
        }
    }

    /// Ends what the session `granted` started.
    pub fn end(granted: &Granted) {
        let mark = granted.mark.clone();
        TERMINALS.lock().unwrap().retain(|(_, one)| one.mark != mark);
        std::thread::spawn(move || say(as_account::end_marked(&mark)));
    }

    /// Root's service looks after the sessions as well: macOS may end the app
    /// at the login window before it ended them.
    pub fn start_in_service() {
        std::thread::spawn(|| {
            let mut look = Look::default();
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if as_account::has_notes() {
                    say(as_account::end_those_over(look.anybody()));
                } else {
                    // The next session starts with a look of its own
                    look = Look::default();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(key: &sign::SecretKey, said: &Value) -> String {
        let said = said.to_string();
        let signature = sign::sign_detached(&hybrid::frame(CHALLENGE_LABEL, &[said.as_bytes()]), key);
        format!("{}.{}", URL_SAFE_NO_PAD.encode(said), URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }

    #[test]
    fn the_service_signs_only_this_servers_challenge_for_this_session() {
        let (public, secret) = sign::gen_keypair();
        let (_, stranger) = sign::gen_keypair();
        let now = 1_800_000_000_000i64;
        let said = json!({"device": "923456781", "session": "s1", "kind": "terminal", "account": 5, "at": now});
        let read = |text: &str| read_challenge(text, &public, "923456781", "s1", Kind::Terminal, now + 1000);
        assert_eq!(read(&seal(&secret, &said)), Some(Challenge { account: 5 }));
        assert_eq!(read(&seal(&stranger, &said)), None, "another server's");
        for (name, value) in [
            ("device", json!("923456782")),
            ("session", json!("s2")),
            ("kind", json!("files")),
            ("at", json!(now - 3 * 24 * 3600 * 1000)),
            ("account", json!("5")),
        ] {
            let mut other = said.clone();
            other[name] = value;
            assert_eq!(read(&seal(&secret, &other)), None, "{name}");
        }
        for bad in ["", ".", "a.b", "no dot"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    /// The server's own check, with the bytes both sides build
    /// (shell_signed_out.go, shellProofText).
    #[test]
    fn the_proof_covers_the_challenge_and_the_callers_secret() {
        let text = proof_text("abc.def", "secret");
        assert_eq!(text, hybrid::frame("neodesk shell caller", &[b"abc.def", &sha256::hash(b"secret").0]));
        assert_ne!(text, proof_text("abc.def", "another"));
        assert_ne!(text, proof_text("abc.deg", "secret"));
    }

    #[test]
    fn only_a_vouch_for_this_session_lets_in() {
        let refused = |status, body: Value| second_answer(status, &body, "923456781", "s1", Kind::Terminal).unwrap_err();
        let vouch = json!({"vouched": true, "device_id": "923456781", "session": "s1", "kind": "terminal", "run_as": "ops", "helper": "Ada"});
        assert_eq!(
            second_answer(200, &vouch, "923456781", "s1", Kind::Terminal),
            Ok(("Ada".to_owned(), "ops".to_owned()))
        );
        for (name, value) in [("session", "s2"), ("kind", "files"), ("device_id", "1"), ("run_as", "a b")] {
            let mut other = vouch.clone();
            other[name] = json!(value);
            refused(200, other);
        }
        let not = |reason: &str| refused(409, json!({"error": "not_vouched", "reason": reason}));
        assert!(not("no_approved_key").contains("isn't approved"));
        assert!(not("signed_out_off").contains("policy"));
        assert!(not("no_permission").contains("may not"));
        assert!(not("no_shell_user").contains("no shell user"));
        // Headless would ask for its device password here
        assert!(not("password_login").contains("none opens this"));
        refused(404, json!({}));
        // An older server vouches for nobody and makes no challenge
        assert!(first_answer(409, &json!({"error": "not_vouched", "reason": "not_headless"}), Kind::Files).is_err());
        assert!(first_answer(200, &vouch, Kind::Terminal).is_err());
        assert_eq!(
            first_answer(409, &json!({"error": "proof_required", "challenge": "a.b"}), Kind::Files),
            Ok("a.b".to_owned())
        );
    }

    #[test]
    fn a_password_or_a_direct_connection_never_opens_one() {
        assert_eq!(may_ask(true, "s1", "secret", b""), Ok(()));
        assert!(may_ask(true, "", "secret", b"").unwrap_err().contains("relay"), "direct");
        assert!(may_ask(false, "s1", "secret", b"").unwrap_err().contains("encrypted"));
        assert!(may_ask(true, "s1", "secret", b"hash").unwrap_err().contains("no password"));
        assert!(may_ask(true, "s1", "", b"").is_err());
    }

    #[test]
    fn the_account_has_to_be_there_enabled_and_no_root_without_the_macs_word() {
        let account = |uid, shut_out| Account {
            name: "ops".to_owned(),
            uid,
            gid: 20,
            home: "/Users/ops".into(),
            shell: "/bin/zsh".into(),
            shut_out,
        };
        assert_eq!(may_run_as("ops", Some(&account(501, false)), false), Ok(()));
        assert!(may_run_as("ops", None, true).unwrap_err().contains("doesn't exist"));
        assert!(may_run_as("ops", Some(&account(501, true)), true).unwrap_err().contains("disabled"));
        assert!(may_run_as("", None, true).is_err() && may_run_as("a b", None, true).is_err());
        // However root is written, and whatever account has its ID
        for name in ["root", "Root", "ROOT", "toor"] {
            assert!(may_run_as(name, Some(&account(0, false)), false).unwrap_err().contains("--allow-root-shell"), "{name}");
            assert_eq!(may_run_as(name, Some(&account(0, true)), true), Ok(()), "{name}");
        }
    }

    /// The step in front of a session knows the app's name, and with it root's
    /// file, only once the app's settings are loaded. Without that no Mac's
    /// `--allow-root-shell` counted. Only a Mac compiles it, so this reads it.
    #[test]
    fn the_step_loads_the_apps_settings_before_it_asks_about_root() {
        let text = include_str!("platform/macos/as_account.rs");
        let asked: Vec<usize> = text.match_indices("own_word()").map(|(at, _)| at).collect();
        assert!(!asked.is_empty());
        for at in asked {
            let function = &text[text[..at].rfind("\nfn ").or(text[..at].rfind("\npub fn ")).unwrap()..at];
            assert!(function.contains("load_custom_client()"), "{function}");
        }
    }
}
