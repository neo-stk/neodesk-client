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
    let installed = |dir: &Path| {
        [Path::new("/Applications").join(format!("{app}.app")), bundle(Path::new(LIBRARY), app)]
            .iter()
            .any(|bundle| bundle.join("Contents/MacOS") == dir)
    };
    installed(one) && installed(other)
}

/// Whether a launchd plist starts the copy.
pub fn starts_copy(plist: &str, app: &str) -> bool {
    plist.contains(&format!("{}/Contents/MacOS/", bundle(Path::new(LIBRARY), app).display()))
}

/// Whether version `one` is above `other`: 1.6.2 is above 1.6.2-rc.10, and
/// that above 1.6.2-rc.9. A text without a number is no version and above
/// nothing.
pub fn newer(one: &str, other: &str) -> bool {
    match (version(one), version(other)) {
        (Some(one), Some(other)) => one > other,
        (one, _) => one.is_some(),
    }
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

fn swap_in(library: &Path, app: &str, new: &Path) -> Result<(), String> {
    let (live, old) = (bundle(library, app), before(library, app));
    let say = |err: std::io::Error| format!("{}: {err}", live.display());
    remove(&old)?;
    let replaces = fs::symlink_metadata(&live).is_ok();
    if replaces {
        fs::rename(&live, &old).map_err(say)?;
    }
    fs::rename(new, &live).map_err(|err| {
        if replaces {
            fs::rename(&old, &live).ok();
        }
        say(err)
    })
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
    format!("if [ -d {old} ]; then /bin/rm -rf {live} && /bin/mv {old} {live}; fi")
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
            "/usr/bin/codesign --verify --deep --strict -R {} \"$copy\" || {{ echo 'The signature of the app in /Applications does not verify. Download NeoDesk again.' >&2; exit 1; }}; ",
            shell(requirement)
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
    fn only_a_higher_version_is_newer() {
        for (one, other) in [("1.6.2", "1.6.1"), ("1.10.0", "1.9.9"), ("1.6.2", "1.6.2-rc.4"), ("1.6.2-rc.10", "1.6.2-rc.9"), ("1.6.2-rc.1", "1.6.1"), ("2", "1.9")] {
            assert!(newer(one, other), "{one} {other}");
            assert!(!newer(other, one), "{other} {one}");
        }
        assert!(!newer("1.6.2", "1.6.2"));
        assert!(!newer("1.6", "1.6.0"));
        assert!(!newer("", "1.6.0"));
        assert!(!newer("$(ND_VERSION)", "1.6.0"));
        assert!(newer("1.6.0", ""));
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
        fs::write(tools.join("codesign"), "#!/bin/sh\n[ \"$SIGNED\" = yes ]\n").unwrap();
        fs::write(tools.join("nothing"), "#!/bin/sh\nexit 0\n").unwrap();
        for tool in ["ditto", "codesign", "nothing"] {
            assert!(Command::new("chmod").arg("755").arg(tools.join(tool)).status().unwrap().success());
        }
        let tool = |name: &str| tools.join(name).to_string_lossy().into_owned();
        let commands = |requirement: Option<&str>| {
            install_commands(APP, requirement, "--write-own-plists")
                .replace("/usr/bin/ditto", &tool("ditto"))
                .replace("/usr/bin/codesign", &tool("codesign"))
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
        // An app nobody signed: the administrator's word counts
        assert!(run(None, "no").0);
        // Nothing stays behind
        assert_eq!(fs::read_dir(place.library()).unwrap().count(), 0);
        fs::remove_file(app.join("Contents/MacOS/service")).unwrap();
        symlink("/bin/true", app.join("Contents/MacOS/service")).unwrap();
        assert_eq!(run(None, "yes"), (false, String::new()));
    }
}
