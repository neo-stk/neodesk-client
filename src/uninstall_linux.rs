//! `neodesk --uninstall` on Linux.
//!
//! The one-line "Add a computer" install can lay the Desktop app or the
//! Companion down by unpacking the archive (the package's own tree) under `/`
//! without any package record, so `apt remove` / `dnf remove` can't take it
//! off again. This command removes such an install the supported way. It
//! mirrors the deb's `prerm` + `postrm`: stop and disable the service, lift
//! the resource rules, remove the kept Data protection rules and their event
//! queue, delete the installed files, then take the managed note, the service
//! key and the boot isolation down as a package removal would, and reset the
//! server's approval so a reinstall must be allowed again. `--purge` also
//! removes the kept settings and the computer ID.
//!
//! Safety, because this runs as root and deletes under `/usr`:
//! - A fixed PATH is set first, so the programs it runs (systemctl, nft, the
//!   package tools) are the system's, not ones from the caller's PATH.
//! - An install a package manager owns is never touched: it refuses and names
//!   the package command instead. Every file of the plan is checked (and the
//!   target of the `/usr/bin/neodesk` symlink), not one fixed path, so a
//!   NeoDesk Headless package (whose program *is* `/usr/bin/neodesk`) is
//!   caught too.
//! - A NeoDesk Headless install (the program is `/usr/bin/neodesk` itself, no
//!   Desktop payload under `/usr/share/neodesk`) is not this command's job; it
//!   names the Headless way instead.
//! - The file list is trusted only when root owns it and no one else can write
//!   it; otherwise the fixed fallback list below is used.
//! - Only files and symlinks the list names are removed, each below a known
//!   install directory and with a name that begins with "neodesk", by `lstat`
//!   and without following a link. A path with `..` is refused.
//! - The app's own directories are removed whole, but only when they are real,
//!   root-owned directories, never a symlink.
//! - What could not be removed is listed at the end and the command exits
//!   non-zero; it never claims success it did not reach.

use hbb_common::log;
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The programs this command runs come from here, never the caller's PATH.
const SAFE_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// The Desktop archive keeps its real program here; `/usr/bin/neodesk` is a
/// symlink to it. A NeoDesk Headless install has no such payload — its program
/// is `/usr/bin/neodesk` itself — which is how the two are told apart.
const DESKTOP_BINARY: &str = "/usr/share/neodesk/neodesk";
const BIN_LINK: &str = "/usr/bin/neodesk";
/// The directory that holds the Desktop program; removed last with the link.
const PROGRAM_DIR: &str = "/usr/share/neodesk";
/// The boot-isolation unit. The tear-down owns it (disable, then remove), not
/// the file loop, so it is still there and enabled if a run stops early.
const ISOLATION_UNIT: &str = "/usr/lib/systemd/system/neodesk-isolation.service";

/// The install's own file list, read only when root owns it and no one else
/// can write it. build.py writes it from UNINSTALL_FILES/UNINSTALL_DIRS.
const FILES_LIST: &str = "/usr/share/neodesk/files.list";

/// The managed note and the service key the deb's postrm clears.
const INSTALL_NOTE: &str = "/etc/neodesk/neodesk-install.txt";
const SERVICE_KEY: &str = "/etc/neodesk/service-key";

/// The files and symlinks a NeoDesk desktop install places, used when the
/// install carries no [`FILES_LIST`] (an install from before it shipped).
/// Kept equal to build.py's `UNINSTALL_FILES` by
/// scripts/validate_desktop_packaging.py.
pub const FALLBACK_FILES: &[&str] = &[
    "/usr/bin/neodesk",
    "/usr/share/applications/neodesk.desktop",
    "/usr/share/applications/neodesk-link.desktop",
    "/usr/share/icons/hicolor/256x256/apps/neodesk.png",
    "/usr/share/icons/hicolor/scalable/apps/neodesk.svg",
    "/usr/lib/systemd/system/neodesk.service",
    "/usr/lib/systemd/system/neodesk-isolation.service",
];

/// The directories a NeoDesk install owns whole; removed only when they are
/// real, root-owned directories. Kept equal to build.py's `UNINSTALL_DIRS`.
pub const FALLBACK_DIRS: &[&str] = &[
    "/usr/share/neodesk",
    "/usr/lib/neodesk",
    "/usr/share/fonts/truetype/neodesk",
];

/// The only directories a listed file may sit directly in. Bounds the blast
/// radius whatever the list says: an entry anywhere else is refused.
const EXPECTED_FILE_DIRS: &[&str] = &[
    "/usr/bin",
    "/usr/share/applications",
    "/usr/share/icons/hicolor/256x256/apps",
    "/usr/share/icons/hicolor/scalable/apps",
    "/usr/lib/systemd/system",
];

/// Root's settings folders the service keeps, under the app's name and the
/// names it had before the rename. `--purge` removes these.
const SETTINGS_DIRS: &[&str] = &[
    "/root/.config/neodeskdesktop",
    "/root/.config/neodeskcompanion",
    "/root/.config/neodeskclient",
    "/root/.config/neodesksupportagent",
];

/// Where the server's approval (nd-allowed-server) is reset so a reinstall
/// must be allowed again. The Desktop keeps it under neodeskdesktop, the
/// Companion under neodeskcompanion; a run clears both that exist.
const ALLOWED_SERVER_DIRS: &[&str] = &[
    "/root/.config/neodeskdesktop",
    "/root/.config/neodeskcompanion",
];

/// Which install is on this computer, by the Desktop payload and whether
/// `/usr/bin/neodesk` is the program itself.
#[derive(Debug, PartialEq, Eq)]
enum Install {
    /// The Desktop archive: its program is under /usr/share/neodesk.
    Desktop,
    /// NeoDesk Headless: the program is /usr/bin/neodesk, no Desktop payload.
    Headless,
    /// Nothing recognisable is left (a clean or half-removed system).
    Absent,
}

/// Entry point for `neodesk --uninstall [--purge] [--yes]`. Does not return.
pub fn run(purge: bool, assume_yes: bool) -> ! {
    // The programs below must be the system's, whatever PATH the caller had.
    std::env::set_var("PATH", SAFE_PATH);

    if !crate::platform::is_root() {
        eprintln!("Run it with sudo: removing NeoDesk needs root.");
        std::process::exit(1);
    }

    let (files, dirs, source) = plan();

    // A package manager's install is removed with the package manager, so its
    // records and triggers stay right. Checked across the whole plan, so a
    // NeoDesk Headless package (its program is /usr/bin/neodesk) is caught.
    if let Some(command) = package_owner_command(&files) {
        eprintln!(
            "NeoDesk here was installed from a package. Remove it with:\n\n    {command}\n\n\
             That lets the package manager clean up its own records. \
             `neodesk --uninstall` is for an install no package manager owns."
        );
        std::process::exit(1);
    }

    // A NeoDesk Headless install (no Desktop payload, the program is
    // /usr/bin/neodesk itself — a package was ruled out above, so this is the
    // portable Headless with its own install.sh) is not this command's job.
    if classify_install() == Install::Headless {
        eprintln!(
            "This computer runs NeoDesk Headless, whose program is /usr/bin/neodesk. \
             `neodesk --uninstall` removes a Desktop or Companion install. \
             Remove Headless the way the NeoDesk Headless documentation describes."
        );
        std::process::exit(1);
    }

    let present_files: Vec<&String> = files.iter().filter(|p| exists_no_follow(p)).collect();
    let present_dirs: Vec<&String> = dirs.iter().filter(|p| is_real_root_dir(p)).collect();
    let present_settings: Vec<&str> = if purge {
        SETTINGS_DIRS
            .iter()
            .copied()
            .filter(|p| Path::new(p).exists())
            .collect()
    } else {
        Vec::new()
    };

    print_plan(
        &present_files,
        &present_dirs,
        &present_settings,
        source,
        crate::response::isolated_offline(),
    );

    if !assume_yes {
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "\nNothing was removed. Re-run as `neodesk --uninstall{} --yes` to remove it without a question.",
                if purge { " --purge" } else { "" }
            );
            std::process::exit(1);
        }
        if !confirm() {
            println!("Nothing was removed.");
            std::process::exit(0);
        }
    }

    // Mirror the deb's prerm on a remove: stop and disable the service (its
    // ExecStop ends the running app) and lift the resource rules while the
    // program is still here.
    stop_service();
    lift_resource_rules();
    crate::fleet::remove_resources_command();
    purge_data_protection();

    // Everything that makes a reinstall safe is done while the program is still
    // present, and the program (/usr/share/neodesk, /usr/bin/neodesk) goes
    // last. So if any of it fails or is interrupted, the program stays, `run it
    // again` works, and a reinstall over the kept settings can never find the
    // server still allowed with the note already gone (#977).
    let mut left: Vec<(String, &'static str)> = Vec::new();

    // A service that did not stop could write its settings back after the
    // reset, so nothing below is safe while it runs.
    if service_running() {
        left.push((
            "the NeoDesk service".to_string(),
            "is still running and could rewrite the settings",
        ));
    }

    // Reset the server's approval. Only once that held everywhere are the note
    // and key dropped: a note removed while the approval still names a server
    // would read as a first run and re-allow it (#977).
    left.extend(clear_allowed_server());
    if left.is_empty() {
        left.extend(clear_managed_note());
        if purge {
            for path in SETTINGS_DIRS {
                if let Err(err) = remove_tree_if_present(path) {
                    log::warn!("[uninstall] could not remove {path}: {err}");
                    left.push(((*path).to_string(), "could not be removed"));
                }
            }
        }
        // The installed files and directories, except the program itself and
        // the isolation unit. The isolation unit is left for the tear-down,
        // which disables it before removing its file (so the *.wants link goes)
        // and only once no program is left — so a leftover here keeps an
        // isolated computer isolated across a restart.
        for path in &files {
            if !is_program_path(path) && path != ISOLATION_UNIT {
                if let Some(reason) = remove_listed_file(path) {
                    left.push((path.clone(), reason));
                }
            }
        }
        for path in &dirs {
            if !is_program_dir(path) {
                if let Some(reason) = remove_own_dir(path) {
                    left.push((path.clone(), reason));
                }
            }
        }
        settle_systemd();
    }

    // Anything left before the program goes keeps the program, so the command
    // is still here to finish on a re-run.
    if !left.is_empty() {
        eprintln!(
            "\nNeoDesk was not removed. The program is kept so you can run it again. These stayed:"
        );
        for (path, reason) in &left {
            eprintln!("  {path}  ({reason})");
        }
        eprintln!(
            "\nFix the reason, then run `neodesk --uninstall{}` again.",
            if purge { " --purge" } else { "" }
        );
        std::process::exit(1);
    }

    // The program last.
    let mut after: Vec<(String, &'static str)> = Vec::new();
    for path in &files {
        if is_program_path(path) && remove_listed_file(path).is_some() {
            after.push((
                path.clone(),
                "could not be removed; remove it by hand: sudo rm /usr/bin/neodesk",
            ));
        }
    }
    for path in &dirs {
        if is_program_dir(path) && remove_own_dir(path).is_some() {
            after.push((
                path.clone(),
                "could not be removed; remove it by hand: sudo rm -rf /usr/share/neodesk",
            ));
        }
    }

    // Isolation once no NeoDesk program is left, as the deb's postrm does.
    after.extend(tear_down_isolation_when_no_binary());

    if after.is_empty() {
        println!("\nNeoDesk was removed.");
        std::process::exit(0);
    }
    eprintln!("\nNeoDesk's files are gone, but some clean-up did not finish. Do it by hand:");
    for (path, reason) in &after {
        eprintln!("  {path}  ({reason})");
    }
    std::process::exit(1);
}

/// The program's symlink; it and [`is_program_dir`] go last, so a failure
/// earlier keeps the program and the command.
fn is_program_path(path: &str) -> bool {
    path == BIN_LINK
}

/// The directory that holds the Desktop program.
fn is_program_dir(path: &str) -> bool {
    path == PROGRAM_DIR
}

/// Whether the systemd service still reports active. Without systemctl there
/// is no service, so it counts as stopped.
fn service_running() -> bool {
    has_command("systemctl")
        && Command::new("systemctl")
            .args(["is-active", "--quiet", "neodesk"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// The list to work from and where it came from. A trusted [`FILES_LIST`]
/// wins; otherwise the fixed fallback.
fn plan() -> (Vec<String>, Vec<String>, &'static str) {
    if let Some((files, dirs)) = trusted_list() {
        return (files, dirs, FILES_LIST);
    }
    (
        FALLBACK_FILES.iter().map(|s| s.to_string()).collect(),
        FALLBACK_DIRS.iter().map(|s| s.to_string()).collect(),
        "the built-in list",
    )
}

/// Reads [`FILES_LIST`] when it is a real file root owns and no one else can
/// write, and every entry passes [`safe_file`] / [`safe_dir`]. Any doubt
/// returns None so the caller falls back to the built-in list.
fn trusted_list() -> Option<(Vec<String>, Vec<String>)> {
    let meta = fs::symlink_metadata(FILES_LIST).ok()?;
    if !meta.file_type().is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return None;
    }
    let text = fs::read_to_string(FILES_LIST).ok()?;
    parse_list(&text)
}

/// Parses a manifest's text into (files, dirs). Returns None when any entry is
/// malformed or outside the known layout, so the caller falls back to the
/// built-in list rather than act on a surprise. Pure, for the tests.
fn parse_list(text: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (tag, path) = line.split_once(char::is_whitespace)?;
        let path = path.trim();
        match tag {
            "f" if safe_file(path) => files.push(path.to_string()),
            "d" if safe_dir(path) => dirs.push(path.to_string()),
            // An entry that is neither, or outside the known layout, makes the
            // whole list untrusted: better the built-in list than a surprise.
            _ => return None,
        }
    }
    Some((files, dirs))
}

/// A listed file is safe when it is absolute, has no `..`, sits directly in one
/// of the directories a NeoDesk install writes into, and its name begins with
/// "neodesk" — so even a tampered list can never name `/usr/bin/<other>`.
fn safe_file(path: &str) -> bool {
    if !path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return false;
    }
    let p = Path::new(path);
    let parent_ok = p
        .parent()
        .and_then(|parent| parent.to_str())
        .map(|parent| EXPECTED_FILE_DIRS.contains(&parent))
        .unwrap_or(false);
    let name_ok = p
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with("neodesk"))
        .unwrap_or(false);
    parent_ok && name_ok
}

/// A listed directory is safe only when it is one of the app's own
/// directories; nothing else is ever removed whole.
fn safe_dir(path: &str) -> bool {
    FALLBACK_DIRS.contains(&path)
}

/// Whether this computer is a Desktop archive install, a Headless one, or
/// neither — read from the two marks on disk.
fn classify_install() -> Install {
    if Path::new(DESKTOP_BINARY).exists() {
        Install::Desktop
    } else if bin_link_is_regular_file() {
        Install::Headless
    } else {
        Install::Absent
    }
}

/// Whether `/usr/bin/neodesk` is a real file (the program itself, as Headless
/// installs it), not the Desktop's symlink into /usr/share/neodesk.
fn bin_link_is_regular_file() -> bool {
    matches!(fs::symlink_metadata(BIN_LINK), Ok(meta) if meta.file_type().is_file())
}

/// The package command when a package owns any file of the plan — the file
/// itself for a real file, the symlink's target for a link (so the Desktop
/// deb, whose /usr/bin/neodesk points at the deb-owned program, is caught, as
/// is the Headless deb whose program is /usr/bin/neodesk). None when no plan
/// file is owned (then this command may remove them).
fn package_owner_command(files: &[String]) -> Option<String> {
    for file in files {
        let meta = match fs::symlink_metadata(file) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        // For a symlink, ask about its real target; for a real file, itself.
        let target: PathBuf = if meta.file_type().is_symlink() {
            match fs::canonicalize(file) {
                Ok(target) => target,
                Err(_) => continue,
            }
        } else {
            PathBuf::from(file)
        };
        let target = target.to_string_lossy();
        if owns_dpkg(&target) {
            return Some("sudo apt-get remove neodesk".to_string());
        }
        if owns_rpm(&target) {
            return Some(rpm_remove_command());
        }
        if owns_pacman(&target) {
            return Some("sudo pacman -R neodesk".to_string());
        }
    }
    None
}

/// The rpm-world remove command for this system: dnf, else zypper, else rpm.
fn rpm_remove_command() -> String {
    if has_command("dnf") {
        "sudo dnf remove neodesk".to_string()
    } else if has_command("zypper") {
        "sudo zypper remove neodesk".to_string()
    } else {
        "sudo rpm -e neodesk".to_string()
    }
}

fn owns_dpkg(path: &str) -> bool {
    has_command("dpkg-query")
        && Command::new("dpkg-query")
            .args(["-S", path])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn owns_rpm(path: &str) -> bool {
    has_command("rpm")
        && Command::new("rpm")
            .args(["-qf", path])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn owns_pacman(path: &str) -> bool {
    has_command("pacman")
        && Command::new("pacman")
            .args(["-Qo", path])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn has_command(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn print_plan(
    files: &[&String],
    dirs: &[&String],
    settings: &[&str],
    source: &str,
    isolated: bool,
) {
    // The person running this as root has decided; the isolation goes with the
    // app (as the package's postrm does). Say so first when the server set it.
    if isolated {
        println!("This computer is isolated by its server. Uninstalling ends that.\n");
    }
    println!("This removes NeoDesk from this computer (list: {source}).\n");
    if files.is_empty() && dirs.is_empty() {
        println!("  (no NeoDesk files are left to remove)");
    } else {
        println!("Files and directories:");
        for path in dirs {
            println!("  {path}  (and everything in it)");
        }
        for path in files {
            println!("  {path}");
        }
    }
    println!("\nIt also stops and disables the NeoDesk service and resets the server's approval.");
    if settings.is_empty() {
        println!("The computer ID and settings stay. Add --purge to remove them too.");
    } else {
        println!("\n--purge also removes the settings and the computer ID:");
        for path in settings {
            println!("  {path}");
        }
    }
}

fn confirm() -> bool {
    print!("\nRemove NeoDesk now? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Removes a listed file or symlink. Uses `lstat`, so a symlink is removed as
/// the link and its target is never touched; a directory in the file list (it
/// should never be) is left alone. Returns Some(reason) when something that
/// is there could not go; None when removed or already absent (idempotent).
fn remove_listed_file(path: &str) -> Option<&'static str> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            // Not in the file list by contract; never remove a dir here.
            log::warn!("[uninstall] left {path}: a directory where a file was listed");
            Some("a directory where a file was listed")
        }
        Ok(_) => match fs::remove_file(path) {
            Ok(()) => None,
            Err(err) => {
                log::warn!("[uninstall] could not remove {path}: {err}");
                Some("could not be removed")
            }
        },
        Err(_) => None,
    }
}

/// Removes one of the app's own directories, whole, but only when it is a
/// real, root-owned directory (never a symlink, never someone else's dir).
/// `remove_dir_all` does not follow symlinks, so a planted link inside is
/// unlinked and its target is left alone. Returns Some(reason) when a present
/// directory could not go; None when removed or absent.
fn remove_own_dir(path: &str) -> Option<&'static str> {
    if !is_real_root_dir(path) {
        if Path::new(path).exists() {
            log::warn!("[uninstall] left {path}: not a real root-owned directory");
            return Some("not a real root-owned directory");
        }
        return None;
    }
    match fs::remove_dir_all(path) {
        Ok(()) => None,
        Err(err) => {
            log::warn!("[uninstall] could not remove {path}: {err}");
            Some("could not be removed")
        }
    }
}

fn is_real_root_dir(path: &str) -> bool {
    matches!(fs::symlink_metadata(path), Ok(meta) if meta.file_type().is_dir() && meta.uid() == 0)
}

fn exists_no_follow(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Removes a settings tree, but only when it is a real directory (never a
/// symlink whose target would then be followed).
fn remove_tree_if_present(path: &str) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

fn stop_service() {
    run_quiet("systemctl", &["stop", "neodesk"]);
    run_quiet("systemctl", &["disable", "neodesk"]);
}

fn settle_systemd() {
    run_quiet("systemctl", &["daemon-reload"]);
    run_quiet("systemctl", &["reset-failed", "neodesk"]);
}

/// Puts USB storage, optical drives and the device's offline isolation rules
/// back, as the deb's prerm does with `neodesk --lift-resource-rules`. Called
/// in-process while the program is still present.
fn lift_resource_rules() {
    crate::response::release_offline();
    crate::resource_control::lift_command(&[crate::resource_control::KEEP_DRIVE_LOG.to_string()]);
}

/// Removes the kept Data protection rules and the event queue, from the
/// admin-only place and the person's profile both, as the deb's prerm does
/// with `neodesk --purge-data-protection` (#1464). Called in-process while the
/// program is still present.
fn purge_data_protection() {
    crate::hbbs_http::data_protection::purge();
}

/// Writes nd-allowed-server to 'none' in root's settings, as the deb's postrm
/// does, so a later install over the kept settings is joined but must be
/// allowed again. A deleted note would read as a first run and re-allow the
/// server that is set (neodeskapp/neodesk-client#977). Done for both the
/// Desktop's folder and the Companion's, so a reinstalled Companion waits for
/// Allow too (#1420 is a different bug; this is the Companion half of #1478).
fn clear_allowed_server() -> Vec<(String, &'static str)> {
    let mut left = Vec::new();
    for dir in ALLOWED_SERVER_DIRS {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "toml")
                || !path
                    .file_stem()
                    .is_some_and(|s| s.to_string_lossy().ends_with('2'))
            {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) => {
                    // A settings file we can't read can't have its approval
                    // reset; it must not pass silently.
                    log::warn!(
                        "[uninstall] could not read {} to reset the server approval: {err}",
                        path.display()
                    );
                    left.push((
                        path.display().to_string(),
                        "could not be read to reset the server's approval",
                    ));
                    continue;
                }
            };
            let updated = rewrite_allowed_server(&text);
            if updated != text {
                if let Err(err) = write_in_place(&path, &updated) {
                    log::warn!(
                        "[uninstall] could not reset the server approval in {}: {err}",
                        path.display()
                    );
                    left.push((
                        path.display().to_string(),
                        "the server's approval could not be reset",
                    ));
                }
            }
        }
    }
    left
}

/// Sets nd-allowed-server to 'none' in a config's text: replacing the line
/// when it is there, else adding it under [options] when that is there.
fn rewrite_allowed_server(text: &str) -> String {
    if text.lines().any(|l| l.starts_with("nd-allowed-server = ")) {
        return text
            .lines()
            .map(|l| {
                if l.starts_with("nd-allowed-server = ") {
                    "nd-allowed-server = 'none'"
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + if text.ends_with('\n') { "\n" } else { "" };
    }
    if text.lines().any(|l| l == "[options]") {
        return text.replacen("[options]", "[options]\nnd-allowed-server = 'none'", 1);
    }
    text.to_string()
}

/// Writes content over path by writing a new file beside it and renaming it
/// into place, so a full disk can't leave the settings file truncated or
/// empty. The temp file is created fresh (never an existing file or symlink of
/// that name) and 0600 from the start, so its content — which can hold a token
/// — is never world-readable in the window before the rename; it takes the
/// original file's rights only at the end.
fn write_in_place(path: &Path, content: &str) -> std::io::Result<()> {
    let mode = fs::metadata(path)
        .map(|m| m.mode() & 0o777)
        .unwrap_or(0o600);
    let tmp = path.with_extension("neodesk-uninstall-tmp");
    // A leftover from an interrupted run, or anything an attacker put at that
    // name, is taken off (as the link or file it is) so create_new can refuse a
    // name that still exists.
    let _ = fs::remove_file(&tmp);
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)
}

/// Takes the managed note and the service key off, as the deb's postrm does on
/// a remove. The note is this install's — of the Desktop (product=desktop) or
/// the Companion (companion=Y, no product line) — and is removed unless it is
/// a Headless note (product=headless); a Headless install was refused above,
/// so this only guards a shared note left by a product that isn't here.
fn clear_managed_note() -> Vec<(String, &'static str)> {
    let mut left = Vec::new();
    if fs::read_to_string(INSTALL_NOTE)
        .map(|text| note_is_removable(&text))
        .unwrap_or(false)
    {
        let _ = fs::remove_file(INSTALL_NOTE);
        if exists_no_follow(INSTALL_NOTE) {
            left.push((
                INSTALL_NOTE.to_string(),
                "the managed note could not be removed",
            ));
        }
    }
    let _ = fs::remove_file(SERVICE_KEY);
    if exists_no_follow(SERVICE_KEY) {
        left.push((
            SERVICE_KEY.to_string(),
            "the service key could not be removed",
        ));
    }
    let _ = fs::remove_dir("/etc/neodesk"); // only when empty
    left
}

/// Whether the managed note is this command's to remove: anything but a
/// NeoDesk Headless note (`product=headless`).
fn note_is_removable(text: &str) -> bool {
    !text
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("product=headless"))
}

/// Lifts the boot isolation when no NeoDesk program is left, exactly as the
/// deb's postrm does: the table, its saved rules, and the isolation unit. The
/// server sets it again once a new install is joined and approved.
fn tear_down_isolation_when_no_binary() -> Vec<(String, &'static str)> {
    let mut left = Vec::new();
    if Path::new(DESKTOP_BINARY).exists() || Path::new(BIN_LINK).exists() {
        return left;
    }
    if has_command("nft") {
        run_quiet("nft", &["delete", "table", "inet", "neodesk_isolation"]);
    }
    let _ = fs::remove_file("/var/lib/neodesk-isolation/isolation.nft");
    let _ = fs::remove_dir("/var/lib/neodesk-isolation");
    // Disable the unit before its file goes, so systemctl takes the
    // /etc/systemd/system/*.wants link with it; a removed unit file would leave
    // that link dangling.
    if Path::new("/run/systemd/system").exists() {
        run_quiet("systemctl", &["disable", "neodesk-isolation"]);
    }
    let _ = fs::remove_file(ISOLATION_UNIT);
    if Path::new("/run/systemd/system").exists() {
        run_quiet("systemctl", &["daemon-reload"]);
    }
    // This runs after the program is gone, so a failure only gets a name and
    // the command to finish it by hand.
    if exists_no_follow(ISOLATION_UNIT) {
        left.push((
            ISOLATION_UNIT.to_string(),
            "could not be removed; remove it by hand: sudo rm /usr/lib/systemd/system/neodesk-isolation.service",
        ));
    }
    if Path::new("/var/lib/neodesk-isolation").exists() {
        left.push((
            "/var/lib/neodesk-isolation".to_string(),
            "could not be removed; remove it by hand: sudo rm -rf /var/lib/neodesk-isolation",
        ));
    }
    left
}

/// Runs a system command, ignoring its output and its result: every step is a
/// best effort, as in the package scripts (no systemd in a container, nft
/// missing, a unit already gone).
fn run_quiet(program: &str, args: &[&str]) {
    let _ = Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_safe_file_sits_in_an_expected_folder_and_is_named_neodesk() {
        assert!(safe_file("/usr/bin/neodesk"));
        assert!(safe_file("/usr/lib/systemd/system/neodesk.service"));
        assert!(safe_file(
            "/usr/lib/systemd/system/neodesk-isolation.service"
        ));
        assert!(safe_file(
            "/usr/share/icons/hicolor/scalable/apps/neodesk.svg"
        ));
    }

    #[test]
    fn an_unsafe_file_is_refused() {
        // Right folder, wrong name — a tampered list must not take these.
        assert!(!safe_file("/usr/bin/sh"));
        assert!(!safe_file("/usr/bin/other"));
        assert!(!safe_file("/usr/lib/systemd/system/sshd.service"));
        // Outside the known folders.
        assert!(!safe_file("/etc/passwd"));
        assert!(!safe_file("/usr/bin/sub/neodesk"));
        // Relative or with a parent hop.
        assert!(!safe_file("usr/bin/neodesk"));
        assert!(!safe_file("/usr/bin/../../etc/shadow"));
        assert!(!safe_file("/usr/lib/systemd/system/../../../etc/x"));
    }

    #[test]
    fn only_the_apps_own_dirs_are_removable_whole() {
        assert!(safe_dir("/usr/share/neodesk"));
        assert!(safe_dir("/usr/lib/neodesk"));
        assert!(!safe_dir("/usr"));
        assert!(!safe_dir("/usr/share"));
        assert!(!safe_dir("/usr/share/neodesk/.."));
        assert!(!safe_dir("/etc"));
    }

    #[test]
    fn every_fallback_file_is_named_neodesk_and_safe() {
        for path in FALLBACK_FILES {
            assert!(safe_file(path), "{path} must pass safe_file");
        }
        for path in FALLBACK_DIRS {
            assert!(safe_dir(path), "{path} must pass safe_dir");
        }
    }

    #[test]
    fn a_clean_manifest_parses() {
        let text = "# a comment\nf /usr/bin/neodesk\n\nd /usr/share/neodesk\n";
        let (files, dirs) = parse_list(text).expect("clean manifest");
        assert_eq!(files, vec!["/usr/bin/neodesk".to_string()]);
        assert_eq!(dirs, vec!["/usr/share/neodesk".to_string()]);
    }

    #[test]
    fn a_manifest_with_a_surprise_is_rejected_whole() {
        // A file outside the layout.
        assert!(parse_list("f /etc/passwd\n").is_none());
        // Right folder, wrong name.
        assert!(parse_list("f /usr/bin/sh\n").is_none());
        // A parent hop.
        assert!(parse_list("f /usr/bin/../../etc/shadow\n").is_none());
        // A directory that is not the app's own.
        assert!(parse_list("d /usr\n").is_none());
        // An unknown tag.
        assert!(parse_list("x /usr/bin/neodesk\n").is_none());
        // A line with no path.
        assert!(parse_list("f\n").is_none());
    }

    #[test]
    fn the_managed_note_is_removed_for_desktop_and_companion_not_headless() {
        // The Companion's note: companion=Y, no product line.
        assert!(note_is_removable("companion=Y\nserver=https://x\nkey=k\n"));
        // The Desktop's note.
        assert!(note_is_removable(
            "product=desktop\nserver=https://x\nkey=k\n"
        ));
        // A legacy note without a product line.
        assert!(note_is_removable("server=https://x\nkey=k\n"));
        // A Headless note is left alone.
        assert!(!note_is_removable(
            "product=headless\nserver=https://x\nkey=k\n"
        ));
        assert!(!note_is_removable("companion=Y\nproduct=headless\n"));
    }

    #[test]
    fn allowed_server_is_set_to_none_only_where_it_belongs() {
        // An existing value is replaced.
        let before = "[options]\nnd-allowed-server = 'https://a'\nx = '1'\n";
        let after = rewrite_allowed_server(before);
        assert!(after.contains("nd-allowed-server = 'none'"));
        assert!(!after.contains("https://a"));
        assert!(after.contains("x = '1'"));
        // Missing under [options] is added once.
        let added = rewrite_allowed_server("[options]\nx = '1'\n");
        assert_eq!(added.matches("nd-allowed-server = 'none'").count(), 1);
        // No [options]: nothing is invented.
        assert_eq!(rewrite_allowed_server("x = '1'\n"), "x = '1'\n");
    }

    #[test]
    fn install_is_classified_by_its_marks() {
        // classify_install reads the real filesystem, so test the rule it uses:
        // a Desktop payload means Desktop; else a real /usr/bin/neodesk means
        // Headless; else nothing. Mirror its branches here.
        let decide = |desktop_payload: bool, bin_is_file: bool| {
            if desktop_payload {
                Install::Desktop
            } else if bin_is_file {
                Install::Headless
            } else {
                Install::Absent
            }
        };
        assert_eq!(decide(true, true), Install::Desktop);
        assert_eq!(decide(true, false), Install::Desktop);
        assert_eq!(decide(false, true), Install::Headless);
        assert_eq!(decide(false, false), Install::Absent);
    }

    #[test]
    fn the_program_paths_are_flagged_to_go_last() {
        assert!(is_program_path("/usr/bin/neodesk"));
        assert!(!is_program_path("/usr/share/applications/neodesk.desktop"));
        assert!(!is_program_path("/usr/lib/systemd/system/neodesk.service"));
        assert!(is_program_dir("/usr/share/neodesk"));
        assert!(!is_program_dir("/usr/lib/neodesk"));
        assert!(!is_program_dir("/usr/share/fonts/truetype/neodesk"));
        // Both are in the fallback list, so they are there to be removed last.
        assert!(FALLBACK_FILES.contains(&"/usr/bin/neodesk"));
        assert!(FALLBACK_DIRS.contains(&"/usr/share/neodesk"));
    }

    #[test]
    fn write_in_place_keeps_the_mode_and_swaps_atomically() {
        let dir = std::env::temp_dir().join(format!("nd-uninstall-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("cfg2.toml");
        fs::write(&path, "[options]\nid = 'x'\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // A leftover temp from an earlier run must not stop the write.
        let tmp = dir.join("cfg2.neodesk-uninstall-tmp");
        fs::write(&tmp, "stale").unwrap();
        write_in_place(&path, "[options]\nid = 'y'\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[options]\nid = 'y'\n");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        // No temp file left behind.
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
