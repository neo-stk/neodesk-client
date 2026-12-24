//! The name of a caller let in with the device password (#673), and of one
//! the person at the computer is about to be asked about (#1184).
//!
//! A relayed caller that logs in with the device password (the one the
//! console stored and handed its browser viewer, or one typed) is in, and
//! the connection window would call it "Someone unknown". The app asks the
//! server who it is, to name the person instead. The server's half and its
//! checks are in the server repo,
//! `neodesk-server/console/routes/onboard/PROTOCOL.md`, "The name of a
//! caller with the device password".
//!
//! - When: a login with a password that was right, through the relay, on an
//!   encrypted connection, with the caller secret of its relay response
//!   ([`check_of`]), outside a Get help session, on a device with a device
//!   token for an HTTPS API address. Once per connection, within
//!   [`super::caller::WAIT`], before the session starts.
//! - Request: `POST /api/nd/session/caller` with the device token
//!   (`Authorization: Bearer`, `X-Device-Id`) and
//!   `{"session": "<relay session UUID>", "secret": "<caller secret>"}`.
//! - Named: `200 {"success": true, "confirmed": true, "device_id",
//!   "session", "helper", "helper_username", "helper_avatar"?, "via"}` for
//!   this device and this relay session, with a name ([`named_of`]).
//!   Anything else (a 409 with its reason, another status, another device
//!   or session, no answer in time) names nobody, and the window says what
//!   it said before.
//!
//! Before the Allow prompt the app asks the same route with
//! `"prompt": true` ([`prompt_caller`]): the server then also checks that
//! the account may connect to this device, and answers in the same way.
//!
//! The answer lets nobody in, and the app never treats it as the server
//! vouching for the caller ([`super::named_caller`]).

use std::time::Duration;

use hbb_common::{config::Config, log, tokio};
use serde_json::Value;

use super::{
    caller::{self, CallerCheck},
    http::{Answer, Http},
    link::Console,
    named_caller::{NamedCaller, Via},
};

/// The server's route, reached on the API address.
pub const PATH: &str = "/api/nd/session/caller";
/// The longest name shown, in characters.
const NAME_MAX_CHARS: usize = 128;

/// What a password login brings for the question: the relay session it
/// came through and its caller secret. Only a login with a password
/// (`has_password`, checked right before), and otherwise what the caller
/// check takes ([`caller::caller_check_of`]: encrypted, relayed, a well
/// formed caller secret).
pub fn check_of(
    secured: bool,
    has_password: bool,
    secret: &str,
    relay_session: Option<&str>,
) -> Option<CallerCheck> {
    if !has_password {
        return None;
    }
    caller::caller_check_of(secured, b"", secret, relay_session, false)
}

/// The caller the server names in `answer` for the relay session `session`
/// of the device `device_id`; None for anything else.
pub fn named_of(answer: &Answer, device_id: &str, session: &str) -> Option<NamedCaller> {
    let body = &answer.body;
    if answer.status != 200
        || body.get("success").and_then(Value::as_bool) != Some(true)
        || body.get("confirmed").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    named_in(body, device_id, session)
}

/// The caller `body` names for the relay session `session` of the device
/// `device_id`. Whether the answer confirms the caller at all is the
/// route's own check, made before.
pub fn named_in(body: &Value, device_id: &str, session: &str) -> Option<NamedCaller> {
    if device_id.is_empty()
        || session.is_empty()
        || body.get("device_id").and_then(Value::as_str) != Some(device_id)
        || body.get("session").and_then(Value::as_str) != Some(session)
    {
        return None;
    }
    let name: String = body
        .get("helper")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(NAME_MAX_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(NamedCaller {
        name: name.to_owned(),
        avatar: caller::helper_avatar(body),
        via: Via::of(body.get("via").and_then(Value::as_str).unwrap_or("")),
    })
}

/// Asks the API address `api` with the device token who the caller of
/// `check` is, `prompt` before the person is asked for Allow; the caller
/// when the server names it within `wait`.
pub async fn ask(
    api: &Console,
    token: &str,
    device_id: &str,
    check: &CallerCheck,
    prompt: bool,
    wait: Duration,
) -> Option<NamedCaller> {
    let mut body = caller::request_body(&check.session, &check.secret);
    if prompt {
        body["prompt"] = Value::Bool(true);
    }
    let (nonce, nonce_text) = crate::hbbs_http::signed_answer::nonce();
    let request = serde_json::to_vec(&body).unwrap_or_default();
    let asked = async {
        let http = Http::new(api.clone()).await.ok()?;
        http.post_with_headers(
            &format!("{PATH}?nonce={nonce_text}"),
            &body,
            Some(token),
            &[("X-Device-Id".to_owned(), device_id.to_owned())],
        )
        .await
        .ok()
    };
    let answer = tokio::time::timeout(wait, asked).await.ok().flatten()?;
    if !crate::hbbs_http::signed_answer::trusted(
        crate::hbbs_http::signed_answer::Kind::SessionCaller, device_id, &nonce, &request,
        answer.status, &answer.signature, &answer.signed_at, answer.raw.as_bytes(),
    ) {
        log::info!(
            "Caller's name: the answer was not signed by the server (status {}, {})",
            answer.status,
            answer.body.get("error").and_then(serde_json::Value::as_str).unwrap_or("no error"),
        );
        return None;
    }
    let named = named_of(&answer, device_id, &check.session);
    if named.is_none() {
        let reason = answer.body.get("reason").and_then(Value::as_str).unwrap_or("");
        log::info!("Caller's name: the server named nobody (HTTP {} {reason})", answer.status);
    }
    named
}

/// The caller of a password login, for the connection window. None keeps
/// the window's words as before.
pub async fn named_caller(check: &CallerCheck) -> Option<NamedCaller> {
    ask_server(check, false).await
}

/// The caller the person is about to be asked about, for the Allow prompt
/// and the window after it. None keeps the caller unknown there.
pub async fn prompt_caller(check: &CallerCheck) -> Option<NamedCaller> {
    ask_server(check, true).await
}

/// Asks the server when this device has a token for an HTTPS API address.
async fn ask_server(check: &CallerCheck, prompt: bool) -> Option<NamedCaller> {
    let access = crate::nd_chat::access()?;
    let api = Console::from_base(&access.api)?;
    if !api.https {
        log::info!("Caller's name: the API address is not HTTPS; the caller stays unnamed");
        return None;
    }
    let device_id = Config::get_id();
    ask(&api, &access.token, &device_id, check, prompt, caller::WAIT).await
}
