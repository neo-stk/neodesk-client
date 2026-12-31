//! The audit records that wait (audit_outbox.rs) on the disk, so a shutdown,
//! a sign-out or a crash doesn't lose them.
//!
//! One file per record in a folder next to the service's settings, sealed
//! with a key made of the device's own, which only the app's service and the
//! server process it started have. On Linux and macOS the server process runs
//! as the person signed in, so the root service writes and reads the files
//! for it ([`Service`]) and never opens them.

#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::{bail, log};
use hbb_common::{
    sodiumoxide::crypto::{auth::hmacsha256, hash::sha256, secretbox},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// How many records are kept at most, and how many bytes. The oldest go first.
pub const MAX_RECORDS: usize = 1000;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const MAX_BYTES: u64 = 10_000_000;

/// What the key is for: the device's key signs and seals other things, too.
const LABEL: &[u8] = b"NeoDesk audit records on the disk, 1";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Kept {
    /// The order the records happened in: microseconds since 1970, each
    /// number once.
    pub number: u64,
    /// When it happened, in milliseconds since 1970.
    pub at: u64,
    /// Where it goes, which names the server it belongs to.
    pub url: String,
    pub body: Value,
}

impl Kept {
    /// Its file's name: names in order are records in order.
    pub fn name(&self) -> String {
        let id = sha256::hash(self.body["nonce"].as_str().unwrap_or_default().as_bytes());
        format!("{:020}-{}", self.number, hex::encode(&id.0[..8]))
    }

    pub fn seal(&self, key: &secretbox::Key) -> ResultType<Vec<u8>> {
        let nonce = secretbox::gen_nonce();
        let sealed = secretbox::seal(&serde_json::to_vec(self)?, &nonce, key);
        Ok([nonce.0.as_slice(), &sealed].concat())
    }

    /// None when it isn't what this device sealed under this name.
    pub fn open(name: &str, bytes: &[u8], key: &secretbox::Key) -> Option<Self> {
        let nonce = secretbox::Nonce::from_slice(bytes.get(..secretbox::NONCEBYTES)?)?;
        let plain = secretbox::open(&bytes[secretbox::NONCEBYTES..], &nonce, key).ok()?;
        serde_json::from_slice::<Self>(&plain).ok().filter(|kept| kept.name() == name)
    }
}

/// The key for the files, of the device's secret key.
pub fn key(device_key: &[u8]) -> Option<secretbox::Key> {
    let seed = hmacsha256::Key::from_slice(device_key.get(..hmacsha256::KEYBYTES)?)?;
    secretbox::Key::from_slice(&hmacsha256::authenticate(LABEL, &seed).0)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn is_name(name: &str) -> bool {
    name.split_once('-').map_or(false, |(number, id)| {
        number.len() == 20
            && number.bytes().all(|b| b.is_ascii_digit())
            && id.len() == 16
            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Where the sealed records are.
pub trait Store: Send {
    fn keep(&mut self, name: &str, sealed: &[u8]) -> ResultType<()>;
    fn forget(&mut self, name: &str) -> ResultType<()>;
    /// The first record behind the one with this name, or the first of all.
    fn after(&mut self, name: Option<&str>) -> ResultType<Option<(String, Vec<u8>)>>;
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
/// The files, for the process that may write them: the Windows server
/// process, NeoDesk Headless and the root service.
pub struct Folder {
    dir: PathBuf,
    max: usize,
    max_bytes: u64,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl Folder {
    pub fn new() -> Self {
        let app = hbb_common::config::APP_NAME.read().unwrap().clone();
        Self::at(hbb_common::config::Config::path(format!("{app}_audit_records")), MAX_RECORDS, MAX_BYTES)
    }

    pub fn at(dir: PathBuf, max: usize, max_bytes: u64) -> Self {
        Self { dir, max, max_bytes }
    }

    /// The files' names and sizes, the oldest first.
    fn files(&self) -> io::Result<Vec<(String, u64)>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut files: Vec<_> = entries
            .flatten()
            .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
            .filter(|(name, _)| is_name(name))
            .map(|(name, entry)| (name, entry.metadata().map_or(0, |meta| meta.len())))
            .collect();
        files.sort();
        Ok(files)
    }

    fn make_dir(&self) -> io::Result<()> {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.recursive(true).create(&self.dir)
    }

    /// Makes room for one more file of this size.
    fn make_room(&self, name: &str, size: u64) -> io::Result<()> {
        let mut files = self.files()?;
        files.retain(|(other, _)| other != name);
        let mut bytes = size + files.iter().map(|(_, size)| size).sum::<u64>();
        let mut left = files.len() + 1;
        let mut dropped = 0;
        for (oldest, size) in files {
            if left <= self.max && bytes <= self.max_bytes {
                break;
            }
            fs::remove_file(self.dir.join(oldest))?;
            (left, bytes, dropped) = (left - 1, bytes - size, dropped + 1);
        }
        if dropped > 0 {
            log::error!("Too many audit records wait on the disk, the {dropped} oldest are dropped there");
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl Store for Folder {
    fn keep(&mut self, name: &str, sealed: &[u8]) -> ResultType<()> {
        if !is_name(name) || sealed.len() as u64 > self.max_bytes {
            bail!("not a record to keep");
        }
        self.make_dir()?;
        self.make_room(name, sealed.len() as u64)?;
        // Complete under another name first, and then under its own
        crate::response::write_private(&self.dir.join(name), sealed)?;
        Ok(())
    }

    fn forget(&mut self, name: &str) -> ResultType<()> {
        if !is_name(name) {
            bail!("not a record's name");
        }
        match fs::remove_file(self.dir.join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    fn after(&mut self, name: Option<&str>) -> ResultType<Option<(String, Vec<u8>)>> {
        if name.is_none() {
            // What a crash left half written
            for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
                if Path::new(&entry.file_name()).extension().map_or(false, |ext| ext == "tmp") {
                    fs::remove_file(entry.path()).ok();
                }
            }
        }
        for (file, size) in self.files()? {
            if name.map_or(false, |name| file.as_str() <= name) {
                continue;
            }
            // One that can't be read is handed on empty: it doesn't open, and
            // the caller drops it
            let bytes = if size > self.max_bytes {
                Vec::new()
            } else {
                fs::read(self.dir.join(&file)).unwrap_or_default()
            };
            return Ok(Some((file, bytes)));
        }
        Ok(None)
    }
}

/// What the server process asks the root service, which has a [`Folder`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Ask {
    /// The name and the sealed record in base64.
    Keep(String, String),
    Forget(String),
    After(Option<String>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Answer {
    Done,
    Record(Option<(String, String)>),
    Failed(String),
}

/// The root service's side; the caller checked who asks (ipc.rs).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn answer(ask: Ask) -> Answer {
    // One at a time: a server process can end while the next one starts
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|err| err.into_inner());
    let mut folder = Folder::new();
    let answer = match ask {
        Ask::Keep(name, sealed) => crate::decode64(sealed)
            .map_err(Into::into)
            .and_then(|sealed| folder.keep(&name, &sealed))
            .map(|()| Answer::Done),
        Ask::Forget(name) => folder.forget(&name).map(|()| Answer::Done),
        Ask::After(name) => folder.after(name.as_deref()).map(|found| {
            Answer::Record(found.map(|(name, sealed)| (name, crate::encode64(sealed))))
        }),
    };
    answer.unwrap_or_else(|err| Answer::Failed(err.to_string()))
}

/// The files of the root service, for the server process of the person
/// signed in.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct Service;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Service {
    fn ask(ask: Ask) -> ResultType<Answer> {
        match crate::ipc::ask_for_kept_audit_records(ask)? {
            Answer::Failed(err) => bail!("{err}"),
            answer => Ok(answer),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Store for Service {
    fn keep(&mut self, name: &str, sealed: &[u8]) -> ResultType<()> {
        Self::ask(Ask::Keep(name.to_owned(), crate::encode64(sealed))).map(|_| ())
    }

    fn forget(&mut self, name: &str) -> ResultType<()> {
        Self::ask(Ask::Forget(name.to_owned())).map(|_| ())
    }

    fn after(&mut self, name: Option<&str>) -> ResultType<Option<(String, Vec<u8>)>> {
        match Self::ask(Ask::After(name.map(str::to_owned)))? {
            Answer::Record(Some((name, sealed))) => Ok(Some((name, crate::decode64(sealed)?))),
            _ => Ok(None),
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
/// Where this process keeps its records and the key for them: only an
/// installed app does, and only the process that seals for the device.
pub fn store() -> Option<(Box<dyn Store>, secretbox::Key)> {
    if !crate::is_server() || !crate::platform::is_installed() {
        return None;
    }
    let key = key(&hbb_common::config::Config::get_key_pair().0)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if hbb_common::config::Config::secrets_in_memory() {
        return Some((Box::new(Service), key));
    }
    crate::platform::is_root().then(|| (Box::new(Folder::new()) as Box<dyn Store>, key))
}

/// Leaves a record of this moment for the next server process, from another
/// one that has the device's key and may write the files: the root service, or
/// a command while nothing runs.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn leave(url: String, body: Value) -> ResultType<()> {
    use hbb_common::config::Config;
    hbb_common::sodiumoxide::init().ok();
    let without_key = Config::get_existing_key_pair().is_none().then(Config::get);
    let device_key = Config::get_key_pair();
    // A new key is written by another thread, and this process may end first
    for _ in 0..100 {
        if without_key.as_ref() != Some(&Config::get()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let Some(key) = key(&device_key.0) else {
        bail!("this process doesn't have the device's key");
    };
    leave_in(&mut Folder::new(), &key, url, body)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(super) fn leave_in(store: &mut dyn Store, key: &secretbox::Key, url: String, body: Value) -> ResultType<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let record = Kept { number: now.as_micros() as u64, at: now.as_millis() as u64, url, body };
    store.keep(&record.name(), &record.seal(key)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kept(number: u64) -> Kept {
        Kept {
            number,
            at: number / 1000,
            url: "https://desk.example/api/audit/conn".to_owned(),
            body: json!({"nonce": format!("n-{number}"), "peer": ["123456789", "Olga"], "target": "10.0.0.5:3389"}),
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("nd-kept-{}", uuid::Uuid::new_v4())))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn all(folder: &mut Folder) -> Vec<(String, Vec<u8>)> {
        let mut found = Vec::new();
        while let Some(record) = folder.after(found.last().map(|(name, _): &(String, _)| name.as_str())).unwrap() {
            found.push(record);
        }
        found
    }

    /// Only this device opens a file, only under its own name, and only whole.
    #[test]
    fn a_file_opens_only_as_what_was_sealed() {
        let device = [7; 64];
        let key = key(&device).unwrap();
        // The label makes it a key of its own
        assert_ne!(key.0, device[..32]);
        let record = kept(1_800_000_000_000_000);
        let sealed = record.seal(&key).unwrap();
        // Neither the caller nor where a tunnel leads can be read
        for secret in ["Olga", "10.0.0.5"] {
            assert!(!String::from_utf8_lossy(&sealed).contains(secret));
        }
        assert_eq!(Kept::open(&record.name(), &sealed, &key), Some(record.clone()));
        assert_eq!(Kept::open(&kept(5).name(), &sealed, &key), None);
        assert_eq!(Kept::open(&record.name(), &sealed, &super::key(&[8; 64]).unwrap()), None);
        let mut damaged = sealed.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(Kept::open(&record.name(), &damaged, &key), None);
        assert_eq!(Kept::open(&record.name(), &sealed[..10], &key), None);
        assert_eq!(Kept::open(&record.name(), &[], &key), None);
    }

    #[test]
    fn the_folder_keeps_the_newest_within_its_limits() {
        let dir = Dir::new();
        let mut folder = Folder::at(dir.0.clone(), 3, 100);
        assert!(folder.after(None).unwrap().is_none());
        for n in [2, 1, 3, 4] {
            folder.keep(&kept(n).name(), &[n as u8; 20]).unwrap();
        }
        let names = |folder: &mut Folder| all(folder).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(names(&mut folder), [2, 3, 4].map(|n| kept(n).name()));
        // The same record again takes no more room
        folder.keep(&kept(4).name(), &[4; 20]).unwrap();
        assert_eq!(names(&mut folder).len(), 3);
        folder.keep(&kept(5).name(), &[5; 70]).unwrap();
        assert_eq!(names(&mut folder), [4, 5].map(|n| kept(n).name()));
        assert!(folder.keep(&kept(6).name(), &[6; 101]).is_err());
        folder.forget(&kept(4).name()).unwrap();
        folder.forget(&kept(4).name()).unwrap();
        assert_eq!(all(&mut folder), [(kept(5).name(), vec![5; 70])]);
    }

    /// The names come from the server process, and what is no record isn't
    /// touched, except what a crash left half written.
    #[test]
    fn only_records_are_read_written_and_removed() {
        let dir = Dir::new();
        let mut folder = Folder::at(dir.0.join("records"), 3, 100);
        for name in ["../a", "", "x", "00000000000000000001-0123456789abcdeg", "1-0123456789abcdef"] {
            assert!(folder.keep(name, b"x").is_err(), "{name}");
            assert!(folder.forget(name).is_err(), "{name}");
        }
        folder.keep(&kept(1).name(), b"x").unwrap();
        fs::write(dir.0.join("records/other"), b"x").unwrap();
        fs::write(dir.0.join("records").join(format!("{}.tmp", kept(2).name())), b"half").unwrap();
        assert_eq!(all(&mut folder).len(), 1);
        let mut left: Vec<_> = fs::read_dir(dir.0.join("records")).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [kept(1).name().as_str(), "other"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(dir.0.join("records")), 0o700);
            assert_eq!(mode(dir.0.join("records").join(kept(1).name())), 0o600);
        }
    }
}
