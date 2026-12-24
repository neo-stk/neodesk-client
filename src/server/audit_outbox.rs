//! The device's audit records on their way to the server (POST
//! /api/audit/conn, file and alarm).
//!
//! Records go to a NeoDesk server sealed (docs/hybrid-encryption.md in
//! neodesk, Audit records). While the server's key is refused or can't be had
//! none goes out: they wait here in the order they happened, and later ones
//! line up behind them. Once a key is accepted they go in that order, each with
//! how long it waited. A server that has no key takes them as they are.
//!
//! Each record has an id (`nonce`), and the server stores it once however often
//! it comes. What waits is in memory only: a restart of the app loses it.

use hbb_common::{
    bail,
    futures::future::BoxFuture,
    log,
    tokio::{self, time},
    ResultType,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// How many records wait at most. The oldest go first.
const MAX_WAITING: usize = 1000;

/// How often the waiting records are tried.
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// How often a waiting record the server doesn't take, though it is asked, is
/// tried before the ones behind it get their turn.
const TRIES: usize = 10;

/// What became of one attempt to deliver a record.
#[derive(Debug, PartialEq)]
pub enum Attempt {
    Stored,
    /// The server takes this record never, whoever asks again.
    Refused(String),
    /// It may take it later.
    Failed(String),
    /// It takes no more just now (HTTP 429): a device may send 20 records a
    /// minute, and a long queue goes out at that pace.
    Busy(String),
    /// Nothing was sent: there is no accepted key to seal it to.
    NoKey(String),
}

type Send = Box<dyn Fn(String, String) -> BoxFuture<'static, Attempt> + std::marker::Send + Sync>;

struct Record {
    /// The order the records happened in.
    number: u64,
    url: String,
    body: Value,
    happened: (Instant, SystemTime),
    tries: usize,
}

impl Record {
    /// The body as it goes out, for one that waited with how long that was.
    /// `Instant` stands still while the computer sleeps on Linux and macOS.
    fn body(&self, waited: bool) -> String {
        if !waited {
            return self.body.to_string();
        }
        let mut body = self.body.clone();
        let (running, wall) = self.happened;
        let age = running.elapsed().max(wall.elapsed().unwrap_or_default());
        body["age_seconds"] = json!(age.as_secs());
        body.to_string()
    }
}

#[derive(Default)]
struct Waiting {
    records: VecDeque<Record>,
    next: u64,
    /// How many were dropped since the last time all went out.
    dropped: usize,
    /// The task that tries them, None when none does.
    running: Option<u64>,
}

pub struct Outbox {
    waiting: Mutex<Waiting>,
    send: Send,
    /// The delays before the second and the third attempt of a record that
    /// doesn't wait.
    backoff: [Duration; 2],
    again: Duration,
    max: usize,
}

lazy_static::lazy_static! {
    static ref OUTBOX: Arc<Outbox> = Arc::new(Outbox::new(
        Box::new(|url, body| Box::pin(attempt(url, body))),
        [Duration::from_secs(10), Duration::from_secs(30)],
        TRY_AGAIN,
        MAX_WAITING,
    ));
}

/// Delivers the record `body` to `url`, or keeps it until it can be sealed. An
/// error says that it was dropped. What isn't an audit record (a session's idle
/// time for billing) goes out as it is and never waits.
pub async fn post(url: String, body: Value) -> ResultType<()> {
    OUTBOX.post(url, body).await
}

fn is_audit(url: &str) -> bool {
    url.contains("/api/audit/")
}

impl Outbox {
    fn new(send: Send, backoff: [Duration; 2], again: Duration, max: usize) -> Self {
        Self { waiting: Default::default(), send, backoff, again, max }
    }

    async fn post(self: &Arc<Self>, url: String, body: Value) -> ResultType<()> {
        let (record, wait) = {
            let mut waiting = self.waiting.lock().unwrap();
            waiting.next += 1;
            let record = Record {
                number: waiting.next,
                url,
                body,
                happened: (Instant::now(), SystemTime::now()),
                tries: 0,
            };
            let wait = is_audit(&record.url) && !waiting.records.is_empty();
            (record, wait)
        };
        if wait {
            self.wait(record);
            return Ok(());
        }
        match self.deliver_now(&record).await {
            Attempt::Stored => Ok(()),
            Attempt::NoKey(err) => {
                log::warn!("Audit records wait, they can't be sealed: {err}");
                self.wait(record);
                Ok(())
            }
            Attempt::Refused(err) | Attempt::Failed(err) | Attempt::Busy(err) => bail!("{err}"),
        }
    }

    /// Delivers a record that doesn't wait.
    ///
    /// Audit records are compliance evidence: transport errors and 5xx (e.g. a
    /// reverse proxy answering while the api server restarts) are tried again,
    /// so transient failures don't silently drop them. The delays, not the
    /// attempt count, are what cover a proxy that answers 502 during a restart:
    /// it fails fast, so without them every attempt lands within a few seconds.
    ///
    /// The window is bounded on the other side: an older server remembers a
    /// record's id for five minutes only and would store a later repeat again.
    /// Counting attempts can't bound it. One is already up to 84s
    /// (post_request_ retries the TLS handshake up to four times at 12s each,
    /// then the TCP-proxy fallback adds 36s), and a suspend between attempts
    /// stretches the wall clock without limit. So it stops by elapsed time.
    async fn deliver_now(&self, record: &Record) -> Attempt {
        const RETRY_DEADLINE: Duration = Duration::from_secs(120);
        let attempts = self.backoff.len() + 1;
        let started = Instant::now();
        for number in 1.. {
            let err = match (self.send)(record.url.clone(), record.body(false)).await {
                Attempt::Failed(err) | Attempt::Busy(err) => err,
                done => {
                    if let Attempt::Refused(err) = &done {
                        log::error!("Audit post dropped, the server refused it: {err}");
                    }
                    return done;
                }
            };
            let delay = self.backoff.get(number - 1).filter(|_| started.elapsed() < RETRY_DEADLINE);
            if let Some(delay) = delay {
                log::warn!("Audit post failed (attempt {number}/{attempts}): {err}");
                time::sleep(*delay).await;
            }
            // Again after the delay, so no attempt starts past the deadline
            if delay.is_none() || started.elapsed() >= RETRY_DEADLINE {
                log::error!(
                    "Audit post dropped (attempt {number}/{attempts}, {:?} elapsed): {err}",
                    started.elapsed()
                );
                return Attempt::Failed(err);
            }
        }
        unreachable!()
    }

    /// Puts the record where it belongs among the waiting ones and starts the
    /// task that tries them.
    fn wait(self: &Arc<Self>, record: Record) {
        let mut waiting = self.waiting.lock().unwrap();
        let at = waiting.records.partition_point(|other| other.number < record.number);
        waiting.records.insert(at, record);
        if waiting.records.len() > self.max {
            waiting.records.pop_front();
            waiting.dropped += 1;
            if waiting.dropped == 1 {
                log::error!("More than {} audit records wait, the oldest are dropped", self.max);
            }
        }
        if waiting.running.is_none() {
            waiting.next += 1;
            waiting.running = Some(waiting.next);
            let task = Task(self.clone(), waiting.next);
            tokio::spawn(async move {
                while !task.0.empty() {
                    time::sleep(task.0.again).await;
                    task.0.deliver_waiting().await;
                }
            });
        }
    }

    /// Whether nothing waits any more; the task that asks ends then.
    fn empty(&self) -> bool {
        let mut waiting = self.waiting.lock().unwrap();
        if !waiting.records.is_empty() {
            return false;
        }
        waiting.running = None;
        match std::mem::take(&mut waiting.dropped) {
            0 => log::info!("All waiting audit records are delivered"),
            dropped => log::error!("The waiting audit records are delivered, {dropped} were dropped"),
        }
        true
    }

    /// Sends the waiting records, oldest first, until one can't go out. A
    /// record stays in its place until the server has it.
    async fn deliver_waiting(&self) {
        loop {
            let next = {
                let waiting = self.waiting.lock().unwrap();
                waiting.records.front().map(|record| (record.number, record.url.clone(), record.body(true)))
            };
            let Some((number, url, body)) = next else {
                return;
            };
            let attempt = (self.send)(url, body).await;
            let mut waiting = self.waiting.lock().unwrap();
            // It can have made room for a newer one meanwhile
            let Some(at) = waiting.records.iter().position(|record| record.number == number) else {
                continue;
            };
            match attempt {
                Attempt::Stored => {}
                Attempt::NoKey(_) | Attempt::Busy(_) => return,
                Attempt::Refused(err) => {
                    log::error!("A waiting audit record was dropped, the server refused it: {err}");
                    waiting.dropped += 1;
                }
                Attempt::Failed(err) => {
                    waiting.records[at].tries += 1;
                    if waiting.records[at].tries < TRIES {
                        return;
                    }
                    log::error!("A waiting audit record was dropped after {TRIES} attempts: {err}");
                    waiting.dropped += 1;
                }
            }
            waiting.records.remove(at);
        }
    }
}

/// The task that tries the records. When its runtime ends under it, the next
/// record that waits starts another one.
struct Task(Arc<Outbox>, u64);

impl Drop for Task {
    fn drop(&mut self) {
        let mut waiting = self.0.waiting.lock().unwrap_or_else(|err| err.into_inner());
        if waiting.running == Some(self.1) {
            waiting.running = None;
        }
    }
}

/// One attempt over the network.
async fn attempt(url: String, body: String) -> Attempt {
    use crate::common::SealedPost;
    if !is_audit(&url) {
        return match crate::post_request_with_status(url, body, "").await {
            Ok((status, text)) => verdict(status, &text),
            Err(err) => Attempt::Failed(err.to_string()),
        };
    }
    match crate::common::sealed_post_with_status(&url, &body).await {
        SealedPost::Answer(status, text) => verdict(status, &text),
        SealedPost::NoKey(err) => Attempt::NoKey(err),
        SealedPost::Failed(err) => Attempt::Failed(err),
        SealedPost::OtherServer => {
            Attempt::Refused("it is for a server the device has left".to_owned())
        }
    }
}

/// What the answer to a record says about it.
fn verdict(status: u16, text: &str) -> Attempt {
    let brief = |text: &str| text.chars().take(128).collect::<String>();
    if !(200..300).contains(&status) {
        // 408 and 429 are the transient 4xx: the request timed out upstream, or
        // the server or a proxy sheds load. Every other 4xx is a deterministic
        // rejection and asking again would only delay the log line.
        let err = format!("status {status}: {}", brief(text));
        return if status == 429 {
            Attempt::Busy(err)
        } else if status >= 500 || status == 408 {
            Attempt::Failed(err)
        } else {
            Attempt::Refused(err)
        };
    }
    if stored(text) {
        return Attempt::Stored;
    }
    // hbbs reports handler failures (e.g. a db write error) as 200 with an
    // {"error": ...} body: the server releases the record's id when its write
    // fails, so trying again is what stores the record. Any other nonempty body
    // did not come from the audit handler (a proxy interposing a 2xx
    // maintenance page, a malformed error) and must not be mistaken for storage.
    let error = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .filter(|err| !err.is_empty());
    Attempt::Failed(match error {
        Some(err) => format!("server error: {}", brief(&err)),
        None => format!("unexpected response body: {}", brief(text)),
    })
}

/// Whether an audit post's 2xx answer says the record is stored: an empty
/// body (hbbs), or a JSON object without an error (the NeoDesk server
/// answers `{}`). A body with an error, or one that isn't JSON (a proxy's
/// page), is not storage and is retried.
fn stored(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return true;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => match map.get("error") {
            None | Some(Value::Null) => true,
            Some(Value::String(e)) => e.is_empty(),
            Some(_) => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://desk.example/api/audit/conn";

    /// An outbox whose server answers with what `answer` says, and what it got.
    fn outbox(
        max: usize,
        answer: impl Fn(&Value) -> Attempt + std::marker::Send + Sync + 'static,
    ) -> (Arc<Outbox>, Arc<Mutex<Vec<Value>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = got.clone();
        let send = move |_url: String, body: String| -> BoxFuture<'static, Attempt> {
            let body: Value = serde_json::from_str(&body).unwrap();
            let answer = answer(&body);
            if answer == Attempt::Stored {
                kept.lock().unwrap().push(body);
            }
            Box::pin(async move { answer })
        };
        let ms = Duration::from_millis;
        (Arc::new(Outbox::new(Box::new(send), [ms(1), ms(1)], ms(20), max)), got)
    }

    async fn until(done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the records did not go out");
    }

    fn numbers(got: &Mutex<Vec<Value>>) -> Vec<u64> {
        got.lock().unwrap().iter().map(|v| v["n"].as_u64().unwrap()).collect()
    }

    /// While the key is refused the records wait, more than fit push the
    /// oldest out, and then they go in order with how long they waited. One
    /// sent at once has no age.
    #[tokio::test]
    async fn records_wait_in_order_until_a_key_is_accepted() {
        let key = Arc::new(Mutex::new(false));
        let has_key = key.clone();
        let (outbox, got) = outbox(3, move |_| {
            if *has_key.lock().unwrap() {
                Attempt::Stored
            } else {
                Attempt::NoKey("refused".to_owned())
            }
        });
        for n in 1..=5 {
            outbox.post(URL.to_owned(), json!({ "n": n })).await.unwrap();
        }
        time::sleep(Duration::from_millis(1100)).await;
        assert!(numbers(&got).is_empty());
        *key.lock().unwrap() = true;
        until(|| got.lock().unwrap().len() == 3).await;
        until(|| outbox.waiting.lock().unwrap().running.is_none()).await;
        assert_eq!(numbers(&got), [3, 4, 5]);
        assert!(got.lock().unwrap().iter().all(|v| v["age_seconds"].as_u64() >= Some(1)));

        outbox.post(URL.to_owned(), json!({ "n": 6 })).await.unwrap();
        assert_eq!(numbers(&got), [3, 4, 5, 6]);
        assert!(got.lock().unwrap()[3].get("age_seconds").is_none());
        // The next time a key is missing starts over
        *key.lock().unwrap() = false;
        outbox.post(URL.to_owned(), json!({ "n": 7 })).await.unwrap();
        *key.lock().unwrap() = true;
        until(|| numbers(&got).last() == Some(&7)).await;
    }

    /// A record that waits goes nowhere until the server has it, unless the
    /// server refuses it for good; the others keep their order behind it.
    #[tokio::test]
    async fn a_waiting_record_is_dropped_only_when_it_can_never_be_stored() {
        let calls = Arc::new(Mutex::new(0));
        let (outbox, got) = outbox(10, move |v| {
            let mut calls = calls.lock().unwrap();
            *calls += 1;
            match (*calls, v["n"].as_u64()) {
                (1, _) => Attempt::NoKey("refused".to_owned()),
                (_, Some(2)) => Attempt::Refused("status 400".to_owned()),
                (2..=4, _) => Attempt::Failed("status 502".to_owned()),
                (_, Some(4)) => Attempt::Failed("status 500".to_owned()),
                _ => Attempt::Stored,
            }
        });
        for n in 1..=5 {
            outbox.post(URL.to_owned(), json!({ "n": n })).await.unwrap();
        }
        until(|| outbox.waiting.lock().unwrap().running.is_none()).await;
        assert_eq!(numbers(&got), [1, 3, 5]);
    }

    /// A server that takes no more just now drops nothing, however often.
    #[tokio::test]
    async fn a_long_queue_goes_at_the_servers_pace() {
        let calls = Arc::new(Mutex::new(0));
        let (outbox, got) = outbox(10, move |_| {
            let mut calls = calls.lock().unwrap();
            *calls += 1;
            match *calls {
                1 => Attempt::NoKey("refused".to_owned()),
                call if call % (TRIES + 5) != 0 => Attempt::Busy("status 429".to_owned()),
                _ => Attempt::Stored,
            }
        });
        for n in 1..=2 {
            outbox.post(URL.to_owned(), json!({ "n": n })).await.unwrap();
        }
        until(|| outbox.waiting.lock().unwrap().running.is_none()).await;
        assert_eq!(numbers(&got), [1, 2]);
    }

    /// With a key, or at a server without one, a failure ends as before: three
    /// attempts, and what is refused is not repeated.
    #[tokio::test]
    async fn a_failure_with_a_key_makes_nothing_wait() {
        let tried = Arc::new(Mutex::new(Vec::new()));
        let seen = tried.clone();
        let (outbox, _) = outbox(10, move |v| {
            seen.lock().unwrap().push(v["n"].as_u64().unwrap());
            if v["n"] == 1 {
                Attempt::Failed("status 502".to_owned())
            } else {
                Attempt::Refused("status 400".to_owned())
            }
        });
        for n in 1..=2 {
            assert!(outbox.post(URL.to_owned(), json!({ "n": n })).await.is_err());
        }
        assert_eq!(*tried.lock().unwrap(), [1, 1, 1, 2]);
        assert!(outbox.waiting.lock().unwrap().records.is_empty());
    }

    /// The idle time of a billed session doesn't line up behind the records.
    #[tokio::test]
    async fn billing_does_not_wait_for_audit_records() {
        let (outbox, got) = outbox(10, |v| {
            if v["n"] == 1 {
                Attempt::NoKey("refused".to_owned())
            } else {
                Attempt::Stored
            }
        });
        outbox.post(URL.to_owned(), json!({ "n": 1 })).await.unwrap();
        outbox.post("https://desk.example/api/billing/activity".to_owned(), json!({ "n": 2 })).await.unwrap();
        assert_eq!(numbers(&got), [2]);
    }

    #[test]
    fn an_audit_answer_without_an_error_is_stored() {
        // hbbs answers nothing, the NeoDesk server an empty object
        assert!(stored(""));
        assert!(stored("{}
"));
        assert!(stored(r#"{"error":""}"#));
        assert!(stored(r#"{"error":null}"#));
        // A handler's error and a page that isn't JSON are retried
        assert!(!stored(r#"{"error":"database is locked"}"#));
        assert!(!stored("<html>maintenance</html>"));
        assert!(!stored("[]"));
        assert!(!stored(r#"{"error":{"code":1}}"#));
    }

    #[test]
    fn an_answer_says_whether_to_ask_again() {
        assert_eq!(verdict(200, "{}"), Attempt::Stored);
        for (status, text) in [(200, r#"{"error":"database is locked"}"#), (502, ""), (408, "")] {
            assert!(matches!(verdict(status, text), Attempt::Failed(_)), "{status} {text}");
        }
        assert!(matches!(verdict(429, "{}"), Attempt::Busy(_)));
        for status in [400, 401, 404, 413] {
            assert!(matches!(verdict(status, "{}"), Attempt::Refused(_)), "{status}");
        }
    }
}
