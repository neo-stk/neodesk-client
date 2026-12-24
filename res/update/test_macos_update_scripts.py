import getpass
import hashlib
import os
import plistlib
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
MACOS_SOURCE = (REPOSITORY_ROOT / "src/platform/macos.rs").read_text(
    encoding="utf-8"
)
DAEMON_SCRIPT = (
    REPOSITORY_ROOT / "src/platform/privileges_scripts/update.scpt"
).read_text(encoding="utf-8")
MANUAL_SCRIPT = MACOS_SOURCE.split(
    'const PRIVILEGED_UPDATE_BODY: &str = r#"', 1
)[1].split('"#;', 1)[0]


DMG_TOOLS = MACOS_SOURCE.split('const PRIVILEGED_DMG_TOOLS: &str = r#"', 1)[1].split(
    '"#;', 1
)[0]
APP_NAME = "NeoDesk Desktop"
BUNDLE_ID = "sk.neode.neodesk"


def render_script(script, arguments, macos_version):
    script = script.replace("ND_DMG_TOOLS", DMG_TOOLS).replace("RustDesk", APP_NAME)
    # The words are service_copy::service_check's, which has its own test
    script = script.replace("ND_SERVICE_CHECK", '"[ $ND_TEST_SERVICE = sealed ] || exit 1; "')
    # Choose the disk tool without requiring a runner for each OS version.
    script = script.replace("/usr/bin/sw_vers -productVersion", f"echo {macos_version}")
    script = re.sub(r"do shell script sh with prompt .*", "return sh", script)
    command = subprocess.check_output(
        ["osascript", "-e", script, *arguments], text=True, timeout=10,
    )
    return command


def write_bundle_id(app, bundle_id, executable=APP_NAME):
    if bundle_id is None:
        return
    info = app / "Contents/Info.plist"
    (info.parent / "MacOS").mkdir(parents=True)
    (info.parent / "MacOS" / APP_NAME).write_text("app")
    info.write_bytes(plistlib.dumps(
        {"CFBundleIdentifier": bundle_id, "CFBundleExecutable": executable}
    ))


class MacosUpdateScriptTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_both_transactions_choose_the_disk_tool_for_the_running_macos(self):
        digest = "0" * 64
        transactions = (
            (MANUAL_SCRIPT, [APP_NAME, "0", "update.dmg", "test", "1", digest, BUNDLE_ID, ""]),
            (DAEMON_SCRIPT, ["test", "0", "update.dmg", digest, "", "true", "true"]),
        )
        for script, args in transactions:
            modern = render_script(script, args, macos_version="27.0")
            self.assertIn("/usr/sbin/diskutil image attach --readOnly", modern)
            self.assertIn("/usr/sbin/diskutil eject force", modern)
            legacy = render_script(script, args, macos_version="15.0")
            self.assertIn("/usr/bin/hdiutil attach -readonly", legacy)
            self.assertIn("/usr/bin/hdiutil detach", legacy)
            self.assertNotIn("/usr/sbin/diskutil", legacy)

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS AppleScript")
    def test_both_update_transactions(self):
        failures = (
            "wrong_hash", "wrong_mount", "wrong_staged",
            "attach_failed", "eject_failed", "rollback",
            "other_product", "linked_app", "linked_plist", "linked_executable", "linked_service",
            "copy_failed", "rename_failed", "wrong_signer", "wrong_service",
        )
        for macos_version in ("15.0", "27.0"):
            for transaction, scenarios in (
                ("manual", ("success", *failures)),
                ("launchd", ("success", *failures, "stale_service", "stale_agent")),
            ):
                if macos_version == "27.0":
                    scenarios = (*scenarios, "missing_tool")
                for scenario in scenarios:
                    with self.subTest(
                        macos_version=macos_version, transaction=transaction, scenario=scenario
                    ):
                        self.check_transaction(transaction, scenario, macos_version)

    def check_transaction(self, transaction, scenario, macos_version):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            root = Path(directory)
            installed = root / "Applications" / (APP_NAME + ".app")
            verified = root / "verified"
            candidate = root / "candidate.app"
            dmg = root / "update file.dmg"
            trace = root / "calls"
            launch_agents = root / "Library" / "LaunchAgents"
            launch_agents.mkdir(parents=True)
            launch_daemons = root / "Library" / "LaunchDaemons"
            launch_daemons.mkdir()
            plists = {
                launch_agents / "sk.neode.neodesk_server.plist": "agent",
                launch_daemons / "sk.neode.neodesk_service.plist": "daemon",
            }
            for plist, name in plists.items():
                plist.write_text(f"original {name}")
            write_bundle_id(installed, BUNDLE_ID)
            write_bundle_id(
                candidate,
                "example.other" if scenario == "wrong_mount" else BUNDLE_ID,
                "NeoDesk Companion" if scenario == "other_product" else APP_NAME,
            )
            (installed / "marker").write_text("original")
            (candidate / "marker").write_text("update")
            service = candidate / "Contents" / "MacOS" / "service"
            # The copy that runs as root: the new release replaces it, and a
            # rollback brings the one before back (service_copy.rs)
            root_copy = root / "root-copy"
            root_copy.write_text("original")
            # What an earlier update left isn't what a rollback goes back to
            (root / "root-copy.before").write_text("older")
            started_from = root / "started-from"
            service.write_text(
                "#!/bin/sh\nset -e\n"
                f"echo \"$0\" > {shlex.quote(str(started_from))}\n"
                f"mv {shlex.quote(str(root_copy))} {shlex.quote(str(root_copy))}.before\n"
                f"printf update > {shlex.quote(str(root_copy))}\n"
                + "".join(
                    f"printf %s 'updated {name}' > {shlex.quote(str(plist))}\n"
                    for plist, name in plists.items()
                )
                + ("exit 1\n" if scenario == "rollback" else "exit 0\n")
            )
            service.chmod(0o755)
            linked = {
                "linked_plist": candidate / "Contents/Info.plist",
                "linked_executable": candidate / "Contents/MacOS" / APP_NAME,
                "linked_service": service,
            }.get(scenario)
            if linked is not None:
                linked.rename(root / "outside")
                linked.symlink_to(root / "outside")
            dmg.write_bytes(b"fixture DMG")
            digest = hashlib.sha256(dmg.read_bytes()).hexdigest()
            if scenario == "wrong_hash":
                digest = "0" * 64

            def stub(name, command):
                path = root / name
                path.write_text("#!/bin/sh\nset -e\n" + command + "\n")
                path.chmod(0o755)
                return shlex.quote(str(path))

            def record(action):
                return f"echo {action} >> {shlex.quote(str(trace))}; "

            cp = shlex.quote(str(candidate))
            attach = stub("attach", record("attach")
                          + (f'/bin/ln -s {cp} "$ND_TEST_MOUNT/{APP_NAME}.app"; '
                             if scenario == "linked_app"
                             else f'/bin/cp -R {cp} "$ND_TEST_MOUNT/{APP_NAME}.app"; ')
                          + 'touch "$ND_TEST_MOUNT/.mounted"; '
                          + ("exit 1" if scenario == "attach_failed" else "exit 0"))
            eject = stub("eject", record("eject")
                         + ("exit 1" if scenario in ("attach_failed", "eject_failed")
                            else 'rm "$ND_TEST_MOUNT/.mounted"'))
            copy = stub("ditto", record("copy")
                        + ("exit 1; " if scenario == "copy_failed" else "")
                        + 'for last; do :; done; /usr/bin/ditto "$@"; '
                        + ('/usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier example.other" '
                           '"$last/Contents/Info.plist"' if scenario == "wrong_staged" else "true"))
            cleanup_stat = stub("stat", 'if [ -e "$3/.mounted" ]; then echo 2; else echo 1; fi')
            no_op = stub("no-op", "true")
            codesign = stub("codesign", 'for last; do :; done; [ "$5" = "=ours" ]; '
                            f'[ "$last" = {shlex.quote(str(verified / (APP_NAME + ".app")))} ]; '
                            + ("exit 1" if scenario == "wrong_signer" else "exit 0"))
            restore = (f"if [ -e {shlex.quote(str(root_copy))}.before ]; then "
                       f"/bin/mv {shlex.quote(str(root_copy))}.before {shlex.quote(str(root_copy))}; fi")
            settle = f"/bin/rm -f {shlex.quote(str(root_copy))}.before"
            chown = stub(
                "chown",
                'if [ "$3" = "$ND_TEST_INSTALLED" ]; then exit 1; fi'
                if transaction == "manual" and scenario == "rollback" else "true",
            )
            mktemp = stub("mktemp", f"mkdir {shlex.quote(str(verified))}; echo {shlex.quote(str(verified))}")

            service_socket = root / "service.sock"
            agent_socket = root / "agent.sock"
            readiness_trace = root / "readiness"
            stale_socket = {"stale_service": service_socket, "stale_agent": agent_socket}.get(
                scenario
            )
            if transaction == "manual":
                script = MANUAL_SCRIPT
                args = [APP_NAME, "0", str(dmg), getpass.getuser(), "1", digest, BUNDLE_ID, "=ours"]
            else:
                # Socket files outlive their listeners. Use lsof on the stale
                # socket and simulate readiness for the other launchd jobs.
                for path in (service_socket, agent_socket):
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
                        listener.bind(str(path))
                script = DAEMON_SCRIPT
                script = script.replace("/tmp/neodesk-service/ipc_service", str(service_socket))
                script = script.replace("/tmp/neodesk-$uid/ipc", str(agent_socket))
                script = script.replace('set readiness_attempts to "30"', 'set readiness_attempts to "2"')
                args = [getpass.getuser(), "0", str(dmg), digest, "=ours", restore, settle]
            script = script.replace("/Applications/", str(installed.parent) + "/")
            script = script.replace("/Library/LaunchAgents/", str(launch_agents) + "/")
            script = script.replace("/Library/LaunchDaemons/", str(launch_daemons) + "/")
            command = render_script(script, args, macos_version)
            if scenario == "missing_tool":
                command = command.replace("/usr/sbin/diskutil", str(root / "no-diskutil"))
            # Replace only the effects that require root or a mounted volume.
            # Keep argument construction, validation, the trap and both swaps.
            command = re.sub(
                r'/usr/bin/hdiutil attach(?: -readonly -nobrowse -mountpoint "\$dmg_mount" "\$verified_dmg")',
                attach, command,
            )
            command = re.sub(
                r'/usr/sbin/diskutil image attach --readOnly --nobrowse --mountPoint "\$dmg_mount" "\$verified_dmg"',
                attach, command,
            )
            command = command.replace('/usr/bin/hdiutil detach "$dmg_mount" -force', eject)
            command = command.replace('/usr/sbin/diskutil eject force "$dmg_mount"', eject)
            lsof = no_op
            if stale_socket is not None:
                lsof = stub(
                    "lsof",
                    f'printf "%s\\n" "$4" >> {shlex.quote(str(readiness_trace))}; '
                    f'if [ "$4" = {shlex.quote(str(stale_socket))} ]; '
                    'then exec /usr/sbin/lsof "$@"; fi',
                )
            for original, replacement in {
                "/usr/bin/mktemp": mktemp,
                "/usr/sbin/chown": no_op,
                "/usr/bin/ditto": copy,
                "/usr/bin/codesign": codesign,
                "/usr/bin/stat": cleanup_stat,
                "/usr/sbin/lsof": lsof,
            }.items():
                command = command.replace(original, replacement)
            # Functions intercept commands without an absolute path.
            prefix = (
                f"chown() {{ {chown} \"$@\"; }}; "
                f"ditto() {{ {copy} \"$@\"; }}; "
                "xattr() { true; }; pgrep() { return 1; }; "
                + ('mv() { case "$1" in *.new.*) return 1;; esac; /bin/mv "$@"; }; '
                   if scenario == "rename_failed" else "")
                +
                "sleep() { /bin/sleep 0.05; }; "
                # The service is gone after bootout, until it is loaded again.
                # "unload -w" would keep it off after a power cut.
                f"down={shlex.quote(str(root / 'service-down'))}; "
                'launchctl() { case "$1 $2" in "unload -w") echo "unload -w" >> "$down.for-good";; '
                '"bootout system/"*) touch "$down";; "load -w") rm -f "$down";; '
                '"print system/"*) [ ! -e "$down" ] || return 1;; esac; '
                "echo 'state = running'; }; "
            )
            result = subprocess.run(
                ["/bin/sh", "-c", prefix + command],
                env={**os.environ, "ND_TEST_MOUNT": str(verified / "mount"),
                     "ND_TEST_INSTALLED": str(installed),
                     "ND_TEST_SERVICE": "other" if scenario == "wrong_service" else "sealed"},
                text=True, capture_output=True, timeout=10,
            )
            steps = trace.read_text().splitlines() if trace.exists() else []
            expected = {
                "success": ["attach", "copy", "eject", "copy"],
                "wrong_hash": [],
                "wrong_mount": ["attach", "eject"],
                "wrong_staged": ["attach", "copy", "eject"],
                "wrong_signer": ["attach", "copy", "eject"],
                "wrong_service": ["attach", "copy", "eject"],
                "attach_failed": ["attach", "eject"],
                "eject_failed": ["attach", "copy", "eject", "eject"],
                "rollback": ["attach", "copy", "eject", "copy"],
                "stale_service": ["attach", "copy", "eject", "copy"],
                "stale_agent": ["attach", "copy", "eject", "copy"],
                "missing_tool": ["attach", "copy", "eject", "copy"],
                "copy_failed": ["attach", "copy", "eject"],
                "rename_failed": ["attach", "copy", "eject", "copy"],
                **dict.fromkeys(
                    ("other_product", "linked_app", "linked_plist", "linked_executable",
                     "linked_service"),
                    ["attach", "eject"],
                ),
            }
            self.assertEqual(steps, expected[scenario], result.stderr)
            succeeds = scenario in ("success", "missing_tool")
            if scenario == "missing_tool":
                self.assertIn("UPDATE_DMG_FALLBACK", result.stdout)
            if succeeds:
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((installed / "marker").read_text(), "update")
            else:
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual((installed / "marker").read_text(), "original")
            for plist, name in plists.items():
                revision = (
                    "updated" if succeeds and transaction == "launchd" else "original"
                )
                self.assertEqual(plist.read_text(), f"{revision} {name}")
            if transaction == "launchd":
                self.assertEqual(root_copy.read_text(), "update" if succeeds else "original")
                left = root / "root-copy.before"
                # Until the transaction starts nothing is touched
                self.assertIn(left.exists() and left.read_text(), (False, "older"))
                self.assertFalse(succeeds and left.exists())
                if succeeds:
                    # Root starts nothing from /Applications
                    self.assertEqual(
                        started_from.read_text().strip(),
                        str(verified / (APP_NAME + ".app") / "Contents/MacOS/service"),
                    )
            self.assertFalse((root / "service-down.for-good").exists())
            if stale_socket is not None:
                self.assertIn(str(stale_socket), readiness_trace.read_text().splitlines())
            if scenario in ("attach_failed", "eject_failed"):
                self.assertTrue((verified / "mount" / ".mounted").exists())
                self.assertIn(str(verified / "mount"), result.stderr)
            else:
                self.assertFalse(verified.exists())


ROOT_SCRIPT = "#!/bin/sh\nrollback_done=0" + MACOS_SOURCE.split(
    'r#"#!/bin/sh\nrollback_done=0', 1
)[1].split('"#,\n', 1)[0]


class RootUpdateScriptTests(unittest.TestCase):
    """The detached script of the silent update (update_as_root) with stand-ins
    for launchd and the disk, so it runs on Linux too."""

    def run_update(self, scenario):
        directory = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        app = root / f"{APP_NAME}.app"
        staging = root / "staging"
        source = staging / f"{APP_NAME}.app"
        daemon_plist, agent_plist = root / "daemon.plist", root / "agent.plist"
        result_file = root / ".job.update-failed"
        root_copy = root / "root-copy"
        root_copy.write_text("original\n")
        # What an earlier update left isn't what a rollback goes back to
        (root / "root-copy.before").write_text("older\n")
        for bundle, marker in ((app, "original"), (source, "update")):
            write_bundle_id(bundle, BUNDLE_ID)
            (bundle / "marker").write_text(marker)
            service = bundle / "Contents/MacOS/service"
            service.write_text(
                f"#!/bin/sh\nset -e\necho \"$0\" > {shlex.quote(str(root / 'started-from'))}\n"
                f"mv {shlex.quote(str(root_copy))} {shlex.quote(str(root_copy))}.before\n"
                f"echo {marker} > {shlex.quote(str(root_copy))}\n"
                f"echo updated > {shlex.quote(str(daemon_plist))}\n"
                f"echo updated > {shlex.quote(str(agent_plist))}\n"
            )
            service.chmod(0o755)
        for plist, backup in ((daemon_plist, "daemon.bak"), (agent_plist, "agent.bak")):
            plist.write_text("original\n")
            (staging / backup).write_text("original\n")
        ipc_name = f"nd-test-{os.getpid()}-{scenario}"
        sockets = Path(f"/tmp/{ipc_name}-service")
        sockets.mkdir(mode=0o700)
        self.addCleanup(shutil.rmtree, sockets)
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.addCleanup(listener.close)
        listener.bind(str(sockets / "ipc_service"))
        # What the restarted old daemon finds: launchd starts it in the rollback.
        seen_by_daemon = root / "seen"
        failing = {
            "copy_failed": "ditto() { return 1; }",
            "rename_failed": 'mv() { case "$1" in */staged.app) return 1;; esac; /bin/mv "$@"; }',
            "restore_failed": 'mv() { case "$1" in */staged.app|*.bak) return 1;; esac; /bin/mv "$@"; }',
            # The new daemon never says that it runs; the one before does
            "daemon_failed": "new_daemon_fails=1",
        }.get(scenario, "true")
        stubs = f"""
sleep() {{ :; }}
chown() {{ :; }}
xattr() {{ :; }}
ditto() {{ [ "$1" = --noacl ] && /bin/cp -R "$2" "$3"; }}
daemon={shlex.quote(str(root / "running"))}
launchctl() {{
    case "$1" in
        print) [ -e "$daemon" ] || return 1; echo "    pid = $$"; echo "    state = running";;
        bootout) rm -f "$daemon";;
        load) if [ "$new_daemon_fails" = 1 ] && grep -q updated {shlex.quote(str(daemon_plist))}; then return 1; fi
            touch "$daemon"; cat {shlex.quote(str(result_file))} > {shlex.quote(str(seen_by_daemon))} 2>/dev/null; return 0;;
    esac
}}
# The daemon's process is this shell; "stopped" is what launchd says.
kill() {{ [ -e "$daemon" ]; }}
touch "$daemon"
{failing}
"""
        script = ROOT_SCRIPT.format(
            app_name=APP_NAME, app_bundle=app, src_app=source, uid_list="",
            daemon_plist=daemon_plist, agent_plist=agent_plist, tmp_dir=staging,
            result_file=result_file, ipc_name=ipc_name, daemon_label="daemon",
            agent_label="agent", daemon_plist_bak=staging / "daemon.bak",
            agent_plist_bak=staging / "agent.bak",
            restore_copy=f"if [ -e {root_copy}.before ]; then /bin/mv {root_copy}.before {root_copy}; fi",
            settle_copy=f"/bin/rm -f {root_copy}.before",
            copy_stays="false" if scenario == "went_back" else "true",
        )
        result = subprocess.run(
            ["/bin/sh", "-c", stubs + script], text=True, capture_output=True, timeout=30,
        )
        self.root_copy, self.started_from = root_copy, root / "started-from"
        return result, app, staging, result_file, seen_by_daemon, (daemon_plist, agent_plist)

    def test_success_replaces_the_app_and_clears_an_earlier_failure(self):
        result, app, staging, result_file, _, plists = self.run_update("success")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((app / "marker").read_text(), "update")
        self.assertEqual([p.read_text() for p in plists], ["updated\n"] * 2)
        self.assertFalse(staging.exists())
        self.assertFalse(result_file.exists())
        # The copy that runs as root is the new one, placed by the new release
        # from root's own folder and not from /Applications
        self.assertEqual(self.root_copy.read_text(), "update\n")
        self.assertFalse(self.root_copy.with_name("root-copy.before").exists())
        self.assertEqual(
            self.started_from.read_text().strip(), f"{staging}/{APP_NAME}.app/Contents/MacOS/service"
        )

    def test_a_failed_swap_restores_the_app_and_leaves_its_reason(self):
        for scenario, reason in (
            ("copy_failed", "ditto failed"),
            ("rename_failed", "replacement mv failed"),
            ("daemon_failed", "daemon failed readiness check"),
            # It ran, ended again and again, and the one before is back
            ("went_back", "the new service did not last"),
        ):
            with self.subTest(scenario=scenario):
                result, app, staging, result_file, seen, plists = self.run_update(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual((app / "marker").read_text(), "original")
                self.assertFalse(app.with_name(app.name + ".bak").exists())
                self.assertEqual([p.read_text() for p in plists], ["original\n"] * 2)
                self.assertIn(reason, seen.read_text())
                self.assertIn(reason, result_file.read_text())
                self.assertIn("verified healthy", result_file.read_text())
                self.assertFalse(staging.exists(), "the staging folder stays behind")
                self.assertEqual(self.root_copy.read_text(), "original\n")

    def test_an_incomplete_rollback_keeps_the_staging_folder(self):
        result, app, staging, result_file, _, _ = self.run_update("restore_failed")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rollback restoration failed", result_file.read_text())
        self.assertTrue((staging / "daemon.bak").exists())
        self.assertTrue(app.with_name(app.name + ".bak").exists())


if __name__ == "__main__":
    unittest.main()
