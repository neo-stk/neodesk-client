//! The copy of the app that runs as root.
//!
//! launchd starts the background service, and the app at the login window,
//! from `/Library/Application Support/<app>/Applications/<app>.app`. Root
//! alone can change that folder and every folder above it. A version gets
//! there in one way ([`take`]): it is copied into a new folder of root's
//! without access lists, checked there, and then takes the place of the one
//! before. The app in /Applications runs as the signed-in person only.
//!
//! The path ends in `/Applications/<app>.app` on purpose: the update of a
//! release from before the copy looks for that in the command line of what
//! it started, and rolls back otherwise.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/service_copy.rs`.

use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Root's folder for the data of apps.
pub const LIBRARY: &str = "/Library/Application Support";

/// Runs a system tool, and says why it failed.
pub type Run<'a> = &'a dyn Fn(&str, &[&OsStr]) -> Result<(), String>;

/// The folder of the copy, below `library`.
pub fn folder(library: &Path, app: &str) -> PathBuf {
    library.join(app).join("Applications")
}

/// The copy itself.
pub fn bundle(library: &Path, app: &str) -> PathBuf {
    folder(library, app).join(format!("{app}.app"))
}

/// Where [`take`] keeps the copy it replaced, until the update that did it
/// is settled.
pub fn before(library: &Path, app: &str) -> PathBuf {
    folder(library, app).join(format!(".{app}.before"))
}

/// The bundle a program lies in: `<bundle>/Contents/MacOS/<program>`.
pub fn bundle_of_program(program: &Path) -> Option<PathBuf> {
    let macos = program.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then(|| bundle.to_owned())
}

/// Whether `one` and `other` are folders of programs of the installed app:
/// the one in /Applications, or the copy's.
pub fn both_installed(one: &Path, other: &Path, app: &str) -> bool {
    let installed = |dir: &Path| installed_bundles(app).iter().any(|bundle| bundle.join("Contents/MacOS") == dir);
    installed(one) && installed(other)
}

/// The installed app: the one in /Applications, which the signed-in person
/// runs, and the copy.
fn installed_bundles(app: &str) -> [PathBuf; 2] {
    [Path::new("/Applications").join(format!("{app}.app")), bundle(Path::new(LIBRARY), app)]
}

/// Whether a program is one of the installed app's.
pub fn is_of_installed(program: &Path, app: &str) -> bool {
    installed_bundles(app).iter().any(|bundle| program.starts_with(bundle))
}

/// Whether a launchd plist starts the copy.
pub fn starts_copy(plist: &str, app: &str) -> bool {
    plist.contains(&format!("{}/Contents/MacOS/", bundle(Path::new(LIBRARY), app).display()))
}

/// Whether version `one` is above `other`: 1.6.2 is above 1.6.2-rc.10, and
/// that above 1.6.2-rc.9. A text without a number is no version: above
/// nothing, and nothing is above it.
pub fn newer(one: &str, other: &str) -> bool {
    match (version(one), version(other)) {
        (Some(one), Some(other)) => one > other,
        _ => false,
    }
}

/// Whether a text is a version [`newer`] can compare.
pub fn is_version(text: &str) -> bool {
    version(text).is_some()
}

/// The numbers of a version, then whether it is a release, then the numbers
/// of its suffix.
fn version(text: &str) -> Option<(Vec<u64>, bool, Vec<u64>)> {
    let (core, suffix) = match text.trim().split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (text.trim(), None),
    };
    let mut numbers = core.split('.').map(|part| part.parse().ok()).collect::<Option<Vec<u64>>>()?;
    numbers.resize(4, 0);
    let suffix_numbers = suffix.map_or_else(Vec::new, |suffix| {
        suffix.split(['.', '-']).filter_map(|part| part.parse().ok()).collect()
    });
    Some((numbers, suffix.is_none(), suffix_numbers))
}

/// How long the app has been gone from /Applications, in the time the
/// service watched it. Time in which it can't look, or an update runs,
/// doesn't count.
#[derive(Default)]
pub struct Gone(std::time::Duration);

impl Gone {
    /// After this long a service nobody manages removes itself.
    pub const LIMIT: std::time::Duration = std::time::Duration::from_secs(3600);

    /// `there`: whether the app is in /Applications, None when that can't
    /// be said now. True when it was gone for the whole time.
    pub fn tick(&mut self, there: Option<bool>, passed: std::time::Duration) -> bool {
        match there {
            Some(true) => self.0 = Default::default(),
            Some(false) => self.0 += passed,
            None => {}
        }
        self.0 >= Self::LIMIT
    }
}

/// What codesign holds an app against: its identifier and the team that
/// signed it. None for an identifier or a team that can't be one.
pub fn requirement(identifier: &str, team: &str) -> Option<String> {
    let plain = |text: &str, more: &str| {
        !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || more.contains(c))
    };
    (plain(identifier, ".-") && plain(team, "")).then(|| {
        format!(
            "=anchor apple generic and identifier \"{identifier}\" and certificate leaf[subject.OU] = \"{team}\""
        )
    })
}

/// The programs and frameworks of an app, each with the hash of its code (as
/// base64) that the app's signature holds: from its CodeResources.
///
/// macOS checks a program inside an app only against its name and team, so an
/// older one of ours in a newer app passes `codesign --verify --deep`. Its
/// hash is another one.
pub fn sealed_code(resources: &str) -> Result<Vec<(String, String)>, String> {
    let odd = || "its signature lists the programs in an unknown way".to_owned();
    let files = resources.split_once("<key>files2</key>").ok_or_else(odd)?.1;
    let files = files.split_once("<key>rules</key>").map_or(files, |(files, _)| files);
    let between = |text: &str, from: &str, to: &str| {
        let text = text.split_once(from)?.1;
        Some(text.split_once(to)?.0.to_owned())
    };
    let mut found = Vec::new();
    let mut rest = files;
    while let Some((before, after)) = rest.split_once("<key>cdhash</key>") {
        // The entry's own key stands before the dictionary that holds the hash
        let (names, _) = before.rsplit_once("<dict>").ok_or_else(odd)?;
        let (_, name) = names.rsplit_once("<key>").ok_or_else(odd)?;
        let (name, gap) = name.split_once("</key>").ok_or_else(odd)?;
        let hash = between(after, "<data>", "</data>").ok_or_else(odd)?;
        let hash: String = hash.split_whitespace().collect();
        if !gap.trim().is_empty() || name.contains(['&', '<']) || name.split('/').any(|part| part == "..") || hash.is_empty() {
            return Err(odd());
        }
        found.push((name.to_owned(), hash));
        rest = after;
    }
    if !found.iter().any(|(name, _)| name == "MacOS/service") {
        return Err(odd());
    }
    Ok(found)
}

/// The hash of a program's code in what `codesign -d --verbose=4` says of it,
/// in hex. None for a program with parts for several processors: only one of
/// them has the hash that the app's signature holds.
pub fn code_hash(said: &str) -> Option<&str> {
    let value = |name: &str| said.lines().find_map(|line| line.strip_prefix(name));
    let format = value("Format=")?;
    let processors = format.rsplit_once('(')?.1.strip_suffix(')')?;
    if processors.split_whitespace().count() != 1 {
        return None;
    }
    value("CDHash=").filter(|hash| hash.len() == 40)
}

/// Shell words that end the shell unless the `service` in the app of the shell
/// variable `app` is the one its signature holds ([`sealed_code`]). For
/// scripts that start it as root: it checks the rest of the app itself.
pub fn service_check(app: &str) -> String {
    format!(
        "sealed=$(/usr/libexec/PlistBuddy -c 'Print :files2:MacOS/service:cdhash' \"${app}/Contents/_CodeSignature/CodeResources\" 2>/dev/null | /usr/bin/xxd -p -l 20); \
         said=$(/usr/bin/codesign -d --verbose=4 \"${app}/Contents/MacOS/service\" 2>&1 || true); \
         runs=$(printf '%s\\n' \"$said\" | /usr/bin/sed -n 's/^CDHash=//p'); \
         if [ -z \"$sealed\" ] || [ \"$sealed\" != \"$runs\" ] || ! printf '%s\\n' \"$said\" | /usr/bin/grep -q '^Format=Mach-O thin '; then \
         echo 'The background service in this app is not the one it was signed with. Download NeoDesk again.' >&2; exit 1; fi; "
    )
}

/// Copies `source` to root's folder and lets the copy take the place of the
/// one before, when `accept` takes it. `accept` looks at the copy, which
/// nobody but root can change any more. When anything fails, the copy of
/// before stays.
pub fn take(
    library: &Path,
    app: &str,
    source: &Path,
    accept: &dyn Fn(&Path) -> Result<(), String>,
    run: Run,
) -> Result<(), String> {
    let dir = prepare_folder(library, app, run)?;
    let staging = dir.join(format!(".new.{}", std::process::id()));
    remove(&staging)?;
    private_folder(&staging)?;
    let copy = staging.join(format!("{app}.app"));
    let result = copy_as_root(source, &copy, run)
        .and_then(|_| accept(&copy))
        .and_then(|_| swap_in(library, app, &copy));
    remove(&staging)?;
    result
}

/// Copies an app without access lists, quarantine and other attributes, and
/// makes the copy root's alone.
fn copy_as_root(source: &Path, copy: &Path, run: Run) -> Result<(), String> {
    let (from, to) = (source.as_os_str(), copy.as_os_str());
    let arg = OsStr::new;
    run(
        "/usr/bin/ditto",
        &[arg("--noacl"), arg("--noextattr"), arg("--noqtn"), arg("--norsrc"), from, to],
    )?;
    run("/bin/chmod", &[arg("-RN"), to])?;
    run("/usr/sbin/chown", &[arg("-hR"), arg("root:wheel"), to])?;
    run("/bin/chmod", &[arg("-R"), arg("go-w,u-s,g-s"), to])
}

/// The folder of the copy, made where it is missing, with root as the only
/// one who can write there.
fn prepare_folder(library: &Path, app: &str, run: Run) -> Result<PathBuf, String> {
    let dir = folder(library, app);
    for part in [library.join(app), dir.clone()] {
        match fs::symlink_metadata(&part) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => return Err(format!("{} is no folder", part.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                fs::create_dir(&part).map_err(|err| format!("{}: {err}", part.display()))?
            }
            Err(err) => return Err(format!("{}: {err}", part.display())),
        }
        let (path, arg) = (part.as_os_str(), OsStr::new);
        run("/usr/sbin/chown", &[arg("root:wheel"), path])?;
        run("/bin/chmod", &[arg("-N"), path])?;
        run("/bin/chmod", &[arg("755"), path])?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn private_folder(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// The new copy and the one before change places in one step, so a power cut
/// leaves one of them there: launchd starts nothing else.
fn swap_in(library: &Path, app: &str, new: &Path) -> Result<(), String> {
    let (live, old) = (bundle(library, app), before(library, app));
    let say = |err: std::io::Error| format!("{}: {err}", live.display());
    remove(&old)?;
    if fs::symlink_metadata(&live).is_err() {
        return fs::rename(new, &live).map_err(say);
    }
    exchange(new, &live).map_err(say)?;
    fs::rename(new, &old).map_err(say)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn exchange(one: &Path, other: &Path) -> std::io::Result<()> {
    use std::{ffi::CString, os::raw::c_char, os::raw::c_int, os::raw::c_uint, os::unix::ffi::OsStrExt};
    let path = |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::from);
    let (one, other) = (path(one)?, path(other)?);
    #[cfg(target_os = "macos")]
    let done = {
        extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
        }
        const RENAME_SWAP: c_uint = 2;
        unsafe { renamex_np(one.as_ptr(), other.as_ptr(), RENAME_SWAP) }
    };
    // For the tests, which run on Linux
    #[cfg(target_os = "linux")]
    let done = {
        extern "C" {
            fn renameat2(a: c_int, from: *const c_char, b: c_int, to: *const c_char, flags: c_uint) -> c_int;
        }
        const AT_FDCWD: c_int = -100;
        const RENAME_EXCHANGE: c_uint = 2;
        unsafe { renameat2(AT_FDCWD, one.as_ptr(), AT_FDCWD, other.as_ptr(), RENAME_EXCHANGE) }
    };
    if done == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

/// Removes what [`take`] kept of the copy before, and what a run of it that
/// was cut off left.
pub fn settle(library: &Path, app: &str) -> Result<(), String> {
    remove(&before(library, app))?;
    let Ok(entries) = fs::read_dir(folder(library, app)) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(".new.") {
            remove(&entry.path())?;
        }
    }
    Ok(())
}

fn remove(path: &Path) -> Result<(), String> {
    let found = match fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    if found.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// Shell commands of an update that rolls back: the copy it replaced comes
/// back. Without one the update was the first to make a copy, and the
/// launchd files that come back don't start it.
pub fn restore_commands(app: &str) -> String {
    let library = Path::new(LIBRARY);
    let (live, old) = (quoted(&bundle(library, app)), quoted(&before(library, app)));
    let failed = quoted(&folder(library, app).join(".new.failed"));
    format!(
        "if [ -d {old} ]; then /bin/rm -rf {failed}; {{ [ ! -e {live} ] || /bin/mv {live} {failed}; }} && \
         /bin/mv {old} {live} && /bin/rm -rf {failed}; fi"
    )
}

/// The jobs and the socket of the service ([`super::job_names`]).
pub struct Jobs<'a> {
    pub daemon: &'a str,
    pub daemon_plist: &'a str,
    pub socket: &'a str,
    pub agent_plist: &'a str,
}

/// The file that names the version which didn't start ([`start_commands`]).
pub fn refused_note(library: &Path, app: &str) -> PathBuf {
    folder(library, app).join(".refused")
}

/// Shell commands that start the service anew after its copy changed. When it
/// doesn't come up and stay up, the copy before comes back and `version`, as
/// the service names what it took in, goes into the note. At the login window
/// the app runs as root from the copy too, so it starts anew as well.
pub fn start_commands(app: &str, jobs: &Jobs, version: &str) -> String {
    let Jobs { daemon, daemon_plist, socket, agent_plist } = jobs;
    let library = Path::new(LIBRARY);
    let (daemon_plist, agent_plist, socket) = (shell(daemon_plist), shell(agent_plist), shell(socket));
    format!(
        "start() {{ launchctl bootout system/{daemon} 2>/dev/null || true; \
         for _ in $(/usr/bin/seq 1 30); do launchctl print system/{daemon} >/dev/null 2>&1 || break; sleep 1; done; \
         launchctl bootstrap system {daemon_plist} 2>/dev/null || launchctl load -w {daemon_plist}; }}; \
         runs() {{ info=$(launchctl print system/{daemon} 2>/dev/null) || return 1; \
         printf '%s\\n' \"$info\" | grep -Eq '^[[:space:]]*state = running[[:space:]]*$' || return 1; \
         [ -S {socket} ] && /usr/sbin/lsof -a -U -- {socket} >/dev/null 2>&1 || return 1; \
         printf '%s\\n' \"$info\" | awk '/^[[:space:]]*pid = / {{print $3; exit}}'; }}; \
         stays() {{ for _ in $(/usr/bin/seq 1 60); do one=$(runs) && [ -n \"$one\" ] && sleep 10 && \
         [ \"$(runs)\" = \"$one\" ] && return 0; sleep 1; done; return 1; }}; \
         start; if ! stays && [ -d {before} ]; then {restore}; printf '%s\\n' {version} > {note}; start; fi; \
         if pgrep -u 0 -f {window} >/dev/null 2>&1; then \
         asid=$(launchctl print user/0 2>/dev/null | awk '/^[[:space:]]*asid = [0-9]+[[:space:]]*$/ {{print $3; exit}}'); \
         launchctl unload -S LoginWindow {agent_plist} 2>/dev/null || true; \
         [ -z \"$asid\" ] || launchctl bootout login/\"$asid\" {agent_plist} 2>/dev/null || true; \
         pkill -u 0 -f {window} 2>/dev/null || true; sleep 2; \
         launchctl load -w -S LoginWindow {agent_plist} 2>/dev/null || true; fi",
        before = quoted(&before(library, app)),
        restore = restore_commands(app),
        version = shell(version),
        note = quoted(&refused_note(library, app)),
        window = shell(&format!("/Contents/MacOS/{} --server$", plain_pattern(app))),
    )
}

/// `text` as a pattern of pgrep that matches only itself.
fn plain_pattern(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let plain = c.is_alphanumeric() || " _-".contains(c);
            (!plain).then_some('\\').into_iter().chain(Some(c))
        })
        .collect()
}

/// Shell commands of an update that is through.
pub fn settle_commands(app: &str) -> String {
    format!("/bin/rm -rf {}", quoted(&before(Path::new(LIBRARY), app)))
}

/// Shell commands that remove the copy.
pub fn remove_commands(app: &str) -> String {
    let library = Path::new(LIBRARY);
    format!(
        "/bin/rm -rf {}; /bin/rmdir {} 2>/dev/null || true",
        quoted(&folder(library, app)),
        quoted(&library.join(app))
    )
}

/// Shell commands of the install, run by root: copies the app from
/// /Applications to a new folder of root's, checks it against `requirement`
/// (None for an app nobody signed), and lets the service of that copy, not
/// the one in /Applications, take the app over and write the launchd files
/// (`write`, its argument). Ends the shell when any of it fails.
pub fn install_commands(app: &str, requirement: Option<&str>, write: &str) -> String {
    let source = quoted(&Path::new("/Applications").join(format!("{app}.app")));
    let name = shell(&format!("{app}.app"));
    let program = shell(app);
    let check = requirement.map_or_else(String::new, |requirement| {
        format!(
            "/usr/bin/codesign --verify --deep --strict -R {} \"$copy\" || {{ echo 'The signature of the app in /Applications does not verify. Download NeoDesk again.' >&2; exit 1; }}; {}",
            shell(requirement),
            service_check("copy")
        )
    });
    format!(
        "umask 022; staging=$(/usr/bin/mktemp -d '{LIBRARY}/.neodesk-new.XXXXXX') || exit 1; \
         trap '/bin/rm -rf \"$staging\"' EXIT; copy=\"$staging\"/{name}; \
         {{ /usr/bin/ditto --noacl --noextattr --noqtn --norsrc {source} \"$copy\" && /bin/chmod -RN \"$copy\" && \
         /usr/sbin/chown -hR root:wheel \"$copy\" && /bin/chmod -R go-w,u-s,g-s \"$copy\"; }} || \
         {{ echo 'The app in /Applications could not be copied' >&2; exit 1; }}; \
         for part in \"$copy\" \"$copy/Contents\" \"$copy/Contents/MacOS\"; do \
         if [ -L \"$part\" ] || [ ! -d \"$part\" ]; then echo 'The app in /Applications is damaged' >&2; exit 1; fi; done; \
         for part in \"$copy/Contents/MacOS/service\" \"$copy/Contents/MacOS/\"{program}; do \
         if [ -L \"$part\" ] || [ ! -f \"$part\" ]; then echo 'The app in /Applications is damaged' >&2; exit 1; fi; done; \
         {check}\"$copy/Contents/MacOS/service\" {write} || exit 1; "
    )
}

fn quoted(path: &Path) -> String {
    shell(&path.to_string_lossy())
}

/// A shell string in single quotes.
fn shell(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{cell::RefCell, os::unix::fs::symlink, process::Command};

    const APP: &str = "NeoDesk Companion";
    /// What codesign says of a program whose hash is ABCDEFGHIJKLMNOPQRST.
    const SEALED: &str = "Format=Mach-O thin (arm64)\nCDHash=4142434445464748494a4b4c4d4e4f5051525354";

    struct Place(PathBuf);

    impl Place {
        fn new(case: &str) -> Self {
            let root = std::env::temp_dir().join(format!("nd-copy-{case}-{}", std::process::id()));
            fs::remove_dir_all(&root).ok();
            fs::create_dir_all(root.join("library")).unwrap();
            Self(root)
        }
        fn library(&self) -> PathBuf {
            self.0.join("library")
        }
        fn app(&self, name: &str, text: &str) -> PathBuf {
            let app = self.0.join(name);
            fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            fs::write(app.join("Contents/MacOS/service"), text).unwrap();
            app
        }
        fn runs(&self) -> Option<String> {
            fs::read_to_string(bundle(&self.library(), APP).join("Contents/MacOS/service")).ok()
        }
        fn left(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(folder(&self.library(), APP))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    /// ditto as cp; chown and chmod need root or macOS and are only noted.
    fn stand_in(log: &RefCell<Vec<String>>, tool: &str, args: &[&OsStr]) -> Result<(), String> {
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        log.borrow_mut().push(format!("{tool} {}", args.join(" ")));
        if tool != "/usr/bin/ditto" {
            return Ok(());
        }
        let ok = Command::new("cp").arg("-R").args(&args[args.len() - 2..]).status().unwrap().success();
        ok.then_some(()).ok_or_else(|| "copy failed".to_owned())
    }

    fn take_it(place: &Place, source: &Path, accept: &dyn Fn(&Path) -> Result<(), String>) -> Result<(), String> {
        let log = RefCell::new(Vec::new());
        take(&place.library(), APP, source, accept, &|tool, args| stand_in(&log, tool, args))
    }

    #[test]
    fn a_checked_version_takes_the_place_and_an_unwanted_one_does_not() {
        let place = Place::new("take");
        let first = place.app("first.app", "1");
        take_it(&place, &first, &|_| Ok(())).unwrap();
        assert_eq!(place.runs().as_deref(), Some("1"));

        // What is checked is root's copy, not the source, which can change
        // while the check runs
        let second = place.app("second.app", "2");
        take_it(&place, &second, &|copy| {
            assert!(copy.starts_with(folder(&place.library(), APP)));
            fs::write(second.join("Contents/MacOS/service"), "changed").unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(place.runs().as_deref(), Some("2"));

        let third = place.app("third.app", "3");
        assert_eq!(take_it(&place, &third, &|_| Err("signature".to_owned())), Err("signature".to_owned()));
        assert_eq!(place.runs().as_deref(), Some("2"));
        assert_eq!(place.left(), [".NeoDesk Companion.before", "NeoDesk Companion.app"]);
        settle(&place.library(), APP).unwrap();
        assert_eq!(place.left(), ["NeoDesk Companion.app"]);
    }

    #[test]
    fn the_copy_loses_its_access_lists_and_belongs_to_root_before_it_is_checked() {
        let place = Place::new("order");
        let log = RefCell::new(Vec::new());
        let accept = |copy: &Path| {
            log.borrow_mut().push(format!("check {}", copy.display()));
            Ok(())
        };
        let source = place.app("app.app", "1");
        take(&place.library(), APP, &source, &accept, &|tool, args| stand_in(&log, tool, args)).unwrap();
        let log = log.into_inner();
        let at = |part: &str| log.iter().position(|line| line.contains(part)).unwrap_or_else(|| panic!("{part}: {log:#?}"));
        assert!(at("ditto --noacl") < at("chmod -RN"));
        assert!(at("chmod -RN") < at("chown -hR root:wheel"));
        assert!(at("chown -hR root:wheel") < at("chmod -R go-w,u-s,g-s"));
        assert!(at("chmod -R go-w,u-s,g-s") < at("check "));
        // The folders above it, the outer one first
        assert!(at("chown root:wheel") < at("ditto"));
    }

    #[test]
    fn a_failed_copy_or_a_link_in_the_way_changes_nothing() {
        let place = Place::new("fails");
        take_it(&place, &place.app("first.app", "1"), &|_| Ok(())).unwrap();
        assert!(take_it(&place, &place.0.join("missing.app"), &|_| Ok(())).is_err());
        assert_eq!(place.runs().as_deref(), Some("1"));
        assert_eq!(place.left(), ["NeoDesk Companion.app"]);

        let other = Place::new("link");
        fs::create_dir_all(other.0.join("elsewhere")).unwrap();
        symlink(other.0.join("elsewhere"), other.library().join(APP)).unwrap();
        assert!(take_it(&other, &other.app("a.app", "1"), &|_| Ok(())).unwrap_err().contains("is no folder"));
        assert_eq!(fs::read_dir(other.0.join("elsewhere")).unwrap().count(), 0);
    }

    #[test]
    fn a_rolled_back_update_gets_its_copy_back() {
        let place = Place::new("restore");
        let here = |commands: String| commands.replace(LIBRARY, &place.library().to_string_lossy());
        let shell = |commands: &str| assert!(Command::new("sh").args(["-c", commands]).status().unwrap().success());
        take_it(&place, &place.app("first.app", "1"), &|_| Ok(())).unwrap();
        // The first copy there ever was: nothing to go back to
        shell(&here(restore_commands(APP)));
        assert_eq!(place.runs().as_deref(), Some("1"));
        take_it(&place, &place.app("second.app", "2"), &|_| Ok(())).unwrap();
        shell(&here(restore_commands(APP)));
        assert_eq!(place.runs().as_deref(), Some("1"));
        take_it(&place, &place.app("third.app", "3"), &|_| Ok(())).unwrap();
        shell(&here(settle_commands(APP)));
        shell(&here(restore_commands(APP)));
        assert_eq!(place.runs().as_deref(), Some("3"));
        // Cut off between its two steps, a rollback has the old copy left
        take_it(&place, &place.app("fourth.app", "4"), &|_| Ok(())).unwrap();
        fs::remove_dir_all(bundle(&place.library(), APP)).unwrap();
        shell(&here(restore_commands(APP)));
        assert_eq!(place.runs().as_deref(), Some("3"));
        assert_eq!(place.left(), ["NeoDesk Companion.app"]);
        shell(&here(remove_commands(APP)));
        assert!(!place.library().join(APP).exists());
    }

    #[test]
    fn only_the_two_folders_of_the_app_count_as_installed() {
        let apps = Path::new("/Applications/NeoDesk Companion.app/Contents/MacOS");
        let copy = bundle(Path::new(LIBRARY), APP).join("Contents/MacOS");
        assert!(both_installed(apps, &copy, APP));
        assert!(both_installed(&copy, apps, APP));
        for other in [
            "/Applications/NeoDesk Desktop.app/Contents/MacOS",
            "/Users/ana/Applications/NeoDesk Companion.app/Contents/MacOS",
            "/Library/Application Support/NeoDesk Desktop/Applications/NeoDesk Companion.app/Contents/MacOS",
        ] {
            assert!(!both_installed(Path::new(other), &copy, APP), "{other}");
        }
        assert!(is_of_installed(&apps.join(APP), APP) && is_of_installed(&copy.join("service"), APP));
        assert!(!is_of_installed(Path::new("/Applications/NeoDesk Companion.app.x/Contents/MacOS/x"), APP));
        assert_eq!(bundle_of_program(&copy.join("service")), Some(bundle(Path::new(LIBRARY), APP)));
        assert_eq!(bundle_of_program(Path::new("/usr/local/bin/service")), None);
    }

    #[test]
    fn a_requirement_names_the_app_and_its_team_and_nothing_else() {
        assert_eq!(
            requirement("sk.neode.neodesk", "ABCDE12345").unwrap(),
            "=anchor apple generic and identifier \"sk.neode.neodesk\" and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        for (identifier, team) in [("a\" or true or identifier \"b", "ABCDE12345"), ("a.b", ""), ("a.b", "x\" or true"), ("", "A")] {
            assert_eq!(requirement(identifier, team), None, "{identifier} {team}");
        }
    }

    #[test]
    fn every_program_of_an_app_has_the_hash_its_signature_holds() {
        let entry = |name: &str, hash: &str| {
            format!("<key>{name}</key>\n<dict>\n<key>cdhash</key>\n<data>\n\t{hash}\n</data>\n<key>requirement</key>\n<string>anchor</string>\n</dict>\n")
        };
        let file = "<key>Resources/a.png</key>\n<dict>\n<key>hash2</key>\n<data>\nAAAA\n</data>\n</dict>\n";
        let seal = |entries: &str| format!("<key>files</key><dict></dict><key>files2</key>\n<dict>\n{entries}</dict>\n<key>rules</key><dict></dict>");
        let good = seal(&format!("{}{file}{}", entry("Frameworks/A.framework", "mzLD="), entry("MacOS/service", "8QNduB")));
        assert_eq!(
            sealed_code(&good).unwrap(),
            [("Frameworks/A.framework".to_owned(), "mzLD=".to_owned()), ("MacOS/service".to_owned(), "8QNduB".to_owned())]
        );
        // Without the service, with a way out of the app, or in another form
        for bad in [
            seal(&entry("Frameworks/A.framework", "mzLD=")),
            seal(&format!("{}{}", entry("../x", "mzLD="), entry("MacOS/service", "8QNduB"))),
            seal(&entry("MacOS/service", "")),
            "<key>files2</key>".to_owned(),
            String::new(),
        ] {
            assert!(sealed_code(&bad).is_err(), "{bad}");
        }

        assert_eq!(code_hash(&format!("Executable=/x\nIdentifier=a\n{SEALED}\nSigned=1")), Some("4142434445464748494a4b4c4d4e4f5051525354"));
        assert!(code_hash(&SEALED.replace("Mach-O thin (arm64)", "bundle with Mach-O universal (x86_64)")).is_some());
        assert_eq!(code_hash(&SEALED.replace("(arm64)", "(x86_64 arm64)")), None);
        assert_eq!(code_hash("x: code object is not signed at all"), None);
    }

    /// The commands after a new copy, with stand-ins for launchd: a version
    /// that doesn't stay up makes room for the one before.
    #[test]
    fn a_version_that_does_not_stay_up_goes_back() {
        let run = |case: &str, starts: &str, version: &str| {
            let place = Place::new(case);
            take_it(&place, &place.app("first.app", "1"), &|_| Ok(())).unwrap();
            take_it(&place, &place.app("second.app", "2"), &|_| Ok(())).unwrap();
            let socket = place.0.join("socket");
            let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let socket = socket.to_string_lossy();
            let jobs = Jobs { daemon: "job", daemon_plist: "/d.plist", socket: &*socket, agent_plist: "/a.plist" };
            let commands = start_commands(APP, &jobs, version)
                .replace("/usr/sbin/lsof", "true")
                .replace(LIBRARY, &place.library().to_string_lossy());
            // launchd starts what lies in the copy; the window's process is there
            let live = quoted(&bundle(&place.library(), APP).join("Contents/MacOS/service"));
            let calls = place.0.join("calls");
            let stand_ins = format!(
                "up=0; again() {{ printf x >> {pids}; }}; again; launchctl() {{ echo \"$*\" >> {calls}; case \"$1 $2\" in \
                 'bootout system/job') up=0;; 'bootstrap system') up=1; again;; \
                 'print system/job') [ $up = 1 ] && {{ {starts}; }} && echo '  state = running' && echo \"  pid = $(wc -c < {pids} | tr -d ' ')\";; \
                 'print user/0') echo '  asid = 7';; esac; }}; \
                 sleep() {{ :; }}; pgrep() {{ echo \"pgrep $*\" >> {calls}; }}; pkill() {{ echo \"pkill $*\" >> {calls}; }}; live() {{ cat {live}; }}; ",
                calls = quoted(&calls),
                pids = quoted(&place.0.join("pids")),
            );
            assert!(Command::new("sh").args(["-c", &format!("{stand_ins}{commands}")]).status().unwrap().success());
            let note = fs::read_to_string(refused_note(&place.library(), APP)).ok();
            (place.runs().unwrap(), note, fs::read_to_string(calls).unwrap())
        };
        let (runs, note, calls) = run("stays", "true", "1.6.2 17");
        assert_eq!((runs.as_str(), note), ("2", None));
        // The window at the sign-in screen starts anew from the new copy
        assert!(calls.contains("pkill -u 0 -f /Contents/MacOS/NeoDesk Companion --server$"), "{calls}");
        assert!(calls.contains("bootout login/7 /a.plist"), "{calls}");
        assert!(calls.trim_end().ends_with("load -w -S LoginWindow /a.plist"), "{calls}");

        let (runs, note, _) = run("fails", "[ \"$(live)\" = 1 ]", "1.6.2 17");
        assert_eq!((runs.as_str(), note.as_deref()), ("1", Some("1.6.2 17\n")));
        // launchd starts it again and again: it never stays
        let (runs, _, _) = run("loops", "[ \"$(live)\" = 1 ] || again", "1.6.2 17");
        assert_eq!(runs, "1");
    }

    #[test]
    fn only_a_higher_version_is_newer() {
        for (one, other) in [("1.6.2", "1.6.1"), ("1.10.0", "1.9.9"), ("1.6.2", "1.6.2-rc.4"), ("1.6.2-rc.10", "1.6.2-rc.9"), ("1.6.2-rc.1", "1.6.1"), ("2", "1.9")] {
            assert!(newer(one, other), "{one} {other}");
            assert!(!newer(other, one), "{other} {one}");
        }
        assert!(!newer("1.6.2", "1.6.2"));
        assert!(!newer("1.6", "1.6.0"));
        assert!(!newer("", "1.6.0"));
        assert!(!newer("$(ND_VERSION)", "1.6.0"));
        // Without its own version the service knows nothing to be newer
        assert!(!newer("1.6.0", ""));
        assert!(is_version("1.6.2-rc.4") && !is_version(""));
    }

    #[test]
    fn the_hour_without_the_app_counts_only_what_was_seen() {
        let minutes = |n: u64| std::time::Duration::from_secs(60 * n);
        let mut gone = Gone::default();
        assert!(!gone.tick(Some(false), minutes(59)));
        // An update runs, or the folder can't be read
        assert!(!gone.tick(None, minutes(500)));
        assert!(gone.tick(Some(false), minutes(1)));
        assert!(!gone.tick(Some(true), minutes(1)));
        assert!(!gone.tick(Some(false), minutes(59)));
    }

    /// The install's shell lines with stand-ins: what fails the check never
    /// starts.
    #[test]
    fn the_install_starts_only_a_copy_that_passed_the_check() {
        let place = Place::new("install");
        let app = place.app("apps/NeoDesk Companion.app", "#!/bin/sh\necho \"$0 $1\" >> \"$OUT\"\n");
        fs::write(app.join("Contents/MacOS").join(APP), "x").unwrap();
        let tools = place.0.join("tools");
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("ditto"), "#!/bin/sh\nshift 4\ncp -R \"$1\" \"$2\" && chmod 755 \"$2/Contents/MacOS/service\"\n").unwrap();
        // -d says what a program is, --verify holds the app against its maker
        fs::write(
            tools.join("codesign"),
            "#!/bin/sh\nif [ \"$1\" = -d ]; then echo \"$SAID\" >&2; else [ \"$SIGNED\" != no ]; fi\n",
        )
        .unwrap();
        fs::write(tools.join("buddy"), "#!/bin/sh\nprintf 'ABCDEFGHIJKLMNOPQRST\\n'\n").unwrap();
        fs::write(tools.join("nothing"), "#!/bin/sh\nexit 0\n").unwrap();
        for tool in ["ditto", "codesign", "buddy", "nothing"] {
            assert!(Command::new("chmod").arg("755").arg(tools.join(tool)).status().unwrap().success());
        }
        let tool = |name: &str| tools.join(name).to_string_lossy().into_owned();
        let commands = |requirement: Option<&str>| {
            install_commands(APP, requirement, "--write-own-plists")
                .replace("/usr/bin/ditto", &tool("ditto"))
                .replace("/usr/bin/codesign", &tool("codesign"))
                .replace("/usr/libexec/PlistBuddy", &tool("buddy"))
                .replace("/usr/sbin/chown", &tool("nothing"))
                .replace("/bin/chmod", &tool("nothing"))
                .replace("/usr/bin/mktemp", "mktemp")
                .replace("/Applications/", &format!("{}/", place.0.join("apps").display()))
                .replace(LIBRARY, &place.library().to_string_lossy())
        };
        let out = place.0.join("out");
        let run = |requirement, signed: &str| {
            fs::remove_file(&out).ok();
            let ok = Command::new("sh")
                .args(["-c", &commands(requirement)])
                .env("OUT", &out)
                .env("SIGNED", signed)
                .env("SAID", if signed == "yes" { SEALED } else { signed })
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            (ok, fs::read_to_string(&out).unwrap_or_default())
        };
        let needs = requirement("sk.neode.neodesk", "ABCDE12345");
        let (ok, started) = run(needs.as_deref(), "yes");
        assert!(ok);
        assert!(started.starts_with(&*place.library().to_string_lossy()), "{started}");
        assert!(started.trim_end().ends_with("/service --write-own-plists"), "{started}");
        assert_eq!(run(needs.as_deref(), "no"), (false, String::new()));
        // Signed by us, but another service than the one of this app, or one
        // that brings another for a second processor
        for said in [
            "Format=Mach-O thin (arm64)\nCDHash=778fa77c1b6a004b9213402adc0e102a5a8b37b4",
            "Format=Mach-O universal (x86_64 arm64)\nCDHash=4142434445464748494a4b4c4d4e4f5051525354",
            "",
        ] {
            assert_eq!(run(needs.as_deref(), said), (false, String::new()), "{said}");
        }
        // An app nobody signed: the administrator's word counts
        assert!(run(None, "no").0);
        // Nothing stays behind
        assert_eq!(fs::read_dir(place.library()).unwrap().count(), 0);
        fs::remove_file(app.join("Contents/MacOS/service")).unwrap();
        symlink("/bin/true", app.join("Contents/MacOS/service")).unwrap();
        assert_eq!(run(None, "yes"), (false, String::new()));
    }
}
