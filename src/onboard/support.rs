//! Quick support: one session with a supporter, consent on this screen.
//!
//! The app redeems the support code (`POST /api/support/redeem`) and gets a
//! session token that opens only this session's routes. It reports the
//! device (`/api/support/session/device`) before it registers with the ID
//! server, so a server in managed mode admits it. The person allows or
//! declines (`/consent`, with the grants they ticked: copying text, sending
//! files); after Allow the app hands over the session password once
//! (`/password`, again only when the password changes) and polls
//! `GET /api/support/session` so the session stays open. A 401 means the
//! supporter ended it or it timed out. Stop and closing the app end it: the
//! supporter is cut off first, then the console hears of it (`/end`). So
//! does the end of the supporter's session on this computer (Stop session in
//! the connection manager, or the supporter leaving): quick support is one
//! session. After a session the app asks the console for its feedback
//! questions ([`feedback`]) for the end screen.

use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};

use hbb_common::{log, tokio};
use serde_json::{json, Value};

use super::{
    caller, feedback,
    grants::Grants,
    http::{Answer, Http, OnboardError},
    join::{DeviceIdentity, ServerSettings},
    link::Console,
    Phase, SharedState,
};

/// What the UI asks of a running session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Allow (with what the person ticked) or decline.
    Consent(bool, Grants),
    End,
}

/// What the session needs from the running app.
pub trait SupportHost {
    /// The device the session runs on.
    fn device(&self) -> DeviceIdentity;
    /// Makes the app reach the session's server.
    fn apply_server(&self, server: &ServerSettings);
    /// What the supporter's sessions may have besides the screen, the mouse
    /// and the keyboard.
    fn set_grants(&self, grants: Grants);
    /// The session password the supporter connects with.
    fn password(&self) -> String;
    /// Whether this app is registered at the applied server for this run:
    /// its key is confirmed and it is online. Cleared when the server is
    /// applied, so a stale registration at an earlier server never counts.
    /// The password is handed over only once this is true (or the wait caps),
    /// so the supporter isn't sent to connect while the device still shows
    /// offline.
    fn registered(&self) -> bool;
    /// True while a supporter is connected.
    fn in_session(&self) -> bool;
    /// The name of a connection that waits for the person to accept in the
    /// connection manager.
    fn asking(&self) -> Option<String>;
    /// Where connections ask whether the server vouches for their caller
    /// (A271): set after the person allowed quick support, None once the
    /// session is over here.
    fn caller_channel(&self, channel: Option<caller::Channel>);
    /// Ends local access: disconnects the supporter, changes the password and
    /// stops taking connections.
    fn shut_down(&self);
    /// The console redeemed the code: what the app keeps of the answer
    /// besides the state (the offer to stay after the session).
    fn redeemed(&self, _console: &Console, _redeemed: &Redeemed) {}
    /// The company name the rest of the app shows (the server's branding),
    /// when this app has one.
    fn company(&self) -> Option<String> {
        None
    }
}

/// The company the quick support screens name: the one the rest of the app
/// shows (`own`, the server's branding) when there is one, else the redeem
/// answer's `company`.
pub(super) fn shown_company(own: Option<String>, redeemed: &str) -> Option<String> {
    own.map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .or_else(|| Some(redeemed.trim().to_owned()).filter(|c| !c.is_empty()))
}

/// How often the session is polled and commands are looked at.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll: Duration,
    pub tick: Duration,
    /// After Allow, how long to wait for the device to register before the
    /// password is handed over anyway. Caps the wait so a server that never
    /// answers behaves as it did before (the password still goes out).
    pub register_wait: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            tick: Duration::from_millis(250),
            register_wait: Duration::from_secs(15),
        }
    }
}

/// A redeemed support code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redeemed {
    pub token: String,
    pub session_id: String,
    pub supporter: String,
    pub company: String,
    pub server: ServerSettings,
    /// The console of the session, where a bare code goes.
    pub console: String,
    /// The one-time admission of `companion_offer` when the console lets the
    /// app offer to stay after the session (A277); empty otherwise.
    pub offer_admission: String,
}

/// The admission of a redeem answer's `companion_offer`, when it is
/// allowed. Servers send it as `receiver_offer`, the name before the rename.
pub fn offer_admission(answer: &Value) -> String {
    let offer = answer
        .get("companion_offer")
        .or_else(|| answer.get("receiver_offer"))
        .unwrap_or(&Value::Null);
    if offer.get("allowed").and_then(Value::as_bool) != Some(true) {
        return String::new();
    }
    offer
        .get("admission")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|a| !a.is_empty() && a.len() <= 256 && a.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("")
        .to_owned()
}

pub fn redeem_result(answer: &Answer) -> Result<Redeemed, OnboardError> {
    if let Some(err) = answer.common_error() {
        return Err(err);
    }
    let token = answer.text("session_token");
    if answer.body.get("success").and_then(Value::as_bool) != Some(true) || token.is_empty() {
        return Err(OnboardError::Server(answer.status));
    }
    let session = answer.body.get("session").unwrap_or(&Value::Null);
    Ok(Redeemed {
        token,
        session_id: session
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        supporter: answer.text("supporter"),
        company: answer.text("company"),
        server: ServerSettings::from_answer(answer.body.get("server").unwrap_or(&Value::Null)),
        console: answer.text("console"),
        offer_admission: offer_admission(&answer.body),
    })
}

/// The session's status from an answer of a session route. A session that
/// is over (401, or a final status) is [`OnboardError::SessionEnded`].
pub fn session_status(answer: &Answer) -> Result<String, OnboardError> {
    if let Some(err) = answer.common_error() {
        return Err(err);
    }
    let status = answer
        .body
        .get("session")
        .and_then(|session| session.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match status.as_str() {
        "ended" | "expired" | "declined" => Err(OnboardError::SessionEnded),
        _ => Ok(status),
    }
}

/// The body of `/consent`: a decline names no grants.
pub fn consent_body(allowed: bool, grants: Grants) -> Value {
    if allowed {
        json!({ "allowed": true, "grants": grants.names() })
    } else {
        json!({ "allowed": false })
    }
}

/// Ends local access at once: the supporter is cut off and the screens show
/// the end. Telling the console comes after.
pub fn stop(host: &dyn SupportHost, state: &SharedState) {
    state.update(|s| {
        s.phase = Phase::SupportEnded;
        s.clear_error();
    });
    host.shut_down();
}

fn success(answer: &Answer) -> Result<(), OnboardError> {
    match answer.common_error() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The session's routes for one token.
pub struct Session<'a> {
    http: &'a Http,
    token: String,
}

impl<'a> Session<'a> {
    pub async fn redeem(http: &'a Http, code: &str) -> Result<(Self, Redeemed), OnboardError> {
        let answer = http
            .post("/api/support/redeem", &json!({ "code": code }), None)
            .await?;
        let redeemed = redeem_result(&answer)?;
        Ok((
            Self {
                http,
                token: redeemed.token.clone(),
            },
            redeemed,
        ))
    }

    pub async fn report_device(&self, device: &DeviceIdentity) -> Result<String, OnboardError> {
        let mut body = device.to_json();
        if let Some(map) = body.as_object_mut() {
            map.remove("public_key");
        }
        let answer = self
            .http
            .post("/api/support/session/device", &body, Some(&self.token))
            .await?;
        session_status(&answer)
    }

    pub async fn consent(&self, allowed: bool, grants: Grants) -> Result<String, OnboardError> {
        let answer = self
            .http
            .post(
                "/api/support/session/consent",
                &consent_body(allowed, grants),
                Some(&self.token),
            )
            .await?;
        if allowed {
            session_status(&answer)
        } else {
            success(&answer).map(|_| "declined".to_owned())
        }
    }

    pub async fn hand_over(&self, password: &str) -> Result<(), OnboardError> {
        let answer = self
            .http
            .post(
                "/api/support/session/password",
                &json!({ "password": password }),
                Some(&self.token),
            )
            .await?;
        success(&answer)
    }

    pub async fn poll(&self) -> Result<String, OnboardError> {
        let answer = self
            .http
            .get("/api/support/session", Some(&self.token))
            .await?;
        session_status(&answer)
    }

    /// The console's feedback questions for this session; none when it asks
    /// none or does not answer.
    pub async fn feedback(&self) -> Vec<Value> {
        match self.http.get(feedback::PATH, Some(&self.token)).await {
            Ok(answer) => feedback::questions(&answer),
            Err(_) => Vec::new(),
        }
    }

    pub async fn end(&self) -> Result<(), OnboardError> {
        let answer = self
            .http
            .post("/api/support/session/end", &json!({}), Some(&self.token))
            .await?;
        success(&answer)
    }
}

/// Closes the caller channel when the session's run ends, however it ends.
struct ClosesChannel<'a>(&'a dyn SupportHost);

impl Drop for ClosesChannel<'_> {
    fn drop(&mut self) {
        self.0.caller_channel(None);
    }
}

/// Runs one quick support session from the code to its end. Blocks; call it
/// on a thread of its own, outside any async runtime.
pub fn run(
    console: Console,
    code: String,
    host: &dyn SupportHost,
    state: &SharedState,
    commands: &Receiver<Command>,
    timing: Timing,
) {
    state.update(|s| {
        s.phase = Phase::SupportConnecting;
        s.server = Some(console.host.clone());
        s.clear_error();
    });
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            log::error!("Quick support could not start: {err}");
            state.update(|s| s.fail(&OnboardError::Server(0)));
            return;
        }
    };
    let fail = |err: &OnboardError| {
        log::warn!("Quick support stopped: {}", err.code());
        state.update(|s| s.fail(err));
    };
    let http = match runtime.block_on(Http::new(console.clone())) {
        Ok(http) => http,
        Err(err) => return fail(&err),
    };
    let (session, redeemed) = match runtime.block_on(Session::redeem(&http, &code)) {
        Ok(redeemed) => redeemed,
        Err(OnboardError::InvalidOrExpired) => {
            state.update(|s| s.phase = Phase::SupportExpired);
            return;
        }
        Err(err) => return fail(&err),
    };
    log::info!("Quick support session {} opened", redeemed.session_id);
    host.redeemed(&console, &redeemed);
    state.update(|s| {
        s.supporter_name = Some(redeemed.supporter.clone());
        s.company = shown_company(host.company(), &redeemed.company);
    });
    let end_here = |reason: Option<&OnboardError>| {
        state.update(|s| {
            s.phase = Phase::SupportEnded;
            match reason {
                Some(err) => s.fail(err),
                None => s.clear_error(),
            }
        });
        host.shut_down();
    };
    // After a session took place: when it ended, and the console's feedback
    // questions for the end screen.
    let after_session = |session: &Session| {
        let ended = hbb_common::get_time();
        state.update(|s| s.session_ended = Some(ended));
        if state.get().session_started.is_none() {
            return;
        }
        let questions = runtime.block_on(session.feedback());
        if questions.is_empty() {
            return;
        }
        feedback::open(feedback::Channel {
            console: console.clone(),
            token: session.token.clone(),
            questions: questions.clone(),
        });
        state.update(|s| s.feedback = questions);
    };

    if let Err(err) = runtime.block_on(session.report_device(&host.device())) {
        if err == OnboardError::SessionEnded {
            return end_here(None);
        }
        runtime.block_on(session.end()).ok();
        return end_here(Some(&err));
    }
    host.apply_server(&redeemed.server);
    state.update(|s| s.phase = Phase::SupportConsent);

    let mut last_poll = Instant::now();
    let poll_due = |last_poll: &mut Instant| {
        if last_poll.elapsed() < timing.poll {
            return false;
        }
        *last_poll = Instant::now();
        true
    };
    let allowed = loop {
        match commands.recv_timeout(timing.tick) {
            Ok(Command::Consent(allowed, grants)) => break Some((allowed, grants)),
            Ok(Command::End) | Err(RecvTimeoutError::Disconnected) => break None,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if poll_due(&mut last_poll) {
            if let Err(OnboardError::SessionEnded) = runtime.block_on(session.poll()) {
                return end_here(None);
            }
        }
    };
    match allowed {
        None => {
            stop(host, state);
            runtime.block_on(session.end()).ok();
            return;
        }
        Some((false, _)) => {
            runtime.block_on(session.consent(false, Grants::default())).ok();
            log::info!("Quick support declined");
            end_here(None);
            return state.update(|s| s.error = Some("declined".to_owned()));
        }
        Some((true, grants)) => {
            // Before the console hears Allow, so no session starts with more.
            host.set_grants(grants);
            if let Err(err) = runtime.block_on(session.consent(true, grants)) {
                if err != OnboardError::SessionEnded {
                    runtime.block_on(session.end()).ok();
                }
                return end_here(Some(&err));
            }
        }
    }
    log::info!("Quick support allowed");
    state.update(|s| s.phase = Phase::SupportWaiting);
    // From now on a connection without the password may ask the console
    // whether it is the helper; until this run returns
    host.caller_channel(Some(caller::Channel {
        console: console.clone(),
        token: session.token.clone(),
    }));
    let _closes = ClosesChannel(host);

    let mut handed_over = String::new();
    let mut next_try = Instant::now();
    // Hand the password over only once this device is registered at the
    // applied server (neo-stk/neodesk-client#520): until then the console
    // would tell the supporter to connect while the device still shows
    // offline. Cap the wait so a server that never confirms the registration
    // behaves as before and the password still goes out.
    let registered_deadline = Instant::now() + timing.register_wait;
    let mut capped_logged = false;
    loop {
        // A Stop that came during a request goes first: no password and no
        // phase may follow it.
        if matches!(
            commands.try_recv(),
            Ok(Command::End) | Err(TryRecvError::Disconnected)
        ) {
            stop(host, state);
            log::info!("Quick support ended here");
            runtime.block_on(session.end()).ok();
            return after_session(&session);
        }
        let password = host.password();
        let due = !password.is_empty() && password != handed_over && Instant::now() >= next_try;
        if due {
            // Ask whether the device is registered only while a password still
            // waits, and the cap first so registered() short-circuits: for the
            // installed Companion it is a request over the pipe, and asking it
            // every tick (also after the password went over or during Stop)
            // would load the service and could hold Stop up.
            let past_cap = Instant::now() >= registered_deadline;
            if past_cap && !capped_logged {
                capped_logged = true;
                log::warn!("Quick support: the device did not register within the wait; handing the password over anyway");
            }
            if past_cap || host.registered() {
                match runtime.block_on(session.hand_over(&password)) {
                    Ok(()) => handed_over = password,
                    Err(OnboardError::SessionEnded) => {
                        end_here(None);
                        return after_session(&session);
                    }
                    Err(err) => {
                        log::warn!("Quick support password not handed over: {}", err.code());
                        next_try = Instant::now() + timing.poll;
                    }
                }
            }
        }
        let in_session = host.in_session();
        if in_session && state.get().session_started.is_none() {
            let started = hbb_common::get_time();
            state.update(|s| s.session_started = Some(started));
        }
        let asking = if in_session { None } else { host.asking() };
        if !in_session && asking.is_none() && state.get().session_started.is_some() {
            // The session ended on this computer (Stop session, or the
            // supporter left): quick support ends with it, so the app shows
            // the end instead of waiting again.
            stop(host, state);
            log::info!("Quick support ended with the session");
            runtime.block_on(session.end()).ok();
            return after_session(&session);
        }
        let phase = if in_session {
            Phase::SupportInSession
        } else {
            Phase::SupportWaiting
        };
        state.update(|s| {
            s.phase = phase;
            s.asking = asking;
        });
        match commands.recv_timeout(timing.tick) {
            Ok(Command::End) | Err(RecvTimeoutError::Disconnected) => {
                stop(host, state);
                log::info!("Quick support ended here");
                runtime.block_on(session.end()).ok();
                return after_session(&session);
            }
            Ok(Command::Consent(..)) | Err(RecvTimeoutError::Timeout) => {}
        }
        if poll_due(&mut last_poll) {
            match runtime.block_on(session.poll()) {
                Ok(_) => state.update(|s| s.clear_error()),
                Err(OnboardError::SessionEnded) => {
                    log::info!("Quick support ended by the supporter or timed out");
                    end_here(None);
                    return after_session(&session);
                }
                Err(err) => state.update(|s| s.fail(&err)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quick support screens name the company the rest of the app names
    /// (the server's branding) when the app has it, else the redeem answer's.
    #[test]
    fn quick_support_names_the_company_of_the_branding_first() {
        assert_eq!(shown_company(Some("Lab Support GmbH".into()), "NeoDesk").as_deref(), Some("Lab Support GmbH"));
        assert_eq!(shown_company(Some("  ".into()), "NeoDesk").as_deref(), Some("NeoDesk"));
        assert_eq!(shown_company(None, "Fernhill IT").as_deref(), Some("Fernhill IT"));
        assert_eq!(shown_company(None, " "), None);
    }

    fn answer(status: u16, body: Value) -> Answer {
        Answer { status, body, ..Default::default() }
    }

    #[test]
    fn a_redeem_answer_has_token_supporter_and_server() {
        let redeemed = redeem_result(&answer(
            200,
            json!({
                "success": true,
                "session_token": "cd".repeat(32),
                "session": {"id": "0123456789abcdef", "status": "opened", "expires_at": "x", "device_id": ""},
                "supporter": "Mara Jensen",
                "company": "Fernhill IT",
                "server": {"id_server": "desk.example.com", "relay_server": "desk.example.com:21117",
                           "api_server": "https://desk.example.com:21121", "key": "a2V5"},
                "console": "https://desk.example.com",
            }),
        ))
        .unwrap();
        assert_eq!(redeemed.token, "cd".repeat(32));
        assert_eq!(redeemed.session_id, "0123456789abcdef");
        assert_eq!(redeemed.supporter, "Mara Jensen");
        assert_eq!(redeemed.company, "Fernhill IT");
        assert_eq!(redeemed.server.id_server, "desk.example.com");
        assert_eq!(redeemed.server.key, "a2V5");
        assert_eq!(redeemed.console, "https://desk.example.com");
        assert_eq!(redeemed.offer_admission, "", "no receiver_offer, no offer");
        assert_eq!(
            redeem_result(&answer(200, json!({"success": true}))),
            Err(OnboardError::Server(200))
        );
        assert_eq!(
            redeem_result(&answer(404, json!({"error": "invalid_or_expired"}))),
            Err(OnboardError::InvalidOrExpired)
        );
    }

    #[test]
    fn the_offer_to_stay_needs_allowed_and_an_admission() {
        let admission = "3f9c0d".repeat(8);
        let offer = |v: Value| offer_admission(&json!({ "receiver_offer": v }));
        assert_eq!(offer(json!({"allowed": true, "admission": admission, "expires_at": "x"})), admission);
        assert_eq!(offer(json!({"allowed": false, "admission": null, "expires_at": null})), "");
        assert_eq!(offer(json!({"allowed": false, "admission": admission})), "");
        assert_eq!(offer(json!({"allowed": true, "admission": ""})), "");
        assert_eq!(offer(json!({"allowed": true, "admission": "a b
c"})), "");
        assert_eq!(offer_admission(&json!({})), "");
        // Under the name after the rename
        let allowed = json!({"allowed": true, "admission": admission});
        assert_eq!(offer_admission(&json!({ "companion_offer": allowed })), admission);
    }

    #[test]
    fn final_statuses_and_401_end_the_session() {
        let status = |s: &str| answer(200, json!({"success": true, "session": {"status": s}}));
        assert_eq!(session_status(&status("asking")).as_deref(), Ok("asking"));
        assert_eq!(session_status(&status("allowed")).as_deref(), Ok("allowed"));
        for over in ["ended", "expired", "declined"] {
            assert_eq!(
                session_status(&status(over)),
                Err(OnboardError::SessionEnded)
            );
        }
        assert_eq!(
            session_status(&answer(401, json!({"error": "invalid_session"}))),
            Err(OnboardError::SessionEnded)
        );
        assert_eq!(
            session_status(&answer(409, json!({"error": "wrong_state"}))),
            Err(OnboardError::WrongState)
        );
    }
}
