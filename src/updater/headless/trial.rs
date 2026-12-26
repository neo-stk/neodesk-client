//! The files of a Headless update: the swap of the program and its units,
//! the way back, and the record of the trial in between.
//!
//! The rule for every step: whatever moment the power fails at, `BIN` is the
//! old or the new program, whole, and the next start can tell from the disk
//! how to go on. So a file gets its name only once it is on the disk
//! ([`write_durable`], [`copy_durable`]), and the steps are in this order:
//!
//! 1. [`back_up`]: the old program and units next to `BIN`, then the trial.
//! 2. The watcher is installed and runs (systemd.rs). Until here nothing the
//!    computer uses has changed.
//! 3. [`commit`]: the new program takes the place of the old one in one
//!    rename, then each unit that changed.
//! 4. The watcher judges (watcher.rs), and [`roll_back`] or [`clear`] ends it.

use hbb_common::{anyhow::Context, bail, log, ResultType};
use serde_derive::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

/// The unit files of a portable install, as this version ships them.
pub(crate) const UNITS: [(&str, &str); 2] = [
    (
        "neodesk.service",
        include_str!("../../../packaging/headless/neodesk.service"),
    ),
    (
        "neodesk-isolation.service",
        include_str!("../../../packaging/headless/neodesk-isolation.service"),
    ),
];

/// Where an install lies. Tests use a folder of their own.
#[derive(Clone, Debug)]
pub(crate) struct Place {
    pub bin: PathBuf,
    pub units: PathBuf,
    /// Root's folder for the records, which outlives the stage
    pub data: PathBuf,
}

impl Place {
    pub fn system() -> Self {
        Place {
            bin: "/usr/bin/neodesk".into(),
            units: "/etc/systemd/system".into(),
            data: "/var/lib/neodesk-update".into(),
        }
    }

    /// Next to `BIN`, so a rename from here is one step on the same file
    /// system. /tmp is often another one.
    pub fn stage(&self) -> PathBuf {
        self.bin.with_file_name(".neodesk-update")
    }

    pub fn new_file(&self, name: &str) -> PathBuf {
        self.stage().join("new").join(name)
    }

    pub fn old_file(&self, name: &str) -> PathBuf {
        self.stage().join("old").join(name)
    }

    /// The old program, which is also the watcher's.
    pub fn old_bin(&self) -> PathBuf {
        self.old_file("neodesk")
    }

    pub fn new_bin(&self) -> PathBuf {
        self.new_file("neodesk")
    }

    fn trial_file(&self) -> PathBuf {
        self.data.join("trial.json")
    }

    fn answer_file(&self, answer: Answer) -> PathBuf {
        self.data.join(match answer {
            Answer::Accepted => "accepted.json",
            Answer::Rejected => "rejected.json",
        })
    }

    fn failed_file(&self) -> PathBuf {
        self.data.join("failed.json")
    }

    fn not_installed_file(&self) -> PathBuf {
        self.data.join("not-installed.json")
    }

    fn state_file(&self) -> PathBuf {
        self.data.join("state.json")
    }

    /// Held by the updater until its swap is done, then by the watcher.
    pub fn lock_file(&self) -> PathBuf {
        self.data.join("lock")
    }
}

/// The server's answer to a registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Accepted,
    Rejected,
}

/// How a trial that goes back ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Back {
    /// The version is bad: not tried again until a newer one is out
    Failed,
    /// Nobody could say: tried again later
    NoVerdict,
    /// The old version is asked first: the server takes it, so the new one
    /// failed, or it doesn't get in either
    AskOld,
}

/// An update that isn't settled yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Trial {
    pub number: String,
    pub from: String,
    pub to: String,
    pub from_sha256: String,
    pub to_sha256: String,
    /// The units this update replaces
    #[serde(default)]
    pub units: Vec<String>,
    pub started_at: i64,
    /// Set before the way back starts, so a power loss on it goes on with it
    #[serde(default)]
    pub back: Option<Back>,
    #[serde(default)]
    pub reason: String,
}

/// What a service writes once the server took its registration, or refused
/// it: the new version on trial, and the old one that is asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answered {
    pub trial: String,
    pub version: String,
    pub pid: u32,
    pub at: i64,
}

impl Trial {
    /// How long ago it began by the clock, nothing when that was set back.
    pub fn age(&self) -> Duration {
        let now = hbb_common::get_time() / 1000;
        Duration::from_secs(now.saturating_sub(self.started_at).max(0) as u64)
    }
}

/// A release that was downloaded and could not be put in place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NotInstalled {
    pub version: String,
    pub at: i64,
}

/// What the console is told.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    /// idle, waiting, updating, rolled_back, failed or cannot_update
    pub state: String,
    /// The version it is about, empty when none
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub reason: String,
}

impl State {
    pub fn new(state: &str, version: &str, reason: &str) -> Self {
        State {
            state: state.to_owned(),
            version: version.to_owned(),
            reason: reason.to_owned(),
        }
    }
}

/// Which program lies at `BIN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Live {
    Old,
    New,
    /// Somebody installed another one meanwhile
    Other,
}

pub(crate) fn sync_dir(dir: &Path) -> ResultType<()> {
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("can't sync {}", dir.display()))
}

fn parent(path: &Path) -> ResultType<&Path> {
    path.parent()
        .with_context(|| format!("{} has no folder", path.display()))
}

/// The name a file has until it is on the disk. systemd reads no unit whose
/// name starts with a dot.
fn unfinished(path: &Path) -> ResultType<PathBuf> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no name", path.display()))?;
    Ok(path.with_file_name(format!(".{}.nd-new", name.to_string_lossy())))
}

/// Gives `path` a content that `fill` writes, in one step: a reader and a
/// power loss see the old file or the new one, whole.
fn put(path: &Path, mode: u32, fill: impl FnOnce(&mut fs::File) -> ResultType<()>) -> ResultType<()> {
    let temp = unfinished(path)?;
    remove(&temp)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .with_context(|| format!("can't write {}", temp.display()))?;
    fill(&mut file)?;
    // The mode of open is narrowed by the umask
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path).with_context(|| format!("can't write {}", path.display()))?;
    sync_dir(parent(path)?)
}

pub(crate) fn write_durable(path: &Path, content: &[u8], mode: u32) -> ResultType<()> {
    put(path, mode, |file| Ok(file.write_all(content)?))
}

pub(crate) fn copy_durable(from: &Path, to: &Path, mode: u32) -> ResultType<()> {
    let mut source =
        fs::File::open(from).with_context(|| format!("can't read {}", from.display()))?;
    put(to, mode, |file| {
        std::io::copy(&mut source, file)?;
        Ok(())
    })
}

/// Removes a file, a link or a folder. Nothing there is fine.
pub(crate) fn remove(path: &Path) -> ResultType<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("can't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// A folder this account alone can use. One that is a link, or somebody
/// else's, is not taken over.
pub(crate) fn private_dir(path: &Path) -> ResultType<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(err) if err.kind() != ErrorKind::AlreadyExists => return Err(err.into()),
        _ => {}
    }
    let found = fs::symlink_metadata(path)?;
    let me = unsafe { hbb_common::libc::geteuid() };
    if !found.is_dir() || found.uid() != me {
        bail!("{} is not a folder of this account", path.display());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub(crate) fn sha256_of(path: &Path) -> ResultType<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("can't read {}", path.display()))?;
    Ok(crate::update_hash::sha256_reader_hex(&mut file)?)
}

/// Empties the stage and makes it anew. Fails when it isn't on the file
/// system of `BIN`, where the swap would be no single step.
pub(crate) fn fresh_stage(place: &Place) -> ResultType<()> {
    let stage = place.stage();
    private_dir(&stage)?;
    for name in ["new", "old"] {
        remove(&stage.join(name))?;
        private_dir(&stage.join(name))?;
    }
    if fs::metadata(&stage)?.dev() != fs::metadata(&place.bin)?.dev() {
        bail!(
            "{} is not on the file system of {}",
            stage.display(),
            place.bin.display()
        );
    }
    private_dir(&place.data)
}

/// The units the new version changes: its file differs from the one this
/// version ships, and the installed one is still ours. A unit an
/// administrator edited stays as it is.
pub(crate) fn changed_units(place: &Place) -> Vec<String> {
    UNITS
        .iter()
        .filter(|(name, ours)| {
            let new = fs::read(place.new_file(name)).ok();
            let installed = fs::read(place.units.join(name)).ok();
            match (new, installed) {
                (Some(new), Some(installed)) if new != ours.as_bytes() => {
                    let untouched = installed == ours.as_bytes();
                    if !untouched {
                        log::info!("{name} was edited on this computer, the update leaves it");
                    }
                    untouched
                }
                _ => false,
            }
        })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Step 1: the old program and units, then the record that says there is a
/// trial. Nothing in use changes.
pub(crate) fn back_up(place: &Place, trial: &Trial) -> ResultType<()> {
    copy_durable(&place.bin, &place.old_bin(), 0o755)?;
    if sha256_of(&place.old_bin())? != trial.from_sha256 {
        bail!("the backup is not the program that was installed");
    }
    for unit in &trial.units {
        copy_durable(&place.units.join(unit), &place.old_file(unit), 0o644)?;
    }
    sync_dir(&place.stage())?;
    sync_dir(parent(&place.bin)?)?;
    forget_answers(place)?;
    write_trial(place, trial)
}

/// Step 3: the new program takes the place of the old one.
pub(crate) fn commit(place: &Place, trial: &Trial) -> ResultType<()> {
    fs::rename(place.new_bin(), &place.bin)
        .with_context(|| format!("can't replace {}", place.bin.display()))?;
    sync_dir(parent(&place.bin)?)?;
    super::test_step("renamed");
    commit_units(place, trial)
}

/// Puts the new units in place, again when the updater didn't get through.
pub(crate) fn commit_units(place: &Place, trial: &Trial) -> ResultType<()> {
    for unit in &trial.units {
        copy_durable(&place.new_file(unit), &place.units.join(unit), 0o644)?;
    }
    Ok(())
}

pub(crate) fn live(place: &Place, trial: &Trial) -> ResultType<Live> {
    let sha256 = sha256_of(&place.bin)?;
    Ok(if sha256 == trial.to_sha256 {
        Live::New
    } else if sha256 == trial.from_sha256 {
        Live::Old
    } else {
        Live::Other
    })
}

/// Puts the old program back. It copies: the one in the stage is the watcher
/// itself, and it has to be there until the way back is done. On a disk that
/// is full the backup gets a second name instead, which takes no space; its
/// bytes are on the disk since [`back_up`].
pub(crate) fn restore_bin(place: &Place, trial: &Trial) -> ResultType<()> {
    let again = place.stage().join("restore");
    if let Err(err) = copy_durable(&place.old_bin(), &again, 0o755) {
        log::warn!("The backup can't be copied, it is put back itself: {err:#}");
        second_name(&place.old_bin(), &again)?;
    }
    if sha256_of(&again)? != trial.from_sha256 {
        bail!("the backup of {} is damaged", trial.from);
    }
    keep_label(place, &again);
    fs::rename(&again, &place.bin)?;
    sync_dir(parent(&place.bin)?)
}

fn second_name(of: &Path, name: &Path) -> ResultType<()> {
    // What is left of the copy
    remove(&unfinished(name)?)?;
    remove(name)?;
    fs::hard_link(of, name).with_context(|| format!("can't write {}", name.display()))
}

/// Puts the old units back.
pub(crate) fn restore_units(place: &Place, trial: &Trial) -> ResultType<()> {
    for unit in &trial.units {
        copy_durable(&place.old_file(unit), &place.units.join(unit), 0o644)?;
    }
    Ok(())
}

/// Whether the kernel has SELinux on, enforcing or not.
fn selinux() -> bool {
    Path::new("/sys/fs/selinux/enforce").exists()
}

fn label(program: &str, args: &[&std::ffi::OsStr]) {
    match std::process::Command::new(program).args(args).output() {
        Ok(done) if done.status.success() => {}
        Ok(done) => log::warn!("{program}: {}", String::from_utf8_lossy(&done.stderr).trim()),
        Err(err) => log::warn!("{program}: {err}"),
    }
}

/// Gives a file that is about to become `BIN` the SELinux label `BIN` has,
/// before the rename: a power loss right after it leaves no program systemd
/// may not start.
pub(crate) fn keep_label(place: &Place, file: &Path) {
    if selinux() {
        let mut reference = std::ffi::OsString::from("--reference=");
        reference.push(&place.bin);
        label("chcon", &[&reference, file.as_os_str()]);
    }
}

/// The labels of the policy, once everything has its name.
pub(crate) fn restore_labels(place: &Place, trial: &Trial) {
    if selinux() {
        label("restorecon", &["-F".as_ref(), place.bin.as_os_str()]);
        for unit in &trial.units {
            label("restorecon", &["-F".as_ref(), place.units.join(unit).as_os_str()]);
        }
    }
}

/// None when there is none. A record that doesn't read is an error, so
/// nobody takes a computer in the middle of an update for one without.
pub(crate) fn read_trial(place: &Place) -> ResultType<Option<Trial>> {
    match fs::read(place.trial_file()) {
        Ok(text) => Ok(Some(
            serde_json::from_slice(&text).context("the record of the update doesn't read")?,
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// The record of an update doesn't read. The backup stays, and the console
/// says where. Says it once in the log.
pub(crate) fn note_damaged(place: &Place, err: &hbb_common::anyhow::Error) {
    let kept = place.stage().join("old");
    let reason = format!("the record of the update is damaged, the version before is kept in {}", kept.display());
    let state = State::new("failed", "", &reason);
    if read_state(place) != state {
        log::error!("{err:#}: {reason}");
        write_state(place, &state);
    }
}

pub(crate) fn write_trial(place: &Place, trial: &Trial) -> ResultType<()> {
    write_durable(&place.trial_file(), &serde_json::to_vec(trial)?, 0o600)
}

/// Remembers that `version` can't be put in place now ([`not_now`]).
pub(crate) fn note_not_installed(place: &Place, version: &str, now: i64) {
    let note = NotInstalled {
        version: version.to_owned(),
        at: now,
    };
    let written = private_dir(&place.data).and_then(|_| {
        write_durable(&place.not_installed_file(), &serde_json::to_vec(&note)?, 0o600)
    });
    if let Err(err) = written {
        log::warn!("{version} is downloaded again sooner: {err:#}");
    }
}

pub(crate) fn not_installed(place: &Place) -> Option<NotInstalled> {
    serde_json::from_slice(&fs::read(place.not_installed_file()).ok()?).ok()
}

/// The trial is over. The stage goes last, it holds the watcher.
pub(crate) fn end_trial(place: &Place) -> ResultType<()> {
    remove(&place.trial_file())?;
    forget_answers(place)?;
    sync_dir(&place.data)
}

pub(crate) fn write_answer(place: &Place, answer: Answer, word: &Answered) -> ResultType<()> {
    write_durable(&place.answer_file(answer), &serde_json::to_vec(word)?, 0o600)
}

/// A process that starts has no word of its server yet.
pub(crate) fn forget_answers(place: &Place) -> ResultType<()> {
    remove(&place.answer_file(Answer::Accepted))?;
    remove(&place.answer_file(Answer::Rejected))
}

/// The word of the service of `version` in this trial, if it gave it.
pub(crate) fn read_answer(
    place: &Place,
    trial: &Trial,
    version: &str,
    answer: Answer,
) -> Option<Answered> {
    let word: Answered =
        serde_json::from_slice(&fs::read(place.answer_file(answer)).ok()?).ok()?;
    (word.trial == trial.number && word.version == version).then_some(word)
}

pub(crate) fn note_failed(place: &Place, version: &str) -> ResultType<()> {
    write_durable(&place.failed_file(), &serde_json::to_vec(version)?, 0o600)
}

pub(crate) fn failed_version(place: &Place) -> Option<String> {
    serde_json::from_slice(&fs::read(place.failed_file()).ok()?).ok()
}

pub(crate) fn read_state(place: &Place) -> State {
    fs::read(place.state_file())
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_else(|| State::new("idle", "", ""))
}

pub(crate) fn write_state(place: &Place, state: &State) {
    if read_state(place) == *state {
        return;
    }
    let written = private_dir(&place.data).and_then(|_| {
        write_durable(&place.state_file(), &serde_json::to_vec(state)?, 0o600)
    });
    if let Err(err) = written {
        log::warn!("The state of the update isn't kept: {err}");
    }
}

/// An exclusive lock that ends with the process at the latest.
pub(crate) struct Lock(#[allow(dead_code)] fs::File);

/// None while somebody else has it.
pub(crate) fn lock(place: &Place) -> ResultType<Option<Lock>> {
    use std::os::fd::AsRawFd;
    private_dir(&place.data)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(hbb_common::libc::O_NOFOLLOW)
        .open(place.lock_file())?;
    let flags = hbb_common::libc::LOCK_EX | hbb_common::libc::LOCK_NB;
    if unsafe { hbb_common::libc::flock(file.as_raw_fd(), flags) } == 0 {
        return Ok(Some(Lock(file)));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(err.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Install {
        root: PathBuf,
        place: Place,
        trial: Trial,
    }

    impl Drop for Install {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn text(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
    }

    /// An installed old version with a staged new one that changes
    /// neodesk.service.
    fn install() -> Install {
        let root = std::env::temp_dir().join(format!("nd-trial-{}", uuid::Uuid::new_v4()));
        let place = Place {
            bin: root.join("bin/neodesk"),
            units: root.join("units"),
            data: root.join("data"),
        };
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(&place.units).unwrap();
        fs::write(&place.bin, "old").unwrap();
        for (name, ours) in UNITS {
            fs::write(place.units.join(name), ours).unwrap();
        }
        fresh_stage(&place).unwrap();
        fs::write(place.new_bin(), "new").unwrap();
        fs::write(place.new_file("neodesk.service"), "new unit").unwrap();
        fs::write(place.new_file("neodesk-isolation.service"), UNITS[1].1).unwrap();
        let trial = Trial {
            number: "7".to_owned(),
            from: "1.7.1".to_owned(),
            to: "1.7.2".to_owned(),
            from_sha256: sha256_of(&place.bin).unwrap(),
            to_sha256: sha256_of(&place.new_bin()).unwrap(),
            units: changed_units(&place),
            started_at: 0,
            back: None,
            reason: String::new(),
        };
        Install { root, place, trial }
    }

    #[test]
    fn the_swap_and_the_way_back_cover_the_program_and_the_changed_unit() {
        let Install { place, trial, .. } = &install();
        assert_eq!(trial.units, ["neodesk.service"]);
        back_up(place, trial).unwrap();
        assert_eq!(live(place, trial).unwrap(), Live::Old);
        commit(place, trial).unwrap();
        assert_eq!(live(place, trial).unwrap(), Live::New);
        assert_eq!(text(&place.units.join("neodesk.service")), "new unit");
        // Twice: a power loss on the way back starts it over
        for _ in 0..2 {
            restore_bin(place, trial).unwrap();
            restore_units(place, trial).unwrap();
            assert_eq!(live(place, trial).unwrap(), Live::Old);
            assert_eq!(text(&place.units.join("neodesk.service")), UNITS[0].1);
            assert!(place.old_bin().exists(), "the watcher's program is gone");
        }
    }

    #[test]
    fn a_unit_somebody_edited_stays() {
        let Install { place, .. } = &install();
        fs::write(place.units.join("neodesk.service"), "[Service]\nNice=5\n").unwrap();
        assert!(changed_units(place).is_empty());
    }

    #[test]
    fn a_damaged_backup_is_never_put_back() {
        let Install { place, trial, .. } = &install();
        back_up(place, trial).unwrap();
        commit(place, trial).unwrap();
        fs::write(place.old_bin(), "ol").unwrap();
        assert!(restore_bin(place, trial).is_err());
        assert_eq!(live(place, trial).unwrap(), Live::New);
    }

    #[test]
    fn a_full_disk_keeps_no_backup_from_coming_back() {
        let Install { place, trial, .. } = &install();
        back_up(place, trial).unwrap();
        commit(place, trial).unwrap();
        // The copy stopped in the middle
        let copy = unfinished(&place.stage().join("restore")).unwrap();
        fs::write(&copy, "half a copy").unwrap();
        second_name(&place.old_bin(), &place.stage().join("restore")).unwrap();
        assert!(!copy.exists(), "what is left of the copy stays");
        fs::rename(place.stage().join("restore"), &place.bin).unwrap();
        assert_eq!(live(place, trial).unwrap(), Live::Old);
        // The stage goes, the program stays
        remove(&place.stage()).unwrap();
        assert_eq!(live(place, trial).unwrap(), Live::Old);
    }

    #[test]
    fn a_program_installed_meanwhile_is_neither() {
        let Install { place, trial, .. } = &install();
        fs::write(&place.bin, "from the deb").unwrap();
        assert_eq!(live(place, trial).unwrap(), Live::Other);
    }

    #[test]
    fn the_word_of_another_trial_or_version_doesnt_count() {
        let Install { place, trial, .. } = &install();
        let good = Answered {
            trial: "7".to_owned(),
            version: "1.7.2".to_owned(),
            pid: 1,
            at: 0,
        };
        let read = |version, answer| read_answer(place, trial, version, answer);
        assert_eq!(read("1.7.2", Answer::Accepted), None);
        for (number, version, counts) in
            [("6", "1.7.2", false), ("7", "1.7.1", false), ("7", "1.7.2", true)]
        {
            let word = Answered {
                trial: number.to_owned(),
                version: version.to_owned(),
                ..good.clone()
            };
            write_answer(place, Answer::Accepted, &word).unwrap();
            assert_eq!(read("1.7.2", Answer::Accepted).is_some(), counts, "{number} {version}");
            // A yes is no no, and the new version's no word of the old one
            assert_eq!(read("1.7.2", Answer::Rejected), None);
        }
        assert_eq!(read("1.7.1", Answer::Accepted), None);
        write_answer(place, Answer::Rejected, &good).unwrap();
        assert!(read("1.7.2", Answer::Rejected).is_some());
        forget_answers(place).unwrap();
        assert_eq!(read("1.7.2", Answer::Accepted), None);
        assert_eq!(read("1.7.2", Answer::Rejected), None);
    }

    #[test]
    fn a_record_that_doesnt_read_is_not_no_trial() {
        let Install { place, trial, .. } = &install();
        assert_eq!(read_trial(place).unwrap(), None);
        write_trial(place, trial).unwrap();
        assert_eq!(read_trial(place).unwrap().as_ref(), Some(trial));
        fs::write(place.data.join("trial.json"), "{").unwrap();
        assert!(read_trial(place).is_err());
    }

    #[test]
    fn a_link_in_the_place_of_the_stage_is_refused() {
        let Install { root, place, .. } = &install();
        remove(&place.stage()).unwrap();
        std::os::unix::fs::symlink(root.join("data"), place.stage()).unwrap();
        assert!(fresh_stage(place).is_err());
    }

    #[test]
    fn one_has_the_lock() {
        let Install { place, .. } = &install();
        let first = lock(place).unwrap();
        assert!(first.is_some());
        assert!(lock(place).unwrap().is_none());
        drop(first);
        assert!(lock(place).unwrap().is_some());
    }
}
