//! The device's audit records on their way to the server (POST
//! /api/audit/conn, file and alarm).
//!
//! Records go to a NeoDesk server sealed (docs/hybrid-encryption.md in
//! neodesk, Audit records). While the server can't open one they wait here in
//! the order they happened, and later ones line up behind them: its key is
//! refused or can't be had, or it doesn't know the device's key yet. So do the
//! ones above what it takes in a minute, and all while it can't be reached.
//! Then they go in that order, each with how long it waited. A server that has
//! no key takes them as they are.
//!
//! One that is too large (HTTP 413), also with fewer files named, is lost. The
//! server can't note that, because it refuses it before it knows whose it is.
//! So the app sends a short record that says so in its place, once.
//!
//! Only the server's own word refuses a record for good, which is a sealed
//! answer or one of a server without a key.
//!
//! Each record has an id (`nonce`), and the server stores it once however often
//! it comes. An installed app also keeps what waits on the disk
//! (kept_records.rs), and the next server process goes on with it. While some
//! of it is in memory only, the Linux service puts off its own restart of this
//! process ([`at_risk`], platform/linux/restart_hold.rs).

use super::kept_records::{Kept, Store};
use hbb_common::{
    bail,
    futures::future::BoxFuture,
    log,
    sodiumoxide::crypto::secretbox,
    tokio::{self, runtime::Handle, time},
    ResultType,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How many records wait at most. The oldest go first.
const MAX_WAITING: usize = super::kept_records::MAX_RECORDS;

/// How often the waiting records are tried.
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// How long a record waits at most: no server takes the time of an older one,
/// and some don't take that of a younger one (hbbs_http/record_age.rs).
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// How often a waiting record that fails, though the server is there, is tried
/// before the ones behind it get their turn.
const TRIES: usize = 10;

/// What became of one attempt to deliver a record.
#[derive(Debug, PartialEq)]
pub enum Attempt {
    Stored,
    /// The server takes this record never, whoever asks again.
    Refused(String),
    /// It may take it later.
    Failed(String),
    /// Nobody was there. The record waits.
    Unreachable(String),
    /// It takes no more just now (HTTP 429): a device may send 20 records a
    /// minute. The others wait, and go out at that pace.
    Busy(String),
    /// The server had no way to read it. That says nothing about the record,
    /// which waits.
    NotOpened(String),
    /// Something in front of the server takes nothing of this size.
    TooLarge(String),
}

/// The type of the alarm that is none: it says that an audit record was too
/// large and is missing (docs/hybrid-encryption.md in neodesk, Audit records).
/// A server takes it sealed only, and one that doesn't know it refuses it.
const RECORD_MISSING: i64 = 12;

type Send = Box<dyn Fn(String, Value) -> BoxFuture<'static, Attempt> + std::marker::Send + Sync>;

struct Record {
    /// The order the records happened in: microseconds since 1970, each number
    /// once, so it goes on after a restart.
    number: u64,
    url: String,
    body: Value,
    happened: (Instant, SystemTime),
    tries: usize,
    disk: Disk,
    /// How many bytes it had when the server first found it too large.
    too_large: Option<usize>,
}

/// Whether a record is on the disk, too.
#[derive(Clone, Copy, PartialEq)]
enum Disk {
    No,
    /// It is on its way there.
    Asked,
    Failed,
    Kept,
}

impl Record {
    /// How long ago it happened. `Instant` stands still while the computer
    /// sleeps on Linux and macOS.
    fn age(&self) -> Duration {
        let (running, wall) = self.happened;
        running.elapsed().max(wall.elapsed().unwrap_or_default())
    }

    fn kept(&self) -> Kept {
        let at = self.happened.1.duration_since(UNIX_EPOCH).unwrap_or_default();
        Kept {
            number: self.number,
            at: at.as_millis() as u64,
            url: self.url.clone(),
            body: self.body.clone(),
        }
    }

    /// The body as it goes out, for one that waited with how long that was.
    fn body(&self, waited: bool) -> Value {
        let mut body = self.body.clone();
        if waited {
            body["age_seconds"] = json!(self.age().as_secs());
        }
        body
    }

    /// Leaves the smaller half of a file transfer's files out, false when there
    /// are none. The count of all of them stays. A sealed record is larger than
    /// a plain one, and the servers up to 4.2.1 give it no more room.
    fn shorten(&mut self) -> bool {
        let info = self.body["info"].as_str().and_then(|info| serde_json::from_str::<Value>(info).ok());
        let Some(mut info) = info else {
            return false;
        };
        match info["files"].as_array_mut() {
            Some(files) if !files.is_empty() => files.truncate(files.len() / 2),
            _ => return false,
        }
        self.body["info"] = json!(info.to_string());
        true
    }

    /// Makes a record that the server finds too large smaller, or in the end
    /// the short one that says it is missing. It keeps the time and the place in
    /// the order. False when it is that one already, or no audit record.
    fn too_large(&mut self) -> bool {
        let size = *self.too_large.get_or_insert(self.body.to_string().len());
        if self.shorten() {
            return true;
        }
        let Some((api, kind)) = self.url.rsplit_once("/audit/") else {
            return false;
        };
        if self.body["typ"] == json!(RECORD_MISSING) {
            return false;
        }
        log::error!("An audit record ({kind}, {size} bytes) is too large for the server and missing there");
        self.body = json!({
            "id": self.body["id"],
            "uuid": self.body["uuid"],
            "typ": RECORD_MISSING,
            "info": json!({"kind": kind, "size": size}).to_string(),
            "nonce": uuid::Uuid::new_v4().to_string(),
        });
        self.url = format!("{api}/audit/alarm");
        self.tries = 0;
        true
    }
}

#[derive(Default)]
struct Waiting {
    records: VecDeque<Record>,
    next: u64,
    /// How many are on their way without waiting.
    sending: usize,
    /// How many were dropped since the last time all went out.
    dropped: usize,
    /// The task that tries them, None when none does.
    running: Option<u64>,
}

impl Waiting {
    fn next(&mut self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        self.next = (now.as_micros() as u64).max(self.next + 1);
        self.next
    }
}

/// What the thread that writes the disk does, in this order.
enum Job {
    Keep(Kept),
    Forget(Kept),
}

pub struct Outbox {
    waiting: Mutex<Waiting>,
    /// To the disk, None when this app keeps nothing there.
    disk: Mutex<Option<mpsc::Sender<Job>>>,
    send: Send,
    /// The delays before the second and the third attempt of a record that
    /// doesn't wait.
    backoff: [Duration; 2],
    again: Duration,
    max: usize,
    max_age: Duration,
}

lazy_static::lazy_static! {
    static ref OUTBOX: Arc<Outbox> = Arc::new(Outbox::new(
        Box::new(|url, body| Box::pin(attempt(url, body))),
        [Duration::from_secs(10), Duration::from_secs(30)],
        TRY_AGAIN,
        MAX_WAITING,
        MAX_AGE,
    ));
}

/// Delivers the record `body` to `url`, or keeps it until it can be sealed. An
/// error says that it was dropped. What isn't an audit record (a session's idle
/// time for billing) goes out as it is and never waits.
pub async fn post(url: String, body: Value) -> ResultType<()> {
    crate::server_rights_audit::note_connection(&url, &body);
    OUTBOX.post(url, body).await
}

/// [`post`] for a record that goes to the disk before it goes out, because the
/// service may be about to start again.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn post_kept(url: String, body: Value) -> ResultType<()> {
    OUTBOX.take(url, body, true).await
}

/// Goes on with the records on the disk, where this app keeps some. For the
/// server process, once it has the device's key and settings.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn start() {
    if let Some((store, key)) = super::kept_records::store() {
        OUTBOX.keep_in(store, key, Handle::current());
    }
}

/// How many audit records are lost when this process ends now: the server
/// doesn't have them yet, and the disk doesn't either.
pub fn at_risk() -> usize {
    OUTBOX.at_risk()
}

/// Says in the log what is lost when this process ends now.
pub fn log_lost() {
    match at_risk() {
        0 => {}
        lost => log::error!("The app ends, {lost} audit records it could not deliver are lost"),
    }
}

fn is_audit(url: &str) -> bool {
    url.contains("/api/audit/")
}

impl Outbox {
    fn new(send: Send, backoff: [Duration; 2], again: Duration, max: usize, max_age: Duration) -> Self {
        Self { waiting: Default::default(), disk: Default::default(), send, backoff, again, max, max_age }
    }

    fn at_risk(&self) -> usize {
        let waiting = self.waiting.lock().unwrap();
        waiting.records.iter().filter(|record| record.disk != Disk::Kept).count() + waiting.sending
    }

    /// Starts the thread that writes to the disk, which first takes back what
    /// is there. Nothing there ever stops a session or this process.
    fn keep_in(self: &Arc<Self>, mut store: Box<dyn Store>, key: secretbox::Key, runtime: Handle) {
        let (jobs, todo) = mpsc::channel();
        *self.disk.lock().unwrap() = Some(jobs);
        let outbox = self.clone();
        let work = move || {
            outbox.take_back(&mut *store, &key, &runtime);
            let mut failing = false;
            for job in todo {
                let done = match job {
                    Job::Keep(record) => {
                        let name = record.name();
                        let done = record.seal(&key).and_then(|sealed| store.keep(&name, &sealed));
                        outbox.was_kept(record.number, done.is_ok());
                        done
                    }
                    Job::Forget(record) => store.forget(&record.name()),
                };
                match done {
                    Ok(()) => {
                        if std::mem::take(&mut failing) {
                            log::info!("Audit records are kept on the disk again");
                        }
                    }
                    Err(err) if !failing => {
                        failing = true;
                        log::error!("Audit records can't be kept on the disk and wait in memory only: {err}");
                    }
                    Err(_) => {}
                }
            }
        };
        if let Err(err) = std::thread::Builder::new().name("audit-records".to_owned()).spawn(work) {
            log::error!("Audit records wait in memory only: {err}");
            *self.disk.lock().unwrap() = None;
        }
    }

    /// Lets the records on the disk wait here, from before a restart.
    fn take_back(self: &Arc<Self>, store: &mut dyn Store, key: &secretbox::Key, runtime: &Handle) {
        let (mut back, mut lost, mut last) = (Vec::new(), 0, None::<String>);
        loop {
            let (name, sealed) = match store.after(last.as_deref()) {
                Ok(Some(found)) => found,
                Ok(None) => break,
                Err(err) => {
                    log::error!("The audit records on the disk can't be read: {err}");
                    break;
                }
            };
            match Kept::open(&name, &sealed, key) {
                Some(record) => back.push(record),
                None => {
                    lost += 1;
                    store.forget(&name).ok();
                }
            }
            last = Some(name);
        }
        if lost > 0 {
            log::error!("{lost} audit records on the disk are damaged or of another key of this device, they are lost");
        }
        if back.is_empty() {
            return;
        }
        log::info!("{} audit records from before the restart wait", back.len());
        let mut waiting = self.waiting.lock().unwrap();
        for record in back {
            self.insert(
                &mut waiting,
                Record {
                    number: record.number,
                    happened: (Instant::now(), UNIX_EPOCH + Duration::from_millis(record.at)),
                    url: record.url,
                    body: record.body,
                    tries: 0,
                    disk: Disk::Kept,
                    too_large: None,
                },
            );
        }
        self.try_them(&mut waiting, runtime);
    }

    fn was_kept(&self, number: u64, kept: bool) {
        let mut waiting = self.waiting.lock().unwrap();
        if let Some(record) = waiting.records.iter_mut().find(|record| record.number == number) {
            record.disk = if kept { Disk::Kept } else { Disk::Failed };
        }
    }

    /// Has the record written to the disk, unless it is there or on its way.
    fn keep(&self, record: &mut Record) {
        if matches!(record.disk, Disk::Asked | Disk::Kept) || !is_audit(&record.url) {
            return;
        }
        if let Some(disk) = &*self.disk.lock().unwrap() {
            disk.send(Job::Keep(record.kept())).ok();
            record.disk = Disk::Asked;
        }
    }

    /// The record is delivered or dropped.
    fn forget(&self, record: &Record) {
        if record.disk == Disk::No {
            return;
        }
        if let Some(disk) = &*self.disk.lock().unwrap() {
            disk.send(Job::Forget(record.kept())).ok();
        }
    }

    /// [`Record::too_large`], also for the record's file: the short record takes
    /// the place of the one it stands for.
    fn smaller(&self, record: &mut Record) -> bool {
        let before = record.kept();
        if !record.too_large() {
            return false;
        }
        if record.disk != Disk::No && record.kept().name() != before.name() {
            record.disk = Disk::No;
            self.keep(record);
            if let Some(disk) = &*self.disk.lock().unwrap() {
                disk.send(Job::Forget(before)).ok();
            }
        }
        true
    }

    async fn post(self: &Arc<Self>, url: String, body: Value) -> ResultType<()> {
        self.take(url, body, false).await
    }

    /// `keep`: the record goes to the disk before it goes out.
    async fn take(self: &Arc<Self>, url: String, body: Value, keep: bool) -> ResultType<()> {
        let (mut record, wait) = {
            let mut waiting = self.waiting.lock().unwrap();
            let record = Record {
                number: waiting.next(),
                url,
                body,
                happened: (Instant::now(), SystemTime::now()),
                tries: 0,
                disk: Disk::No,
                too_large: None,
            };
            let wait = is_audit(&record.url) && !waiting.records.is_empty();
            (record, wait)
        };
        if wait {
            self.wait(record);
            return Ok(());
        }
        if keep {
            self.keep(&mut record);
        }
        let _sending = is_audit(&record.url).then(|| Sending::new(self));
        let attempt = self.deliver_now(&mut record).await;
        match attempt {
            Attempt::Stored => {
                self.forget(&record);
                Ok(())
            }
            Attempt::Unreachable(err) if is_audit(&record.url) => {
                log::warn!("Audit records wait, the server can't be reached: {err}");
                self.wait(record);
                Ok(())
            }
            Attempt::NotOpened(err) => {
                log::warn!("Audit records wait, the server can't open them: {err}");
                self.wait(record);
                Ok(())
            }
            Attempt::Busy(err) if is_audit(&record.url) => {
                log::info!("Audit records wait, the server takes no more just now: {err}");
                self.wait(record);
                Ok(())
            }
            Attempt::Refused(err)
            | Attempt::Failed(err)
            | Attempt::Unreachable(err)
            | Attempt::Busy(err)
            | Attempt::TooLarge(err) => {
                self.forget(&record);
                bail!("{err}")
            }
        }
    }

    /// Delivers a record that doesn't wait.
    ///
    /// Audit records are compliance evidence: 5xx and answers that make no sense
    /// are tried again, so transient failures don't silently drop them. When
    /// nobody is there, the record waits.
    ///
    /// The window is bounded on the other side: an older server remembers a
    /// record's id for five minutes only and would store a later repeat again.
    /// Counting attempts can't bound it. One is already up to 84s
    /// (post_request_ retries the TLS handshake up to four times at 12s each,
    /// then the TCP-proxy fallback adds 36s), and a suspend between attempts
    /// stretches the wall clock without limit. So it stops by elapsed time.
    async fn deliver_now(&self, record: &mut Record) -> Attempt {
        const RETRY_DEADLINE: Duration = Duration::from_secs(120);
        let attempts = self.backoff.len() + 1;
        let started = Instant::now();
        let mut number = 0;
        loop {
            number += 1;
            let err = match (self.send)(record.url.clone(), record.body(false)).await {
                Attempt::TooLarge(err) if is_audit(&record.url) => {
                    if self.smaller(record) {
                        number -= 1;
                        continue;
                    }
                    log::error!("The server doesn't take the word of a missing audit record either: {err}");
                    return Attempt::Refused(err);
                }
                Attempt::Failed(err) | Attempt::TooLarge(err) => err,
                Attempt::Busy(err) | Attempt::Unreachable(err) if !is_audit(&record.url) => err,
                done => {
                    if let Attempt::Refused(err) = &done {
                        log::error!("Audit post dropped: {err}");
                    }
                    return done;
                }
            };
            let delay = self.backoff.get(number - 1).filter(|_| started.elapsed() < RETRY_DEADLINE);
            if let Some(delay) = delay {
                log::warn!("Audit post failed (attempt {number}/{attempts}): {err}");
                self.keep(record);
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
    }

    /// Puts the record where it belongs among the waiting ones and starts the
    /// task that tries them.
    fn wait(self: &Arc<Self>, mut record: Record) {
        let mut waiting = self.waiting.lock().unwrap();
        // Asked for while it was tried, it may be there by now without anyone
        // having noted it. Under the lock, so the note finds the record here.
        record.disk = Disk::No;
        self.keep(&mut record);
        self.insert(&mut waiting, record);
        self.try_them(&mut waiting, &Handle::current());
    }

    fn insert(&self, waiting: &mut Waiting, record: Record) {
        let at = waiting.records.partition_point(|other| other.number < record.number);
        waiting.records.insert(at, record);
        if waiting.records.len() > self.max {
            if let Some(oldest) = waiting.records.pop_front() {
                self.forget(&oldest);
            }
            waiting.dropped += 1;
            if waiting.dropped == 1 {
                log::error!("More than {} audit records wait, the oldest are dropped", self.max);
            }
        }
    }

    fn try_them(self: &Arc<Self>, waiting: &mut Waiting, runtime: &Handle) {
        if waiting.running.is_none() {
            let id = waiting.next();
            waiting.running = Some(id);
            let task = Task(self.clone(), id);
            runtime.spawn(async move {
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
        // Again to the disk with what it didn't take
        for record in &mut self.waiting.lock().unwrap().records {
            self.keep(record);
        }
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
            let too_old = waiting.records[at].age() >= self.max_age;
            match attempt {
                Attempt::Stored => {}
                Attempt::NotOpened(_) | Attempt::Busy(_) | Attempt::Unreachable(_) if !too_old => {
                    return
                }
                Attempt::TooLarge(_) if self.smaller(&mut waiting.records[at]) => continue,
                Attempt::NotOpened(err) | Attempt::Busy(err) | Attempt::Unreachable(err) => {
                    log::error!("An audit record was dropped, it waited {:?}: {err}", self.max_age);
                    waiting.dropped += 1;
                }
                Attempt::Refused(err) | Attempt::TooLarge(err) => {
                    log::error!("A waiting audit record was dropped: {err}");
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
            if let Some(record) = waiting.records.remove(at) {
                self.forget(&record);
            }
        }
    }
}

/// Counts a record that is on its way without waiting.
struct Sending(Arc<Outbox>);

impl Sending {
    fn new(outbox: &Arc<Outbox>) -> Self {
        outbox.waiting.lock().unwrap().sending += 1;
        Self(outbox.clone())
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.0.waiting.lock().unwrap_or_else(|err| err.into_inner()).sending -= 1;
    }
}

/// The most bytes of a name, an ID or an address in a record, and of a path.
/// The caller sends them, and a server takes a record only up to a size.
pub(crate) const MAX_NAME: usize = 256;
pub(super) const MAX_PATH: usize = 1024;

/// Cuts every text in `value` to `max` bytes as JSON writes them.
pub(crate) fn clip_texts(value: &mut Value, max: usize) {
    match value {
        Value::String(text) => {
            let kept = hbb_common::audit::clip(text, max).len();
            text.truncate(kept);
        }
        Value::Array(items) => items.iter_mut().for_each(|item| clip_texts(item, max)),
        Value::Object(fields) => fields.values_mut().for_each(|field| clip_texts(field, max)),
        _ => {}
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
async fn attempt(url: String, body: Value) -> Attempt {
    use crate::common::SealedPost;
    if !is_audit(&url) {
        return match crate::post_request_with_status(url, body.to_string(), "").await {
            Ok((status, text)) => verdict(status, &text),
            Err(err) => Attempt::Unreachable(err.to_string()),
        };
    }
    let mut body = body;
    if !crate::server_rights_audit::ready(&mut body) {
        return Attempt::Refused("it is about a server the device has left".to_owned());
    }
    match crate::common::post_sealed_record(&url, &body).await {
        SealedPost::Answer(status, text) => verdict(status, &text),
        SealedPost::NotOpened(err) => Attempt::NotOpened(err),
        SealedPost::Busy(err) => Attempt::Busy(err),
        SealedPost::TooLarge(err) => Attempt::TooLarge(err),
        SealedPost::Failed(err) => Attempt::Failed(err),
        SealedPost::Unreachable(err) => Attempt::Unreachable(err),
        SealedPost::TooOld => {
            Attempt::Refused("it is older than this server keeps the time of".to_owned())
        }
        SealedPost::OnlySealed => {
            Attempt::Refused("the server has no key, and it goes sealed only".to_owned())
        }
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
        } else if (502..=504).contains(&status) {
            // A proxy with no server behind it
            Attempt::Unreachable(err)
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

    #[test]
    fn long_texts_of_the_caller_are_cut() {
        let mut audit = json!({"peer": ["1".repeat(5000), "\"\u{fc}".repeat(5000)], "type": 0, "ip": "10.0.0.1"});
        clip_texts(&mut audit, MAX_NAME);
        assert!(audit.to_string().len() < 700, "{} bytes", audit.to_string().len());
        assert_eq!(audit["peer"][0], "1".repeat(MAX_NAME));
        assert_eq!((&audit["type"], &audit["ip"]), (&json!(0), &json!("10.0.0.1")));
    }

    const URL: &str = "https://desk.example/api/audit/conn";

    /// An outbox whose server answers with what `answer` says, and what it got.
    fn outbox(
        max: usize,
        answer: impl Fn(&Value) -> Attempt + std::marker::Send + Sync + 'static,
    ) -> (Arc<Outbox>, Arc<Mutex<Vec<Value>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = got.clone();
        let send = move |_url: String, body: Value| -> BoxFuture<'static, Attempt> {
            let answer = answer(&body);
            if answer == Attempt::Stored {
                kept.lock().unwrap().push(body);
            }
            Box::pin(async move { answer })
        };
        let ms = Duration::from_millis;
        (Arc::new(Outbox::new(Box::new(send), [ms(1), ms(1)], ms(20), max, ms(1_500))), got)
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
                Attempt::NotOpened("refused".to_owned())
            }
        });
        for n in 1..=5 {
            outbox.post(URL.to_owned(), json!({ "n": n })).await.unwrap();
        }
        time::sleep(Duration::from_millis(1100)).await;
        assert!(numbers(&got).is_empty());
        assert_eq!(outbox.at_risk(), 3);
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
                (1, _) => Attempt::NotOpened("refused".to_owned()),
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
                1 => Attempt::NotOpened("refused".to_owned()),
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

    /// A server that can't open the records keeps them waiting, not only for so
    /// many tries: until it can, or until they are too old.
    #[tokio::test]
    async fn records_the_server_cannot_open_wait_until_they_are_too_old() {
        let opens = Arc::new(Mutex::new(false));
        let can = opens.clone();
        let (outbox, got) = outbox(10, move |_| {
            if *can.lock().unwrap() {
                Attempt::Stored
            } else {
                Attempt::NotOpened("secure_envelope_rejected".to_owned())
            }
        });
        outbox.post(URL.to_owned(), json!({ "n": 1 })).await.unwrap();
        time::sleep(Duration::from_millis(1_000)).await;
        outbox.post(URL.to_owned(), json!({ "n": 2 })).await.unwrap();
        until(|| outbox.waiting.lock().unwrap().records.len() == 1).await;
        assert!(numbers(&got).is_empty());
        *opens.lock().unwrap() = true;
        until(|| outbox.waiting.lock().unwrap().running.is_none()).await;
        assert_eq!(numbers(&got), [2]);
    }

    /// A file transfer that is too large sealed goes with fewer of its files
    /// named, waiting or not; the count stays.
    #[tokio::test]
    async fn a_record_that_is_too_large_names_fewer_files() {
        let first = Arc::new(Mutex::new(true));
        let (outbox, got) = outbox(10, move |v| {
            if v["n"] == 2 && std::mem::take(&mut *first.lock().unwrap()) {
                Attempt::NotOpened("refused".to_owned())
            } else if v["info"].as_str().unwrap().len() > 60 {
                Attempt::TooLarge("status 413".to_owned())
            } else {
                Attempt::Stored
            }
        });
        let files: Vec<_> = (0..10).map(|n| json!([format!("name-{n}"), 10 - n])).collect();
        let info = json!({"num": 40, "files": files}).to_string();
        for n in 1..=2 {
            outbox.post(URL.to_owned(), json!({"n": n, "info": info})).await.unwrap();
        }
        until(|| got.lock().unwrap().len() == 2).await;
        for sent in got.lock().unwrap().iter() {
            let info: Value = serde_json::from_str(sent["info"].as_str().unwrap()).unwrap();
            assert_eq!(info["num"], 40);
            assert_eq!(info["files"], json!([["name-0", 10], ["name-1", 9]]));
        }
    }

    /// A record that is too large with nothing left to leave out goes as a short
    /// one that says it is missing, waiting or not. It goes once, also when the
    /// server doesn't take that either.
    #[tokio::test]
    async fn a_record_that_stays_too_large_is_reported_missing_once() {
        for takes_it in [true, false] {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let seen = sent.clone();
            let send = move |url: String, body: Value| -> BoxFuture<'static, Attempt> {
                let mut seen = seen.lock().unwrap();
                seen.push((url, body.clone()));
                let answer = if seen.len() == 3 && takes_it {
                    // The second record waits
                    Attempt::NotOpened("refused".to_owned())
                } else if body["typ"] == 12 && takes_it {
                    Attempt::Stored
                } else {
                    Attempt::TooLarge("status 413".to_owned())
                };
                Box::pin(async move { answer })
            };
            let ms = Duration::from_millis;
            let outbox = Arc::new(Outbox::new(Box::new(send), [ms(1), ms(1)], ms(20), 10, ms(5_000)));
            let large = "x".repeat(20_000);
            for n in 1..=2 {
                let record = json!({"id": "123456789", "uuid": "dQ==", "nonce": n.to_string(), "ip": large});
                assert_eq!(outbox.post(URL.to_owned(), record).await.is_ok(), takes_it);
            }
            until(|| outbox.waiting.lock().unwrap().records.is_empty()).await;
            time::sleep(ms(100)).await;
            let sent = sent.lock().unwrap();
            let short: Vec<_> = sent.iter().filter(|(_, body)| body["typ"] == 12).collect();
            assert_eq!(short.len(), 2, "{takes_it}");
            for (url, body) in &short {
                assert_eq!(url, "https://desk.example/api/audit/alarm");
                assert_eq!((&body["id"], &body["uuid"]), (&json!("123456789"), &json!("dQ==")));
                let info: Value = serde_json::from_str(body["info"].as_str().unwrap()).unwrap();
                assert_eq!(info["kind"], "conn");
                assert!((20_000..20_200).contains(&info["size"].as_u64().unwrap()), "{info}");
                assert!(body.to_string().len() < 300);
            }
            assert_ne!(short[0].1["nonce"], short[1].1["nonce"]);
        }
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
                Attempt::NotOpened("refused".to_owned())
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
        for (status, text) in [(200, r#"{"error":"database is locked"}"#), (500, ""), (408, "")] {
            assert!(matches!(verdict(status, text), Attempt::Failed(_)), "{status} {text}");
        }
        assert!(matches!(verdict(429, "{}"), Attempt::Busy(_)));
        assert!(matches!(verdict(502, ""), Attempt::Unreachable(_)));
        for status in [400, 401, 404, 413] {
            assert!(matches!(verdict(status, "{}"), Attempt::Refused(_)), "{status}");
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    mod on_the_disk {
        use super::*;
        use crate::server::kept_records::{key, Folder};
        use hbb_common::{anyhow::anyhow, ResultType};
        use std::path::PathBuf;

        struct Dir(PathBuf);

        impl Dir {
            fn new() -> Self {
                Self(std::env::temp_dir().join(format!("nd-outbox-{}", uuid::Uuid::new_v4())))
            }

            fn folder(&self) -> Folder {
                Folder::at(self.0.clone(), 100, 100_000)
            }

            fn files(&self) -> usize {
                std::fs::read_dir(&self.0).map_or(0, |files| files.count())
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }

        fn start(outbox: &Arc<Outbox>, store: impl Store + 'static) {
            outbox.keep_in(Box::new(store), key(&[7; 64]).unwrap(), Handle::current());
        }

        fn record(n: u64) -> Value {
            json!({"n": n, "nonce": format!("id-{n}")})
        }

        /// The short record takes the place of the large one on the disk, too.
        #[tokio::test]
        async fn the_word_of_a_missing_record_outlives_the_process() {
            let dir = Dir::new();
            let (first, _) = outbox(10, |v| match v["typ"].as_u64() {
                Some(12) => Attempt::Unreachable("no network".to_owned()),
                _ => Attempt::TooLarge("status 413".to_owned()),
            });
            start(&first, dir.folder());
            first.wait(Record {
                number: 1,
                url: URL.to_owned(),
                body: record(1),
                happened: (Instant::now(), SystemTime::now()),
                tries: 0,
                disk: Disk::No,
                too_large: None,
            });
            until(|| first.waiting.lock().unwrap().records[0].body["typ"] == 12).await;
            until(|| first.at_risk() == 0 && dir.files() == 1).await;
            drop(first);

            let (second, got) = outbox(10, |_| Attempt::Stored);
            start(&second, dir.folder());
            until(|| dir.files() == 0).await;
            let got = got.lock().unwrap();
            assert_eq!((got.len(), &got[0]["typ"]), (1, &json!(12)));
        }

        /// What waited goes on after a restart, in order, with its time and ID,
        /// and once: nothing of it is left for the restart after.
        #[tokio::test]
        async fn records_outlive_the_process() {
            let dir = Dir::new();
            let (first, _) = outbox(10, |_| Attempt::Unreachable("no network".to_owned()));
            start(&first, dir.folder());
            for n in 1..=3 {
                first.post(URL.to_owned(), record(n)).await.unwrap();
            }
            until(|| first.at_risk() == 0).await;
            assert_eq!(dir.files(), 3);
            // One of them is damaged meanwhile
            let mut names: Vec<_> = std::fs::read_dir(&dir.0).unwrap().map(|f| f.unwrap().path()).collect();
            names.sort();
            std::fs::write(&names[1], b"damaged").unwrap();
            time::sleep(Duration::from_millis(1_000)).await;

            let (second, got) = outbox(10, |_| Attempt::Stored);
            start(&second, dir.folder());
            until(|| got.lock().unwrap().len() == 2).await;
            until(|| dir.files() == 0).await;
            assert_eq!(numbers(&got), [1, 3]);
            for sent in got.lock().unwrap().iter() {
                assert!(sent["age_seconds"].as_u64() >= Some(1), "{sent}");
                assert_eq!(sent["nonce"], format!("id-{}", sent["n"]));
            }

            let (third, again) = outbox(10, |_| Attempt::Stored);
            start(&third, dir.folder());
            time::sleep(Duration::from_millis(200)).await;
            assert!(again.lock().unwrap().is_empty());
        }

        /// The root service leaves the record that the server was allowed on the
        /// disk. It waits until the computer is enrolled, and a server that
        /// doesn't know the type refuses it once.
        #[tokio::test]
        async fn a_record_left_for_the_server_process_waits_for_the_enrollment() {
            let dir = Dir::new();
            let left = json!({"typ": 13, "info": "{}", "nonce": "id-13"});
            let leave = |dir: &Dir| {
                let url = "https://desk.example/api/audit/alarm".to_owned();
                crate::server::kept_records::leave_in(&mut dir.folder(), &key(&[7; 64]).unwrap(), url, left.clone()).unwrap()
            };
            leave(&dir);
            let enrolled = Arc::new(Mutex::new(false));
            let known = enrolled.clone();
            let (outbox, got) = outbox(10, move |_| match *known.lock().unwrap() {
                true => Attempt::Stored,
                false => Attempt::NotOpened("the device's key isn't known".to_owned()),
            });
            start(&outbox, dir.folder());
            time::sleep(Duration::from_millis(200)).await;
            assert_eq!((got.lock().unwrap().len(), dir.files()), (0, 1));
            *enrolled.lock().unwrap() = true;
            until(|| dir.files() == 0).await;
            assert_eq!(got.lock().unwrap()[0]["nonce"], "id-13");

            leave(&dir);
            let calls = Arc::new(Mutex::new(0));
            let count = calls.clone();
            let (older, _) = super::outbox(10, move |_| {
                *count.lock().unwrap() += 1;
                verdict(400, r#"{"error":"Invalid alarm_type"}"#)
            });
            start(&older, dir.folder());
            until(|| dir.files() == 0).await;
            time::sleep(Duration::from_millis(100)).await;
            assert_eq!(*calls.lock().unwrap(), 1);
        }

        /// The service starts again right after `--leave-server`.
        #[tokio::test]
        async fn a_record_can_be_on_the_disk_before_it_goes_out() {
            let dir = Dir::new();
            let (outbox, _) = outbox(10, |_| Attempt::Failed("status 500".to_owned()));
            let slow = Arc::new(Outbox { backoff: [Duration::from_secs(60); 2], ..Arc::into_inner(outbox).unwrap() });
            start(&slow, dir.folder());
            let sending = tokio::spawn({
                let slow = slow.clone();
                async move { slow.take(URL.to_owned(), record(1), true).await }
            });
            until(|| dir.files() == 1).await;
            sending.abort();
        }

        /// A record belongs to the server it was made for.
        #[tokio::test]
        async fn records_of_the_old_server_dont_go_to_the_new_one() {
            let dir = Dir::new();
            let (before, _) = outbox(10, |_| Attempt::Unreachable("no network".to_owned()));
            start(&before, dir.folder());
            before.post(URL.to_owned(), record(1)).await.unwrap();
            until(|| before.at_risk() == 0).await;

            let went = Arc::new(Mutex::new(Vec::new()));
            let to = went.clone();
            let send = move |url: String, _: Value| -> BoxFuture<'static, Attempt> {
                let taken = crate::common::is_sealed_api_url(&url, "https://new.example");
                if taken {
                    to.lock().unwrap().push(url);
                }
                Box::pin(async move {
                    if taken { Attempt::Stored } else { Attempt::Refused("another server".to_owned()) }
                })
            };
            let ms = Duration::from_millis;
            let after = Arc::new(Outbox::new(Box::new(send), [ms(1), ms(1)], ms(20), 10, ms(60_000)));
            start(&after, dir.folder());
            until(|| dir.files() == 0).await;
            after.post("https://new.example/api/audit/conn".to_owned(), record(2)).await.unwrap();
            assert_eq!(*went.lock().unwrap(), ["https://new.example/api/audit/conn"]);
        }

        /// A disk that takes nothing.
        struct Full(Arc<Mutex<bool>>, Folder);

        impl Store for Full {
            fn keep(&mut self, name: &str, sealed: &[u8]) -> ResultType<()> {
                if *self.0.lock().unwrap() {
                    return Err(anyhow!("no space left on device"));
                }
                self.1.keep(name, sealed)
            }
            fn forget(&mut self, name: &str) -> ResultType<()> {
                self.1.forget(name)
            }
            fn after(&mut self, name: Option<&str>) -> ResultType<Option<(String, Vec<u8>)>> {
                self.1.after(name)
            }
        }

        /// The records wait in memory then, and go to the disk once it has room.
        #[tokio::test]
        async fn a_full_disk_stops_nothing() {
            let dir = Dir::new();
            let full = Arc::new(Mutex::new(true));
            let (outbox, _) = outbox(10, |_| Attempt::NotOpened("refused".to_owned()));
            start(&outbox, Full(full.clone(), dir.folder()));
            for n in 1..=2 {
                outbox.post(URL.to_owned(), record(n)).await.unwrap();
            }
            time::sleep(Duration::from_millis(100)).await;
            assert_eq!((outbox.at_risk(), dir.files()), (2, 0));
            *full.lock().unwrap() = false;
            until(|| outbox.at_risk() == 0).await;
            assert_eq!(dir.files(), 2);
        }
    }
}
