#!/usr/bin/env python3
"""The updates of NeoDesk Headless with a real power cut, for a virtual machine
its host can switch off. run.py kills processes instead, which shows every
interrupted step but not what a disk loses of its cache.

    windows/build.sh <work>
    python power_off.py prepare <A|B|C> --work <work> --address <server> --password-file <file>
    (the host cuts the power as soon as the step it waits for is there)
    python power_off.py check <A|B|C> --work <work> --password-file <file>

A  cut before the swap: ends with the old version
B  cut right after the rename: ends with the new version, judged healthy
C  cut on the way back from a version that doesn't start: ends with the old one.
   Before the old program is back, or with --at restored right after it

`prepare` installs the old version, joins it to the server, begins the update and
ends once it stands at the step. Its last line names the step, and so does
C:\\ProgramData\\neodesk-update-test-step, which holds that word and nothing else.
The host waits for exactly the word `prepare` announces and cuts the power within
a second: Windows writes its cache out by itself a few seconds later. In C the
file says "renamed" first; that isn't the moment.

The NeoDesk server runs on another machine, or it is gone with the power too.
It listens for others (HOST=0.0.0.0, API_HOST=0.0.0.0), with the console on 3375
and the apps' port 21121, both over HTTP. The file holds the password of its
administrator "admin". Python and openssl have to be in the PATH, and both
commands run as an administrator.

A machine that went back to a snapshot from before its first join has a new key,
and the server refuses that for an ID it knows. --replace-device deletes this
computer's own device on the server for good first.

    python power_off.py rehearse --work <work> --server <neodesk-server-windows-amd64.exe>

goes through all of it on a runner, with a kill of all processes for the power cut.
"""

import argparse
import ctypes
import datetime
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

# By its path: ../run.py, which it takes its console from, has the same name
_spec = importlib.util.spec_from_file_location("windows_run", Path(__file__).resolve().with_name("run.py"))
run = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(run)

# The release that is offered, the step of the cut, what has to run at the end,
# what the console is told, and what the updater says after the start
SCENARIOS = {
    "A": ("good", "watched", "old", "idle", "there is nothing to undo"),
    "B": ("good", "renamed", "new", "idle", "runs and the server took it"),
    "C": ("broken", "stopped", "old", "failed", "is back"),
}
FAILED = "the new version did not keep running"


class Elsewhere(run.World):
    """The releases on this computer, the server on another one."""

    def __init__(self, work, address, password):
        super().__init__(work, None)
        self.ip, self.password = address, password
        # Computer.clean() looks whether the server it started still runs
        self.process = type("Running", (), {"poll": staticmethod(lambda: None)})

    def connect(self):
        self.console = run.Console(f"http://{self.ip}:3375", self.password)

    def up(self):
        self.names()
        self.serve_releases()
        self.connect()
        self.key = json.loads(urllib.request.urlopen(f"{self.api}/api/server/pubkey", timeout=10).read())["key"]
        made = self.console("POST", "/api/panel/tokens", {"name": f"power cut {int(time.time())}", "max_uses": 100, "kind": "rollout", "expires_in_seconds": 86400})
        self.token = made["data"]["token"]


def flush(*paths):
    """Writes the cache of the disks out, as Write-VolumeCache does, without the
    seconds PowerShell takes to start."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.restype = ctypes.c_void_p
    for drive in {os.environ["SystemDrive"].upper(), *(Path(p).resolve().drive.upper() for p in paths)}:
        handle = kernel.CreateFileW(rf"\\.\{drive}", 0xC0000000, 3, None, 3, 0, None)
        if handle in (None, ctypes.c_void_p(-1).value):
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            if not kernel.FlushFileBuffers(ctypes.c_void_p(handle)):
                raise ctypes.WinError(ctypes.get_last_error())
        finally:
            kernel.CloseHandle(ctypes.c_void_p(handle))


def log_lines(process, since):
    """What `server` or `update-verify` wrote down since then."""
    found = []
    for file in (run.DATA / "log" / process).rglob("*.log"):
        for line in file.read_text(errors="replace").splitlines():
            at = re.match(r"\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)(?:\.\d+)? ?([+-]\d\d:\d\d)?", line)
            if at and datetime.datetime.fromisoformat(at[1] + (at[2] or "+00:00")).timestamp() >= since - 1:
                found.append(line)
    return sorted(found)


def say(text):
    print(f"{time.strftime('%H:%M:%S')} {text}", flush=True)


def marker():
    try:
        return run.STEP.read_text()
    except OSError:
        return ""


def forget_device(world):
    """This computer's own device goes from the server, for good."""
    c = object.__new__(run.Computer)
    c.world, c.release, c.log = world, "", []
    c.clean()
    c.settings(**run.CALM)
    c.install(world.old)
    own = c.wait("it has an ID", lambda: c.neodesk("--get-id").splitlines()[-1].isdigit() and c.neodesk("--get-id").splitlines()[-1])
    try:
        world.console("DELETE", f"/api/devices/{own}?hard=true")
        say(f"deleted device {own} on the server")
    except RuntimeError as err:
        if ": 404 " not in str(err):
            raise
        say(f"the server has no device {own}")


def prepare(args):
    release, step, *_ = SCENARIOS[args.scenario]
    step = args.at or step
    first = "renamed" if step == "stopped" else step
    world = Elsewhere(args.work, args.address, args.password_file.read_text().strip())
    world.up()
    if args.replace_device:
        forget_device(world)
    say(f"installing {world.old} and joining it to {args.address}")
    try:
        c = run.Computer(world, release, args.firewall_rules)
    except AssertionError as err:
        if "the server has it" in str(err):
            say("the server doesn't take this computer. After a snapshot from before its first join it has a new key: --replace-device")
        raise
    c.neodesk("--option", run.OPTION, "Y")
    (args.work / "power-off.json").write_text(json.dumps({
        "scenario": args.scenario, "step": step, "release": release, "address": args.address, "id": c.id,
        "firewall_rules": args.firewall_rules, "before": c.before}))
    run.STEP.unlink(missing_ok=True)
    # The service reads `first` once, at its start: a look right away
    c.settings(stop_at=first)
    flush(args.work)
    began = time.time()
    run.ps(f"Restart-Service '{run.SERVICE}'")
    c.wait("the service says when its first look is", lambda: any("The first look for a new version is in" in line for line in log_lines("server", began)), 60)
    # The service after the cut reads these, so no second update begins. On the
    # disk before the step comes: from the step to the cut nothing may flush it
    c.settings(stop_at=first, **run.CALM)
    flush(args.work)
    if marker():
        raise SystemExit(f"the step {marker()} came before the settings were on the disk, run prepare again")
    say(f"the update begins. The host cuts the power at the step: {step}")
    if first != step:
        c.wait(f"it stops at {first}", lambda: marker() == first, 120)
        c.settings(stop_at=step, **run.CALM)
        flush(args.work)
        if marker() == step:
            raise SystemExit(f"the step {step} came before the settings were on the disk, run prepare again")
        say(f"{first} is over, the version that doesn't start is on trial")
    # Nothing is written here any more
    c.wait(f"it stops at {step}", lambda: marker() == step, 180)
    print(f"STEP {step}", flush=True)
    return 0


class Points:
    def __init__(self):
        self.failed = 0

    def check(self, name, look):
        """One line. `look` answers whether it holds, with what was found."""
        try:
            holds, found = look()
        except Exception as err:  # noqa: BLE001
            holds, found = False, f"{type(err).__name__}: {err}"
        self.failed += not holds
        print(f"{'PASS' if holds else 'FAIL'}  {name}: {' '.join(str(found).split())[:400]}", flush=True)


def check(args):
    noted = json.loads((args.work / "power-off.json").read_text())
    if noted["scenario"] != args.scenario:
        raise SystemExit(f"prepared was {noted['scenario']}, not {args.scenario}")
    release, _, ends, state, verdict = SCENARIOS[args.scenario]
    # The start of the computer
    since = args.since or time.time() - ctypes.windll.kernel32.GetTickCount64() / 1000
    c = object.__new__(run.Computer)
    c.release, c.log, c.id, c.before = release, [], noted["id"], noted["before"]
    # What an updater is that lives on: seen before anything else, as it is soon done
    kept = {"the folder": run.STAGE.exists(), "the record": (run.UPDATE / "trial.json").exists(), "the service": bool(run.service(run.WATCHER))}
    # The way back passes the step again and would wait there for ever
    had_settings = run.SETTINGS.exists()
    c.settings(**run.CALM)
    world = c.world = Elsewhere(args.work, noted["address"], args.password_file.read_text().strip())
    world.connect()
    expected = getattr(world, ends)
    offered = world.new if release == "good" else release
    points, seen = Points(), []

    def over():
        try:
            program = c.installed()
        except FileNotFoundError:
            program = "none"
        if program not in seen:
            seen.append(program)
        return c.nothing_left() and run.service(run.SERVICE)["state"] == "RUNNING" and program == expected

    def ended():
        try:
            c.wait("the update is over", over, 240)
        except AssertionError as err:
            print(err, flush=True)
            return False, "not within 240 s"
        return True, f"{time.time() - since:.0f} s after the start"

    def runs():
        def now():
            entry = run.service(run.SERVICE)
            return entry["state"], entry["pid"], sorted(p["ProcessId"] for p in run.under(run.DIR))
        before, end = now(), time.monotonic() + 40
        while time.monotonic() < end:
            time.sleep(2)
            if now() != before:
                return False, f"{before} and then {now()}"
        return before[0] == "RUNNING" and len(before[2]) == 2, f"{before[0]}, the same processes {before[2]} for 40 s"

    def program():
        found, others = run.sha(run.BIN), [p for p in seen if p not in (world.old, offered)]
        return world.hashes.get(found) == expected and not others, f"sha256 {found} is {world.hashes.get(found, 'unknown')}, seen since: {seen}"

    def version():
        said = c.neodesk("--version")
        return said == run.registry("Version") == expected, f"registry {run.registry('Version')}, the program says {said}"

    def recovery():
        now = c.recovery()
        delays = re.findall(r"Delay = (\d+)", now)
        return now == c.before["recovery"] and delays == ["5000", "10000", "30000"] and "TRUE" in now, f"restart after {delays} ms, also without a crash: {'TRUE' in now}"

    def lived_on():
        lines = log_lines("update-verify", since)
        return bool(lines) or all(kept.values()), f"at the first look {kept}; {len(lines)} lines of the updater since the start"

    def clean():
        left = {"service": run.service(run.WATCHER), "stage": run.STAGE.exists(), "record": (run.UPDATE / "trial.json").exists(),
                "processes": [p["CommandLine"] for p in run.under(run.UPDATE)]}
        rest = sorted(p.name for p in run.UPDATE.iterdir()) if run.UPDATE.exists() else []
        return not any(left.values()), f"{left}, the folder has {rest}"

    def rules():
        now = run.firewall()
        programs = [str(run.BIN), f"{run.STAGE}\\old\\neodesk.exe"]
        out = [line for line in now.splitlines() if " Outbound " in line]
        right = all(any(line.endswith(p) for line in out) for p in programs) if noted["firewall_rules"] == "1" else not now
        return now == c.before["firewall"] and right, f"-FirewallRules {noted['firewall_rules']}: {len(now.splitlines())} rules, {len(out)} of them outbound"

    def online():
        stamp = time.time()
        c.wait("the server hears from it", lambda: c.heard(stamp), 90)
        own = c.neodesk("--get-id").splitlines()[-1]
        return own == c.id, f"device {own}, online, heard from after {time.time() - stamp:.0f} s"

    def told():
        got = c.state()
        return got["state"] == state and (state != "failed" or got["reason"] == FAILED and c.failed() == world.new), got

    def says():
        lines = [line for line in log_lines("update-verify", since) if verdict in line]
        return bool(lines), lines[-1] if lines else f"no line with \"{verdict}\" since the start"

    print(f"{args.scenario}: cut at {noted['step']}, has to end with {expected}", flush=True)
    points.check("the update is over", ended)
    points.check("the settings survived", lambda: (had_settings, had_settings))
    points.check("the service runs", runs)
    points.check("the program is whole", program)
    points.check("version in the registry", version)
    points.check("recovery actions", recovery)
    points.check("the updater lived on", lived_on)
    points.check("nothing of the update is left", clean)
    points.check("firewall rules", rules)
    points.check("rights of the program", lambda: (run.rights(run.BIN) == c.before["rights"], run.rights(run.BIN)))
    points.check("same device, online", online)
    points.check("the console is told", told)
    points.check("verdict in the log", says)
    print(f"{args.scenario}: {'all points pass' if not points.failed else f'{points.failed} points fail'}", flush=True)
    return 1 if points.failed else 0


def rehearse(args):
    world = run.World(args.work, args.server)
    world.names()
    world.start_server()
    password = args.work / "admin"
    password.write_text(world.password)
    more = ["--work", str(args.work), "--password-file", str(password)]
    failed = []
    for scenario, *extra in (["A"], ["B", "--firewall-rules", "0"], ["C"], ["C", "--at", "restored", "--replace-device"]):
        name = " ".join([scenario, *extra])
        print(f"\n== {name}", flush=True)
        me = [sys.executable, str(Path(__file__).resolve())]
        if subprocess.run([*me, "prepare", scenario, "--address", "127.0.0.1", *extra, *more]).returncode:
            failed.append(name)
            continue
        since = time.time()
        killed = run.under(run.DIR)
        run.kill([p["ProcessId"] for p in killed])
        say(f"killed {len(killed)} processes for the power cut")
        if subprocess.run([*me, "check", scenario, "--since", str(since), *more]).returncode:
            failed.append(name)
    world.stop_server()
    print(f"\nfailed: {failed or 'none'}")
    return 1 if failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, does in (("prepare", prepare), ("check", check), ("rehearse", rehearse)):
        command = commands.add_parser(name)
        command.set_defaults(does=does)
        command.add_argument("--work", type=lambda p: Path(p).resolve(), required=True, help="the folder of build.sh")
        if name == "rehearse":
            command.add_argument("--server", type=lambda p: Path(p).resolve(), required=True)
            continue
        command.add_argument("scenario", choices=SCENARIOS)
        command.add_argument("--password-file", type=Path, required=True, help="the console password of admin")
        if name == "prepare":
            command.add_argument("--address", required=True, help="IP address of the machine with the server")
            command.add_argument("--at", choices=["restored"], help="C: cut once the old program is back, before it starts")
            command.add_argument("--firewall-rules", choices=["0", "1"], default="1", help="install.ps1 -FirewallRules")
            command.add_argument("--replace-device", action="store_true", help="delete this computer's device on the server first")
        else:
            command.add_argument("--since", type=float, help="when the power went, for a rehearsal; else the start of the computer")
    args = parser.parse_args()
    if getattr(args, "at", None) and args.scenario != "C":
        parser.error("--at is for C")
    return args.does(args)


if __name__ == "__main__":
    sys.exit(main())
