use super::*;
use std::{
    fs::File,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{ERROR_IO_PENDING, HANDLE},
    Storage::FileSystem::{FILE_FLAG_OVERLAPPED, FILE_SHARE_READ},
    System::IO::{DeviceIoControl, OVERLAPPED},
};

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("neodesk-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    root
}

fn soon(mut reached: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if reached() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A file whose next opener waits until this one is closed.
struct Held {
    file: Option<File>,
    // Windows writes to it until the file is closed
    request: Box<OVERLAPPED>,
}

impl Held {
    fn new(path: &Path) -> Self {
        const FSCTL_REQUEST_OPLOCK_LEVEL_1: u32 = 0x0009_0000;
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(7)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .open(path)
            .unwrap();
        let mut request = Box::new(OVERLAPPED::default());
        let asked = unsafe {
            DeviceIoControl(
                HANDLE(file.as_raw_handle()),
                FSCTL_REQUEST_OPLOCK_LEVEL_1,
                None,
                0,
                None,
                0,
                None,
                Some(&mut *request),
            )
        };
        assert_eq!(asked.unwrap_err().code(), ERROR_IO_PENDING.to_hresult());
        Self { file: Some(file), request }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.file.take());
        thread::sleep(Duration::from_millis(100));
        let _ = &self.request;
    }
}

#[test]
fn a_held_file_does_not_hold_the_caller() {
    static CLEAN_UP: OneAtATime = OneAtATime::new();
    let root = root("held");
    let left = root.join(format!("{PREFIX}left"));
    fs::write(&left, b"x").unwrap();
    let held = Held::new(&left);
    let parent = root.clone();
    let clean_up = move || remove_abandoned_in(&parent, PREFIX, Duration::ZERO);
    let start = Instant::now();
    assert!(CLEAN_UP.start(clean_up.clone()));
    assert!(start.elapsed() < Duration::from_secs(5));
    thread::sleep(Duration::from_secs(1));
    assert!(left.exists());
    assert!(!CLEAN_UP.start(clean_up.clone()), "the first one waits for the file");
    drop(held);
    assert!(soon(|| !left.exists()), "it goes on once the file is free");
    assert!(soon(|| CLEAN_UP.start(clean_up.clone())), "and the next one may run");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_folder_in_use_stays_whole() {
    let root = root("in-use");
    let left = root.join(format!("{PREFIX}left.stage"));
    fs::create_dir(&left).unwrap();
    let (script, package) = (left.join("a.bat"), left.join("update.msi"));
    fs::write(&script, b"x").unwrap();
    fs::write(&package, b"x").unwrap();
    // As Windows Installer has its package open
    let open = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(&package).unwrap();
    remove_abandoned_in(&root, PREFIX, Duration::ZERO);
    assert!(script.exists() && package.exists(), "an installer lost its files");
    drop(open);
    remove_abandoned_in(&root, PREFIX, Duration::ZERO);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    fs::remove_dir(&root).unwrap();
}

#[test]
fn the_settings_are_copied_with_their_dates_and_go_with_the_copy() {
    let root = root("settings");
    let config = root.join("NeoDesk Desktop.toml");
    let day_ago = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    for name in ["NeoDesk Desktop.toml", "NeoDesk Desktop2.toml", "NeoDesk Desktop_sequence", "other.txt"] {
        fs::write(root.join(name), name).unwrap();
    }
    File::options().write(true).open(&config).unwrap().set_modified(day_ago).unwrap();
    let folder = root.join("copy");
    fs::create_dir(&folder).unwrap();
    let copy = copy_settings_to(&config, folder.clone()).unwrap();
    assert_eq!(copy.config(), folder.join("NeoDesk Desktop.toml"));
    let date = fs::metadata(copy.config()).unwrap().modified().unwrap();
    assert!(date.duration_since(day_ago).unwrap_or_default() < Duration::from_secs(2), "an import goes by the date");
    let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["NeoDesk Desktop.toml", "NeoDesk Desktop2.toml", "NeoDesk Desktop_sequence"]);
    drop(copy);
    assert!(!folder.exists());
    fs::remove_dir_all(&root).unwrap();
}
