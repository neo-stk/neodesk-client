//! Tells the operator when a device they restarted is back online, and asks
//! the server for an email about it when they ticked that in the restart
//! dialog.
//!
//! The watches run on a thread of their own with its own runtime, started
//! with the first restart; they outlive the session's tab. The decisions
//! are in src/restart_watch.rs; this file only does the I/O.

use crate::restart_watch::{self, MailOutcome, Next, Seen, Watches};
use hbb_common::{
    config::{Config, LocalConfig},
    log,
    tokio::{self, sync::mpsc},
};
use serde_json::{json, Value};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// "Y" when the operator wants an email too (flutter/lib/consts.dart
/// kOptionNdRestartNotifyMail).
const OPTION_MAIL: &str = "nd-restart-notify-mail";
/// The global event to the main window (kEventNdRestartNotice).
const EVENT: &str = "nd-restart-notice";
/// How long one online query may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the email request may take.
const MAIL_TIMEOUT: Duration = Duration::from_secs(15);

enum Job {
    Watch {
        id: String,
        name: String,
        generation: u64,
        first: Duration,
    },
    Mail {
        id: String,
        url: String,
        token: String,
    },
}

lazy_static::lazy_static! {
    static ref WATCHES: Mutex<Watches> = Mutex::new(Watches::new());
    static ref JOBS: Mutex<Option<mpsc::UnboundedSender<Job>>> = Mutex::new(None);
}

/// The restart of `id` was just sent. Watches the device until it is back
/// online and asks the server for the email when the operator wants one.
/// Returns at once.
pub fn restart_sent(id: &str, alias: &str, hostname: &str) {
    if id.is_empty() || id.contains('@') {
        // A device of another server: our rendezvous server doesn't know it.
        return;
    }
    let name = restart_watch::device_name(id, alias, hostname);
    let (generation, first) = WATCHES.lock().unwrap().start(id, Instant::now());
    send(Job::Watch {
        id: id.to_owned(),
        name,
        generation,
        first,
    });
    let token = LocalConfig::get_option("access_token");
    let api = crate::common::configured_api_server();
    if restart_watch::wants_mail(&LocalConfig::get_option(OPTION_MAIL), &token, &api) {
        send(Job::Mail {
            id: id.to_owned(),
            url: restart_watch::mail_url(&api),
            token,
        });
    }
}

/// Hands `job` to the watch thread, which starts with the first job.
fn send(job: Job) {
    let mut jobs = JOBS.lock().unwrap();
    let mut job = job;
    if let Some(tx) = jobs.as_ref() {
        match tx.send(job) {
            Ok(()) => return,
            // The thread ended (no runtime): try a new one.
            Err(err) => job = err.0,
        }
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(job);
    *jobs = Some(tx);
    std::thread::spawn(move || run(rx));
}

fn run(mut rx: mpsc::UnboundedReceiver<Job>) {
    crate::common::block_on("restart notice", async move {
        while let Some(job) = rx.recv().await {
            match job {
                Job::Watch {
                    id,
                    name,
                    generation,
                    first,
                } => {
                    tokio::spawn(watch(id, name, generation, first));
                }
                Job::Mail { id, url, token } => {
                    tokio::spawn(ask_for_mail(id, url, token));
                }
            }
        }
    });
}

async fn watch(id: String, name: String, generation: u64, first: Duration) {
    let mut wait = first;
    loop {
        tokio::time::sleep(wait).await;
        let seen = query(&id).await;
        let next = WATCHES
            .lock()
            .unwrap()
            .observe(&id, generation, seen, Instant::now());
        match next {
            Next::Poll(after) => wait = after,
            Next::Fire => {
                log::info!("restart notice: {id} is back online");
                back_online(&name);
                return;
            }
            Next::Stop => return,
        }
    }
}

/// What the rendezvous server says about `id`; a query that fails says
/// nothing.
async fn query(id: &str) -> Seen {
    let ids = vec![id.to_owned()];
    let answer = tokio::time::timeout(
        QUERY_TIMEOUT * 3,
        crate::client::peer_online::query_online_states_checked(&ids, QUERY_TIMEOUT),
    )
    .await;
    match answer {
        Ok(Ok((onlines, offlines))) => {
            if onlines.iter().any(|x| x == id) {
                Seen::Online
            } else if offlines.iter().any(|x| x == id) {
                Seen::Offline
            } else {
                Seen::Failed
            }
        }
        Ok(Err(err)) => {
            log::debug!("restart notice: online query failed: {err}");
            Seen::Failed
        }
        Err(_) => Seen::Failed,
    }
}

/// Asks the server to email the operator once the device is back. Says
/// in the app why no email will come when the server won't send one.
async fn ask_for_mail(id: String, url: String, token: String) {
    let body = json!({"id": id, "mail": true}).to_string();
    let header = format!("Authorization: Bearer {token}");
    let call = crate::common::post_request_with_status(url, body, &header);
    let outcome = match tokio::time::timeout(MAIL_TIMEOUT, call).await {
        Ok(Ok((status, text))) => {
            let answer = serde_json::from_str::<Value>(&text).ok();
            let field = |name: &str| answer.as_ref().and_then(|v| v.get(name).cloned());
            let mail = field("mail").and_then(|v| v.as_bool());
            let reason = field("reason");
            MailOutcome::of(Some(status), mail, reason.as_ref().and_then(Value::as_str))
        }
        Ok(Err(err)) => {
            log::debug!("restart notice: email request failed: {err}");
            MailOutcome::of(None, None, None)
        }
        Err(_) => MailOutcome::of(None, None, None),
    };
    log::info!("restart notice: email for {id}: {outcome:?}");
    if let Some(key) = outcome.message_key() {
        push(json!({"name": EVENT, "key": key, "device": ""}));
    }
}

/// Shows that the device `name` is back: an OS notification where the
/// app has one, and a toast in the main window on every platform.
fn back_online(name: &str) {
    const KEY: &str = "nd-restart-notice-back";
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let title = crate::get_app_name();
        let body = crate::lang::translate_with(KEY, &[name]);
        std::thread::spawn(move || {
            crate::nd_chat::show_notification(&title, &body, || {
                push(json!({"name": EVENT, "activated": true}))
            })
        });
    }
    push(json!({"name": EVENT, "key": KEY, "device": name}));
}

/// Sends `event` to the main window.
fn push(event: Value) {
    #[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
    {
        let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, event.to_string());
    }
    #[cfg(not(any(target_os = "android", target_os = "ios", feature = "flutter")))]
    {
        let _ = event;
    }
}
