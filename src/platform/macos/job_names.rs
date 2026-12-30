//! The launchd jobs and IPC sockets of NeoDesk Desktop and of the NeoDesk
//! Companion on one Mac (neodeskapp/neodesk#812). Desktop's are named after
//! the executable: `sk.neode.neodesk_service` (the root daemon),
//! `sk.neode.neodesk_server` (the agent of each person), sockets in
//! `/tmp/neodesk-service` and `/tmp/neodesk-<uid>`. The Companion's are
//! `sk.neode.neodesk-companion_*` and `/tmp/neodesk-companion-*`.
//!
//! A Companion installed before this used Desktop's names. It keeps them
//! until its daemon moved it to its own ([`move_script`]): the update of
//! an older release checks the jobs and sockets by the old names before it
//! commits, and rolls back otherwise. While the shared daemon's plist
//! starts the Companion's bundle and its own plist is missing, the
//! Companion is on the shared jobs ([`on_shared_jobs`]).
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/job_names.rs`.

/// The organization part of the labels.
pub const ORG: &str = "sk.neode";

/// The name the jobs and sockets carry: the executable's (`neodesk`), or
/// the Companion's own (`neodesk-companion`) when `own` is set.
pub fn stem(exe: &str, own: bool) -> String {
    if own {
        format!("{exe}-companion")
    } else {
        exe.to_owned()
    }
}

pub fn daemon_label(stem: &str) -> String {
    format!("{ORG}.{stem}_service")
}

pub fn agent_label(stem: &str) -> String {
    format!("{ORG}.{stem}_server")
}

pub fn daemon_plist(stem: &str) -> String {
    format!("/Library/LaunchDaemons/{}.plist", daemon_label(stem))
}

pub fn agent_plist(stem: &str) -> String {
    format!("/Library/LaunchAgents/{}.plist", agent_label(stem))
}

/// What a detached root update that rolled back left behind: its log, for the
/// restarted daemon. One per product, so a failed Companion update doesn't
/// hold Desktop's back.
pub fn update_failure(stem: &str) -> String {
    format!("/var/root/.{}.update-failed", daemon_label(stem))
}

/// `text`, a script or plist that names the jobs and sockets after `exe`,
/// with the Companion's own names: `sk.neode.neodesk_` becomes
/// `sk.neode.neodesk-companion_`, `/tmp/neodesk-` becomes
/// `/tmp/neodesk-companion-`. Everything else stays.
pub fn own_names_in(text: &str, exe: &str) -> String {
    let own = stem(exe, true);
    // The own names first, so a text that has them already stays
    let pairs = [
        (format!("{ORG}.{own}_"), format!("{ORG}.{own}_")),
        (format!("/tmp/{own}-"), format!("/tmp/{own}-")),
        (format!("{ORG}.{exe}_"), format!("{ORG}.{own}_")),
        (format!("/tmp/{exe}-"), format!("/tmp/{own}-")),
    ];
    let mut out = String::with_capacity(text.len() + 64);
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for (from, to) in &pairs {
            if rest.starts_with(from.as_str()) {
                out.push_str(to);
                rest = &rest[from.len()..];
                continue 'scan;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Whether the Companion at `own_bundle` still runs on the jobs it shared
/// with Desktop: `shared_daemon` is the body of the shared daemon's plist
/// (None without one), `own_daemon_exists` whether its own daemon plist is
/// there.
pub fn on_shared_jobs(shared_daemon: Option<&str>, own_daemon_exists: bool, own_bundle: &str) -> bool {
    !own_daemon_exists
        && shared_daemon.map_or(false, |body| {
            // The path of the copy that runs as root ends the same
            // (service_copy.rs)
            body.contains(&format!("{own_bundle}/Contents/MacOS/"))
        })
}

/// The bundle of Desktop under its old name, and of a Support Agent that was
/// installed from its tarball. The log path in the daemon's plist tells them
/// apart: it holds the app's name.
pub const CLIENT: &str = "/Applications/NeoDesk Client.app";
const SUPPORT_LOG: &str = "/var/log/neodesk support agent_service.err";

/// [`CLIENT`] when one of the daemon's `plists` starts a Support Agent there.
pub fn old_support_agent(plists: &[String]) -> Option<&'static str> {
    plists.iter().any(|path| {
        std::fs::read_to_string(path).is_ok_and(|body| runs_old_support_agent(&body))
    }).then_some(CLIENT)
}

fn runs_old_support_agent(plist: &str) -> bool {
    plist.contains(&format!("{CLIENT}/Contents/MacOS/")) && plist.contains(SUPPORT_LOG)
}

/// The part of the install's root script that sets `$new_install` to
/// `--new-install`, or to nothing when one of the daemon's `plists` starts one of
/// the app's `bundles`: a service of the app was there. It runs before the
/// install writes its own plists.
pub fn new_install_commands(plists: &[String], bundles: &[String]) -> String {
    let quoted = |list: &[String]| {
        list.iter().map(|text| format!("'{}'", text.replace('\'', "'\\''"))).collect::<Vec<_>>().join(" ")
    };
    format!(
        "new_install=--new-install; for plist in {}; do for bundle in {}; do \
         if [ \"$bundle\" = '{CLIENT}' ]; then \
         support=no; if /usr/bin/grep -qsF '{SUPPORT_LOG}' \"$plist\"; then support=yes; fi; \
         if [ \"$support\" != '{companion}' ]; then continue; fi; fi; \
         if /usr/bin/grep -qsF \"$bundle/Contents/MacOS/\" \"$plist\"; then new_install=; fi; done; done; ",
        quoted(plists),
        quoted(bundles),
        companion = if bundles.iter().any(|b| b == "/Applications/NeoDesk Support Agent.app") { "yes" } else { "no" }
    )
}

/// What [`new_install_commands`] finds, for the app before it asks for the
/// password.
pub fn is_new_install(plists: &[String], bundles: &[String]) -> bool {
    !plists.iter().filter_map(|plist| std::fs::read_to_string(plist).ok()).any(|plist| {
        let companion = bundles.iter().any(|b| b == "/Applications/NeoDesk Support Agent.app");
        bundles.iter().any(|bundle| {
            (bundle != CLIENT || runs_old_support_agent(&plist) == companion)
                && plist.contains(&format!("{bundle}/Contents/MacOS/"))
        })
    })
}

/// Paths an update leaves next to the bundle while it runs: no move then.
pub fn update_leftovers(bundle: &str, siblings: &[&str]) -> bool {
    let name = bundle.rsplit('/').next().unwrap_or(bundle);
    siblings.iter().any(|sibling| {
        sibling
            .strip_prefix(name)
            .map_or(false, |rest| {
                rest == ".bak"
                    || rest == ".failed-update"
                    || rest.starts_with(".new.")
                    || rest.starts_with(".old.")
            })
    })
}

/// The root script that moves the Companion from the shared jobs to its
/// own: `service` writes the own plists (`--write-own-plists`), the own
/// daemon starts and must answer on its socket, then the shared agents of
/// `uids` stop and the own ones start, and last the shared plists go and
/// the shared daemon (the one running this script) stops. If the own daemon
/// doesn't come up, the own plists go again and the shared jobs stay.
pub fn move_script(exe: &str, service: &str, uids: &[u32]) -> String {
    let shared = stem(exe, false);
    let own = stem(exe, true);
    let uid_list = uids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
    format!(
        r#"#!/bin/sh
own_daemon_plist='{own_daemon_plist}'
own_agent_plist='{own_agent_plist}'
shared_daemon_plist='{shared_daemon_plist}'
shared_agent_plist='{shared_agent_plist}'
'{service}' --write-own-plists || exit 1
launchctl bootstrap system "$own_daemon_plist" 2>/dev/null || launchctl load -w "$own_daemon_plist"
ready=0
for _ in $(/usr/bin/seq 1 30); do
    if [ -S '/tmp/{own}-service/ipc_service' ] && launchctl print system/{own_daemon_label} >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 1
done
if [ "$ready" -ne 1 ]; then
    echo 'The own daemon did not come up; the shared jobs stay' >&2
    launchctl bootout system/{own_daemon_label} 2>/dev/null || launchctl unload -w "$own_daemon_plist" 2>/dev/null
    rm -f "$own_daemon_plist" "$own_agent_plist"
    exit 1
fi
for uid in {uid_list}; do
    launchctl bootout gui/$uid/{shared_agent_label} 2>/dev/null || launchctl bootout user/$uid/{shared_agent_label} 2>/dev/null || true
    launchctl bootstrap gui/$uid "$own_agent_plist" 2>/dev/null || launchctl bootstrap user/$uid "$own_agent_plist" 2>/dev/null || true
done
rm -f "$shared_agent_plist"
rm -f "$shared_daemon_plist"
rm -rf '/tmp/{shared}-service' 2>/dev/null
rm -f "$0"
launchctl bootout system/{shared_daemon_label} 2>/dev/null || true
"#,
        own_daemon_plist = daemon_plist(&own),
        own_agent_plist = agent_plist(&own),
        shared_daemon_plist = daemon_plist(&shared),
        shared_agent_plist = agent_plist(&shared),
        own_daemon_label = daemon_label(&own),
        shared_agent_label = agent_label(&shared),
        shared_daemon_label = daemon_label(&shared),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPDATE: &str = include_str!("../privileges_scripts/update.scpt");
    const INSTALL: &str = include_str!("../privileges_scripts/install.scpt");
    const UNINSTALL: &str = include_str!("../privileges_scripts/uninstall.scpt");
    const DAEMON: &str = include_str!("../privileges_scripts/daemon.plist");
    const AGENT: &str = include_str!("../privileges_scripts/agent.plist");

    #[test]
    fn desktop_keeps_its_names_and_the_companion_gets_its_own() {
        assert_eq!(daemon_plist(&stem("neodesk", false)), "/Library/LaunchDaemons/sk.neode.neodesk_service.plist");
        assert_eq!(agent_plist(&stem("neodesk", false)), "/Library/LaunchAgents/sk.neode.neodesk_server.plist");
        assert_eq!(
            daemon_plist(&stem("neodesk", true)),
            "/Library/LaunchDaemons/sk.neode.neodesk-companion_service.plist"
        );
        assert_eq!(agent_label(&stem("neodesk", true)), "sk.neode.neodesk-companion_server");
    }

    /// neodesk#812: the Companion's scripts and plists named Desktop's jobs
    /// and sockets, so installing the second app replaced the first one's.
    #[test]
    fn the_companions_scripts_name_none_of_desktops_jobs_or_sockets() {
        for (name, text) in [
            ("update.scpt", UPDATE),
            ("install.scpt", INSTALL),
            ("uninstall.scpt", UNINSTALL),
            ("daemon.plist", DAEMON),
            ("agent.plist", AGENT),
        ] {
            let own = own_names_in(text, "neodesk");
            for shared in ["sk.neode.neodesk_service", "sk.neode.neodesk_server", "/tmp/neodesk-service", "/tmp/neodesk-$uid"] {
                assert!(!own.contains(shared), "{name} still names {shared}");
            }
            // Nothing but the names changed
            assert_eq!(own.replace("neodesk-companion", "neodesk"), text, "{name}");
        }
        let update = own_names_in(UPDATE, "neodesk");
        for wanted in [
            "/Library/LaunchDaemons/sk.neode.neodesk-companion_service.plist",
            "/Library/LaunchAgents/sk.neode.neodesk-companion_server.plist",
            "/tmp/neodesk-companion-service/ipc_service",
            "/tmp/neodesk-companion-$uid/ipc",
            // The update's own temp folder is no socket folder
            "/tmp/.neodeskupdate-verified.XXXXXX",
        ] {
            assert!(update.contains(wanted), "update.scpt lacks {wanted}");
        }
        // Applied twice it stays the same
        assert_eq!(own_names_in(&update, "neodesk"), update);
    }

    #[test]
    fn a_companion_on_desktops_jobs_keeps_them_until_it_moved() {
        let bundle = "/Applications/NeoDesk Companion.app";
        let shared = DAEMON.replace("/Applications/RustDesk.app", bundle);
        assert!(on_shared_jobs(Some(&shared), false, bundle));
        // Moved: its own plist is there
        assert!(!on_shared_jobs(Some(&shared), true, bundle));
        // Desktop's daemon, or none
        let desktop = DAEMON.replace("/Applications/RustDesk.app", "/Applications/NeoDesk Desktop.app");
        assert!(!on_shared_jobs(Some(&desktop), false, bundle));
        assert!(!on_shared_jobs(None, false, bundle));
        // A bundle whose name starts like the Companion's is another one
        let other = DAEMON.replace("/Applications/RustDesk.app", "/Applications/NeoDesk Companion.app.old.123");
        assert!(!on_shared_jobs(Some(&other), false, bundle));
    }

    /// A Mac with a service of the app is updated or repaired by an install,
    /// also one under the app's old name or on Desktop's jobs.
    #[cfg(unix)]
    #[test]
    fn an_install_over_a_service_of_the_app_is_no_new_one() {
        let folder = std::env::temp_dir().join(format!("nd new install-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let plists = ["own.plist", "shared.plist"].map(|name| folder.join(name).display().to_string());
        let bundles = ["NeoDesk Companion", "NeoDesk Support Agent"].map(|name| format!("/Applications/{name}.app"));
        let new_install = |plist: usize, starts: Option<&str>| {
            for plist in &plists {
                std::fs::remove_file(plist).ok();
            }
            if let Some(app) = starts {
                let (app, product) = app.split_once('|').unwrap_or((app, app));
                let body = DAEMON.replace("/Applications/RustDesk.app", &format!("/Applications/{app}.app"))
                    .replace("rustdesk", &product.to_lowercase());
                std::fs::write(&plists[plist], body).unwrap();
            }
            let mut bundles = bundles.to_vec();
            if let Some(old) = old_support_agent(&plists) {
                bundles.push(old.to_owned());
            }
            let script = format!("{}printf %s \"$new_install\"", new_install_commands(&plists, &bundles));
            let out = std::process::Command::new("/bin/sh").args(["-c", &script]).output().unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
            assert_eq!(is_new_install(&plists, &bundles), !out.stdout.is_empty(), "the app and the script");
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(new_install(0, None), "--new-install");
        assert_eq!(new_install(0, Some("NeoDesk Companion")), "");
        assert_eq!(new_install(1, Some("NeoDesk Support Agent")), "");
        assert_eq!(new_install(1, Some("NeoDesk Client|NeoDesk Support Agent")), "");
        assert_eq!(new_install(1, Some("NeoDesk Client")), "--new-install");
        // Desktop's service isn't the Companion's
        assert_eq!(new_install(1, Some("NeoDesk Desktop")), "--new-install");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// The install hands what it found to the service it installs. The update
    /// notes no new install.
    #[test]
    fn only_the_install_notes_a_new_one() {
        let at = |needle: &str| INSTALL.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        assert!(at("root2_toml & \" $new_install || echo") < at("set sh to look_for_service & sh3 & sh4 & place_copy & take_settings"));
        assert!(!UPDATE.contains("new_install") && !UPDATE.contains("--new-install") && !UPDATE.contains("--take-settings"));
    }

    #[test]
    fn a_running_update_holds_the_move_back() {
        let bundle = "/Applications/NeoDesk Companion.app";
        assert!(!update_leftovers(bundle, &["NeoDesk Companion.app", "NeoDesk Desktop.app"]));
        for leftover in [
            "NeoDesk Companion.app.bak",
            "NeoDesk Companion.app.failed-update",
            "NeoDesk Companion.app.new.4711",
            "NeoDesk Companion.app.old.4711",
        ] {
            assert!(update_leftovers(bundle, &["NeoDesk Companion.app", leftover]), "{leftover}");
        }
        assert!(!update_leftovers(bundle, &["NeoDesk Desktop.app.bak"]));
    }

    #[test]
    fn the_move_starts_the_own_daemon_before_the_shared_jobs_go() {
        let script = move_script("neodesk", "/Applications/NeoDesk Companion.app/Contents/MacOS/service", &[501, 502]);
        let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        assert!(at("--write-own-plists") < at("launchctl bootstrap system \"$own_daemon_plist\""));
        assert!(at("ready=1") < at("rm -f \"$shared_daemon_plist\""));
        // The shared daemon runs the script: it stops last
        assert!(script.trim_end().ends_with("launchctl bootout system/sk.neode.neodesk_service 2>/dev/null || true"));
        assert!(script.contains("for uid in 501 502; do"));
        assert!(script.contains("launchctl bootout gui/$uid/sk.neode.neodesk_server"));
        assert!(script.contains("bootstrap gui/$uid \"$own_agent_plist\""));
        // A daemon that doesn't come up leaves the shared jobs alone
        let failed = &script[at("if [ \"$ready\" -ne 1 ]")..at("for uid in")];
        assert!(failed.contains("exit 1") && !failed.contains("shared_daemon_plist\""));
    }

    /// neodesk#1222: launchd removes a stopped service in its own time, and
    /// a start before that does nothing. The script's service part runs
    /// here against a launchctl that behaves so.
    #[cfg(unix)]
    #[test]
    fn the_install_replaces_a_running_service_and_fails_without_one() {
        use std::os::unix::fs::PermissionsExt;
        let line = INSTALL.lines().find(|line| line.trim_start().starts_with("set sh5 to ")).unwrap();
        let shell = line.trim_start().strip_prefix("set sh5 to \"").unwrap().strip_suffix('"').unwrap();
        let folder = std::env::temp_dir().join(format!("nd-install-service-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // `loaded` holds the program that runs; `leaving` how often print
        // still shows a service that was stopped
        let launchctl = r#"#!/bin/sh
cd "$(dirname "$0")"
case "$1" in
print) [ -e loaded ] || exit 113
    if [ -s leaving ]; then left=$(cat leaving); if [ "$left" -eq 0 ]; then rm loaded leaving; exit 113; fi; echo $((left - 1)) > leaving; echo "	state = exiting"; exit 0; fi
    echo "	state = $(cat state)";;
bootout) [ -e loaded ] || exit 3; echo 3 > leaving; exit 36;;
bootstrap) [ -e loaded ] && exit 37; echo new > loaded;;
load) [ -e loaded ] || echo new > loaded;;
esac
"#;
        for (name, body) in [("launchctl", launchctl), ("sleep", "#!/bin/sh\n")] {
            std::fs::write(folder.join(name), body).unwrap();
            std::fs::set_permissions(folder.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:{}", folder.display(), std::env::var("PATH").unwrap());
        let install = |running: bool, state: &str| {
            for file in ["loaded", "leaving"] {
                std::fs::remove_file(folder.join(file)).ok();
            }
            if running {
                std::fs::write(folder.join("loaded"), "old\n").unwrap();
            }
            std::fs::write(folder.join("state"), state).unwrap();
            let ok = std::process::Command::new("/bin/sh").arg("-c").arg(shell).env("PATH", &path).output().unwrap().status.success();
            (ok, std::fs::read_to_string(folder.join("loaded")).unwrap_or_default().trim().to_owned())
        };
        assert_eq!(install(true, "running"), (true, "new".to_owned()), "over a running service");
        assert_eq!(install(false, "running"), (true, "new".to_owned()), "a first install");
        assert_eq!(install(false, "not running").0, false, "a service that doesn't start");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
