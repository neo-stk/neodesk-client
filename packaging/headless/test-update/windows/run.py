#!/usr/bin/env python3
"""Proves the updater of NeoDesk Headless on Windows: each case installs the
old version with install.ps1 and joins it to a real NeoDesk server on the same
computer. The Windows side of ../run.py, for a throwaway runner and as an
administrator only: it changes services, the firewall, the certificates the
computer trusts and its hosts file.

    windows/build.sh <work>
    python windows/run.py <work> --server <neodesk-server-windows-amd64.exe> [--part 1/3] [case ...]
    python windows/run.py <work> --server <neodesk-server-linux-amd64> --wsl <distribution> --playwright <node_modules/playwright-core>

The second one has the cases of a firewall and of a terminal. Windows' firewall
leaves traffic within the computer alone, so the server runs in WSL there.

"Killed" is TerminateProcess for every process of NeoDesk and of its updater at
the same moment, and Windows starts their services again by itself. That shows
every interrupted step, not a start of the computer nor what a disk loses of its
cache: a runner can't be switched off.
"""

import argparse
import ctypes
import hashlib
import http.server
import json
import os
import re
import secrets
import shutil
import ssl
import subprocess
import sys
import threading
import time
import traceback
import urllib.request
import winreg
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from run import OPTION, Console, seconds  # noqa: E402

SERVICE, WATCHER = "NeoDesk Headless", "NeoDesk Headless Update"
DIR = Path(os.environ["ProgramFiles"]) / SERVICE
BIN, UPDATE = DIR / "neodesk.exe", DIR / "update"
STAGE = UPDATE / "stage"
DATA = Path(os.environ["ProgramData"]) / SERVICE
SETTINGS, STEP = (Path(os.environ["ProgramData"]) / f"neodesk-update-test{end}" for end in (".json", "-step"))
HOSTS = Path(os.environ["SystemRoot"]) / "System32/drivers/etc/hosts"
# The ID server and the API have names of their own, so one can go alone
ID_NAME, API_NAME = "nd-id.test", "nd-api.test"
RELEASES = "https://localhost:8443"
FAST = {"first": 1, "every": 6, "settle": 4, "down": 25, "unregistered": 15, "probe": 40, "total": 70}
# The first look is at a random moment within `first`, so that is ten days: a
# case takes minutes
CALM = {"first": 864000, "every": 600}
# Owned by Administrators or SYSTEM, which alone have a right, and nothing from
# the folder above
PRIVATE = re.compile(r"O:(BA|SY)G:\S+?D:P(AI)?\(A;OICI;FA;;;SY\)\(A;OICI;FA;;;BA\)")


def sh(*args, check=True, timeout=60):
    done = subprocess.run([str(a) for a in args], capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL)
    out = done.stdout.decode(errors="replace").strip()
    if check and done.returncode:
        raise RuntimeError(f"{' '.join(map(str, args))[:300]}: exit {done.returncode} {out[-800:]} {done.stderr.decode(errors='replace')[-800:]}")
    return out


def ps(script, check=True, timeout=60):
    return sh("powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", "$ProgressPreference='SilentlyContinue'; " + script, check=check, timeout=timeout)


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def sc(*args):
    return sh("sc.exe", *args, check=False)


def service(name):
    """State, process ID and exit code as Windows has them; None without it."""
    out = sc("queryex", name)
    got = dict(line.split(":", 1) for line in out.splitlines() if ":" in line)
    got = {k.strip(): v.split() for k, v in got.items()}
    return {"state": got["STATE"][1], "pid": int(got["PID"][0])} if "STATE" in got else None


def processes():
    """Every neodesk.exe with its parent, path and arguments."""
    out = ps("@(Get-CimInstance Win32_Process -Filter \"Name='neodesk.exe'\" | Select-Object ProcessId, ParentProcessId, ExecutablePath, CommandLine) | ConvertTo-Json -Compress")
    got = json.loads(out or "[]")
    return got if isinstance(got, list) else [got]


def under(folder):
    return [p for p in processes() if (p["ExecutablePath"] or "").lower().startswith(str(folder).lower() + "\\")]


def kill(pids):
    """At the same moment, so none of them sees another go."""
    kernel = ctypes.windll.kernel32
    kernel.OpenProcess.restype = ctypes.c_void_p
    handles = [(pid, kernel.OpenProcess(0x100001, False, pid)) for pid in pids]
    for _, handle in handles:
        if handle:
            kernel.TerminateProcess(ctypes.c_void_p(handle), 137)
    for pid, handle in handles:
        if handle:
            ended = kernel.WaitForSingleObject(ctypes.c_void_p(handle), 10000) == 0
            kernel.CloseHandle(ctypes.c_void_p(handle))
            assert ended, f"process {pid} is still there"


def sddl(path):
    return ps(f"(Get-Acl -LiteralPath '{path}').Sddl")


def rights(path):
    """Owner and access list, without the group, which says nothing here."""
    return re.sub(r"G:.*?(?=D:)", "", sddl(path))


def registry(name):
    try:
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, rf"SOFTWARE\NeoDesk\{SERVICE}", 0, winreg.KEY_READ | winreg.KEY_WOW64_64KEY) as key:
            return winreg.QueryValueEx(key, name)[0]
    except FileNotFoundError:
        return None


def firewall():
    # Without a rule PowerShell ends with 1
    return ps(f"Get-NetFirewallRule -DisplayName '{SERVICE} Service', '{WATCHER}' -ErrorAction SilentlyContinue | Sort-Object Name | "
              "ForEach-Object { \"$($_.Name) $($_.Direction) $($_.Action) $($_.Enabled) $(($_ | Get-NetFirewallApplicationFilter).Program)\" }", check=False)


class BlockedOut:
    """A firewall that lets nothing out but what has a rule: NeoDesk's own, and
    every other program that runs now, or the runner would be lost."""

    GROUP = "NeoDesk update test"

    def __init__(self, world):
        # A program nobody made a rule for
        self.other, self.url = world.work / "blocked-curl.exe", f"{world.api}/api/health"
        shutil.copy(Path(os.environ["SystemRoot"]) / "System32/curl.exe", self.other)

    def gets_out(self):
        return subprocess.run([str(self.other), "-s", "-f", "--ssl-no-revoke", "-m", "8", "-o", "NUL", self.url], capture_output=True, timeout=30).returncode == 0

    def __enter__(self):
        assert self.gets_out(), "the server doesn't answer before the firewall closes"
        self.was = ps("(Get-NetFirewallProfile | ForEach-Object { \"Set-NetFirewallProfile -Name $($_.Name) -Enabled $($_.Enabled) -DefaultOutboundAction $($_.DefaultOutboundAction)\" }) -join '; '")
        # Should this process end before it opens the firewall again
        self.guard = subprocess.Popen(["powershell.exe", "-NoProfile", "-Command", f"Start-Sleep 900; {self.was}"],
                         creationflags=subprocess.DETACHED_PROCESS, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ps("$p = @(Get-Process | Where-Object { $_.Path -and $_.Name -ne 'neodesk' } | ForEach-Object Path) + "
           f"@('{sys.executable}', \"$env:SystemRoot\\System32\\svchost.exe\") | Sort-Object -Unique; "
           f"$p | ForEach-Object {{ New-NetFirewallRule -Group '{self.GROUP}' -DisplayName $_ -Program $_ -Direction Outbound -Action Allow | Out-Null }}; "
           "Set-NetFirewallProfile -All -Enabled True -DefaultOutboundAction Block", timeout=180)
        if self.gets_out():
            self.__exit__()
            raise AssertionError("the firewall lets a program without a rule out")
        return self

    def __exit__(self, *args):
        ps(f"{self.was}; Remove-NetFirewallRule -Group '{self.GROUP}'", timeout=180)
        self.guard.kill()


class World:
    """The server and the releases, there for all cases."""

    def __init__(self, work, server, distribution="", playwright=""):
        self.work, self.binary, self.process = work, server, None
        self.wsl = ["wsl.exe", "-d", distribution, "-u", "root", "--exec"] if distribution else []
        self.playwright, self.ip = playwright, "127.0.0.1"
        # Headless opens a shell only when it reaches its server over HTTPS
        self.api = f"{'https' if self.wsl else 'http'}://{API_NAME}:21121"
        if self.wsl:
            self.ip = sh(*self.wsl, "sh", "-c", "ip -4 -o addr show eth0 scope global | grep -oE 'inet [0-9.]+' | cut -d' ' -f2", timeout=120).split()[0]
        versions = sorted(p.name.removeprefix("neodesk-headless-").split("-windows-")[0] for p in (work / "packages").glob("*.zip"))
        self.old = next(v for v in versions if "-rc." in v)
        self.new = next(v for v in versions if "-rc." not in v)
        for version in versions:
            shutil.unpack_archive(work / "packages" / f"neodesk-headless-{version}-windows-x86_64.zip", work / "unpacked")
            # The one of this checkout, also with packages from an earlier run
            shutil.copy(HERE.parents[1] / "windows/install.ps1", self.package(version))
        self.hashes = {sha(self.package(self.old) / "neodesk.exe"): self.old, sha(self.package(self.new) / "neodesk.exe"): self.new,
                       sha(work / "broken.exe"): "broken", sha(work / "mute.exe"): "mute"}
        self.password = "Test-" + secrets.token_urlsafe(18) + "!7"
        self.asked = []

    def package(self, version):
        return self.work / "unpacked" / f"neodesk-headless-{version}-windows-x86_64"

    def names(self, **other):
        """Where the two names of the server lead to."""
        kept = [line for line in HOSTS.read_text().splitlines() if ".test" not in line]
        at = {ID_NAME: self.ip, API_NAME: self.ip, **{k.replace("_", "-") + ".test": v for k, v in other.items()}}
        HOSTS.write_text("\n".join(kept + [f"{ip} {name}" for name, ip in at.items()]) + "\n")
        sh("ipconfig", "/flushdns")

    def up(self):
        self.names()
        self.serve_releases()
        self.start_server()
        self.console = Console(self.page(), self.password)
        key = self.work / "server/id_ed25519.pub"
        self.key = sh(*self.wsl, "cat", "/srv/nd/id_ed25519.pub") if self.wsl else key.read_text().strip()
        made = self.console("POST", "/api/panel/tokens", {"name": f"update test {secrets.token_hex(3)}", "max_uses": 100, "kind": "rollout", "expires_in_seconds": 86400})
        self.token = made["data"]["token"]

    def page(self):
        """The console's address."""
        return f"https://{self.ip}:5443" if self.wsl else f"http://{self.ip}:3375"

    def start_server(self):
        folder = self.work / "server"
        folder.mkdir(exist_ok=True)
        env = {"DATA_DIR": str(folder / "data"), "API_HOST": "0.0.0.0", "INIT_ADMIN_USER": "admin", "INIT_ADMIN_PASS": self.password,
               "DEFAULT_ADMIN_PASSWORD": self.password, "NEODESK_COMPANION_AUTO_IMPORT": "off", "AGENT_BUILD_WORKER": "off",
               "LOGIN_RATE_LIMIT_MAX": "100000", "RATE_LIMIT_MAX": "1000000", "PANEL_READ_RATE_LIMIT_MAX": "1000000",
               "SIGNAL_RATE_LIMIT_PER_IP": "2000", "RELAY_SERVERS": ID_NAME, "ALWAYS_USE_RELAY": "Y"}
        log = open(folder / "server.log", "ab")
        command = [str(self.binary)]
        if self.wsl:
            # The server vouches for a browser's shell only over HTTPS
            env |= {"DATA_DIR": "/srv/nd/data", "HTTPS_ENABLED": "true", "HTTP_REDIRECT_HTTPS": "false", "RUSTDESK_API_TLS": "true", "HOST": "0.0.0.0",
                    "SSL_CERT_PATH": "/srv/nd/front.pem", "SSL_KEY_PATH": "/srv/nd/front.key"}
            inside = [sh(*self.wsl, "wslpath", str(f).replace("\\", "/")) for f in (self.binary, self.work / "front.pem", self.work / "front.key")]
            sh(*self.wsl, "sh", "-c", f"mkdir -p /srv/nd/data && cp '{inside[0]}' /srv/nd/server && cp '{inside[1]}' '{inside[2]}' /srv/nd/ && chmod 755 /srv/nd/server", timeout=120)
            command = [*self.wsl, "env", "-C", "/srv/nd", *(f"{k}={v}" for k, v in env.items()), "/srv/nd/server"]
        self.process = subprocess.Popen([*command, "-db", "db.sqlite3", "-key-file", "id_ed25519"],
                                        cwd=folder, env={**os.environ, **env}, stdout=log, stderr=log, stdin=subprocess.DEVNULL)
        end = time.monotonic() + 90
        while True:
            try:
                for url in (f"{self.api}/api/health", f"{self.page()}/api/auth/login-page"):
                    urllib.request.urlopen(url, timeout=3, context=ssl._create_unverified_context()).read()
                return
            except OSError:
                assert self.process.poll() is None and time.monotonic() < end, (folder / "server.log").read_text(errors="replace")[-3000:]
                time.sleep(0.5)

    def stop_server(self):
        self.process.kill()
        self.process.wait()

    def serve_releases(self):
        """Over HTTPS the computer trusts, as GitHub's."""
        key, cert = self.work / "front.key", self.work / "front.pem"
        # An authority the computer trusts and a certificate of its own from it:
        # NeoDesk takes no authority for a server
        ca, ca_key = self.work / "ca.pem", self.work / "ca.key"
        new = ("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "3")
        sh(*new, "-subj", "/CN=NeoDesk update test", "-keyout", ca_key, "-out", ca)
        sh(*new, "-subj", "/CN=localhost", "-CA", ca, "-CAkey", ca_key, "-addext", "basicConstraints=critical,CA:FALSE",
           "-addext", f"subjectAltName=DNS:localhost,DNS:{API_NAME},DNS:{ID_NAME}", "-keyout", key, "-out", cert)
        sh("certutil", "-addstore", "-f", "Root", ca)
        root, asked = (self.work / "releases").resolve(), self.asked

        class Files(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                file = (root / self.path.lstrip("/")).resolve()
                found = root in file.parents and file.is_file()
                data = file.read_bytes() if found else b""
                asked.append((time.time(), self.path))
                self.send_response(200 if found else 404)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            def handle_error(self, *args):
                """The updater hangs up once, then asks with Windows' certificates."""

        front = Server(("127.0.0.1", 8443), Files)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        front.socket = context.wrap_socket(front.socket, server_side=True, do_handshake_on_connect=False)
        threading.Thread(target=front.serve_forever, daemon=True).start()


class Computer:
    def __init__(self, world, release):
        self.world, self.release, self.log = world, release, []
        self.clean()
        self.settings(**CALM)
        self.install(self.world.old, "-Enroll", "-Server", f"{ID_NAME}:21116", "-Key", world.key, "-Api", world.api,
                     "-Token", world.token, "-ShellUser", os.environ["USERNAME"], "-FirewallRules", "1")
        self.neodesk("--option", OPTION, "N")
        self.id = self.neodesk("--get-id").splitlines()[-1]
        self.wait("the server has it", self.server_has_it, 90)
        self.wait("its version is in the registry", lambda: registry("Version") == world.old)
        self.before = {"recovery": self.recovery(), "rights": rights(BIN), "firewall": firewall(), "config": sc("qc", SERVICE)}
        assert "RESTART" in self.before["recovery"] and self.before["firewall"].count(str(BIN)) == 2, self.before

    def say(self, text):
        self.log.append(f"    {time.strftime('%H:%M:%S')} {text}")

    def wait(self, what, look, within=60):
        end = time.monotonic() + within
        while time.monotonic() < end:
            try:
                got = look()
            except (RuntimeError, ValueError, KeyError, OSError, subprocess.TimeoutExpired):
                got = None
            if got:
                return got
            time.sleep(0.3)
        raise AssertionError(f"not within {within} s: {what}\n{self.standing()}")

    # What the computer has

    def neodesk(self, *args, timeout=40):
        return sh(BIN, *args, timeout=timeout)

    def installed(self):
        """Which program is there: a version, broken or mute."""
        return self.world.hashes.get(sha(BIN), "unknown")

    def state(self):
        try:
            return json.loads((UPDATE / "state.json").read_text())
        except FileNotFoundError:
            return {"state": "idle"}

    def recovery(self):
        return sc("qfailure", SERVICE) + sc("qfailureflag", SERVICE)

    def server_has_it(self):
        device = self.world.console("GET", f"/api/devices/{self.id}")
        device = device.get("data", device)
        device = device.get("device", device)
        return device if device.get("online") else None

    def heard(self, stamp):
        device = self.server_has_it()
        return device and device.get("last_online") and seconds(device["last_online"]) >= stamp - 2

    def standing(self):
        logs = sorted((DATA / "log").rglob("*.log"), key=lambda p: p.stat().st_mtime)[-3:] if DATA.exists() else []
        records = {p.name: p.read_text(errors="replace") for p in UPDATE.glob("*.json")} if UPDATE.exists() else {}
        return "\n".join([f"services {service(SERVICE)} {service(WATCHER)}", f"program {self.installed() if BIN.exists() else 'none'}",
                          f"records {records}", f"settings {SETTINGS.read_text() if SETTINGS.exists() else 'none'}", f"processes {processes()}",
                          f"folder {[str(p.relative_to(DIR)) for p in DIR.rglob('*')] if DIR.exists() else []}"]
                         + [f"== {p}\n" + "\n".join(p.read_text(errors="replace").splitlines()[-30:]) for p in logs])

    # What the test does to it

    def script(self, version, *args, timeout=180):
        return sh("powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", self.world.package(version) / "install.ps1", *args, timeout=timeout)

    def install(self, version, *args):
        return self.script(version, *args)

    def clean(self):
        """No NeoDesk, whatever the case before left."""
        self.free()
        self.world.names()
        if self.world.process.poll() is not None:
            self.world.start_server()
        # The computer keeps its ID, so it needs its key: the server refuses
        # another one for it
        self.script(self.world.old, "-Uninstall", "-KeepData")
        shutil.rmtree(DATA / "log", ignore_errors=True)
        assert not DIR.exists() and not service(SERVICE) and not service(WATCHER), self.standing()
        SETTINGS.unlink(missing_ok=True)

    def settings(self, **more):
        text = json.dumps({"releases": f"{RELEASES}/{self.release}", **FAST, **more})
        temp = SETTINGS.with_suffix(".new")
        temp.write_text(text)
        os.replace(temp, SETTINGS)
        if "stop_at" not in more:
            STEP.unlink(missing_ok=True)

    def free(self):
        SETTINGS.unlink(missing_ok=True)
        STEP.unlink(missing_ok=True)

    def updates(self, value="Y", **settings):
        """The setting on, and the service started anew: it looks for a release
        soon after its start."""
        self.neodesk("--option", OPTION, value)
        self.settings(**settings)
        ps(f"Restart-Service '{SERVICE}'")

    def stopped_at(self, step, within=90):
        self.wait(f"it stops at {step}", lambda: STEP.read_text() == step, within)
        self.say(f"stopped at {step}: {self.installed()} is installed, {SERVICE} {service(SERVICE)}, updater {service(WATCHER)}")

    def kill_all(self, **settings):
        """Every process of NeoDesk and of the updater. `settings` hold once
        Windows starts their services again, five seconds later or more."""
        found = under(DIR)
        assert found, "nothing to kill"
        kill([p["ProcessId"] for p in found])
        self.settings(**settings)
        self.say("killed " + ", ".join(f"{p['ProcessId']} {(p['CommandLine'] or '').split('neodesk.exe')[-1].strip(chr(34) + ' ')}" for p in found))

    # What has to be true at the end

    def nothing_left(self):
        return not service(WATCHER) and not STAGE.exists() and not (UPDATE / "trial.json").exists() and not under(UPDATE)

    def ends(self, version, state="idle", within=120, reason=""):
        self.wait(f"{version} runs and nothing of the update is left", lambda: self.installed() == version and self.nothing_left()
                  and service(SERVICE)["state"] == "RUNNING", within)
        assert self.neodesk("--version") == version
        told = self.state()
        assert told["state"] == state and reason in told.get("reason", ""), f"the console is told {told}\n{self.standing()}"
        self.wait(f"the registry says {version}", lambda: registry("Version") == version, 30)
        after = {"recovery": self.recovery(), "rights": rights(BIN), "firewall": firewall(), "config": sc("qc", SERVICE)}
        for what, was in self.before.items():
            assert after[what] == was, f"{what} changed:\n{was}\n-->\n{after[what]}"
        assert registry("InstallKind") == "portable" and registry("FIREWALLRULES") == "1"
        pid, stamp = service(SERVICE)["pid"], time.time()
        self.wait("the server hears from it", lambda: self.heard(stamp), 90)
        assert service(SERVICE)["pid"] == pid, "the service restarted meanwhile"
        assert self.neodesk("--get-id").splitlines()[-1] == self.id, "another ID"
        self.say(f"ends with {version}: joined, registry {registry('Version')}, recovery, rights and firewall as before, console {json.dumps(told)}")

    def failed(self):
        file = UPDATE / "failed.json"
        return json.loads(file.read_text()) if file.exists() else ""

    def watcher_said(self, *words):
        """These, in this order, in what the updater wrote down."""
        log = "".join(p.read_text(errors="replace") for p in sorted((DATA / "log").rglob("*.log")) if "update-verify" in str(p))
        at = [log.find(word) for word in words]
        assert -1 not in at and at == sorted(at), f"{list(zip(words, at))}\n{log[-4000:]}"

    def on_trial(self, program=None):
        self.wait("the new version is on trial", lambda: self.installed() == (program or self.world.new)
                  and service(SERVICE)["state"] == "RUNNING" and service(WATCHER)["state"] == "RUNNING", 90)


CASES = {}
# The ones that need the server in WSL
WITH_WSL = []


def case(name, release="good", wsl=False):
    def note(run):
        CASES[name] = (release, run)
        if wsl:
            WITH_WSL.append(name)
        return run
    return note


@case("good-update")
def good(c):
    c.updates(stop_at="watched")
    c.stopped_at("watched")
    # The updater before anything is swapped
    config = sc("qc", WATCHER)
    for word in ("AUTO_START", "LocalSystem", f'"{STAGE}\\old\\neodesk.exe" --update-verify'):
        assert word in config, f"{word} is not in\n{config}"
    assert service(WATCHER)["state"] == "RUNNING" and c.installed() == c.world.old
    assert c.world.hashes[sha(STAGE / "old/neodesk.exe")] == c.world.old == c.world.hashes[sha(STAGE / "restore")]
    for folder in (UPDATE, STAGE, STAGE / "old", STAGE / "new"):
        closed = sddl(folder)
        assert PRIVATE.fullmatch(closed), f"{folder}: {closed}"
    c.say(f"the updater: automatic start, LocalSystem, {STAGE}\\old\\neodesk.exe; {closed}")
    c.say(f"the program: {rights(DIR)} {rights(BIN)}")
    c.settings()
    c.ends(c.world.new)
    assert not c.failed()


@case("setting-off")
def off(c):
    stamp = time.time()
    c.updates("N")
    time.sleep(20)
    c.ends(c.world.old)
    asked = [a for a in c.world.asked if a[0] > stamp]
    assert not asked, f"it looked for releases: {asked}"
    c.say("asked for no release in 20 s, with a look due every 6 s")


@case("does-not-start", "broken")
def broken(c):
    c.updates()
    c.wait("the new version failed", c.failed, 150)
    c.ends(c.world.old, "failed", reason="did not keep running")
    assert c.failed() == c.world.new
    stamp = time.time()
    time.sleep(16)
    packages = [a for a in c.world.asked if a[0] > stamp and a[1].endswith(".zip")]
    assert not packages, "the failed version was downloaded again"
    c.ends(c.world.old, "failed")


@case("new-version-at-fault", "mute")
def mute(c):
    """The new version runs and never registers, the old one does right away."""
    c.updates()
    c.on_trial("mute")
    c.wait("the new version failed", c.failed, 120)
    c.ends(c.world.old, "failed", reason="could not register, the one before could")
    c.watcher_said("the new version is not registered", f"{c.world.old} is back", f"Asked {c.world.old}: the new version could not register")


@case("registration-down")
def registration_down(c):
    """The API answers, the ID server is there for neither version: no mark."""
    c.updates(stop_at="watched")
    c.stopped_at("watched")
    c.world.names(nd_id="192.0.2.1")
    c.settings()
    c.wait("both were asked", lambda: c.state()["state"] == "rolled_back", 200)
    c.watcher_said("the new version is not registered", f"{c.world.old} is back", "neither version could register")
    assert c.installed() == c.world.old and not c.failed(), c.standing()
    c.say(f"registration down: {c.installed()} is back, console {json.dumps(c.state())}, no mark")
    c.world.names()
    c.ends(c.world.new, within=200)


@case("registration-refused")
def refused(c):
    """The server refuses the device whatever the version: no mark."""
    slow = {"unregistered": 600, "probe": 600, "total": 600}
    c.updates(stop_at="watched", **slow)
    c.stopped_at("watched")
    c.world.console("POST", f"/api/devices/{c.id}/ban", {"reason": "update test"})
    c.settings(**slow)
    c.wait("both were asked", lambda: c.state()["state"] == "rolled_back", 200)
    c.watcher_said("rejected: true", "the server refused the registration of the new version", f"{c.world.old} is back", "the server refuses this device")
    assert c.installed() == c.world.old and not c.failed(), c.standing()
    c.say(f"blocked: {c.installed()} is back, console {json.dumps(c.state())}, no mark")
    c.world.console("POST", f"/api/devices/{c.id}/unban", {})
    c.ends(c.world.new, within=200)


@case("server-away")
def away(c):
    c.updates(stop_at="watched")
    c.stopped_at("watched")
    c.world.stop_server()
    c.settings(**CALM)
    c.wait("the old version is back", lambda: c.state()["state"] == "rolled_back" and c.installed() == c.world.old, 200)
    assert not c.failed(), "the version was marked as failed"
    c.world.start_server()
    c.ends(c.world.old, "rolled_back", reason="could not be reached")
    # Not failed, so the next look installs it
    c.settings()
    ps(f"Restart-Service '{SERVICE}'")
    c.ends(c.world.new)


def killed(step, version, release="good", state="idle"):
    def run(c):
        c.updates(stop_at=step)
        c.stopped_at(step)
        # No look of its own afterwards: what is left has to settle by itself
        c.kill_all(**CALM)
        c.ends(getattr(c.world, version), state)
    case(f"killed-at-{step}", release)(run)


for at in ("staged", "backed_up", "watched", "stopped"):
    killed(at, "old")
for at in ("renamed", "committed"):
    killed(at, "new")
killed("restored", "old", "broken", "failed")


@case("killed-in-the-rollback", "broken")
def killed_rollback(c):
    """While the failed version is stopped and the old one not back yet."""
    c.updates(stop_at="renamed")
    c.stopped_at("renamed")
    c.settings(stop_at="stopped")
    c.stopped_at("stopped", 180)
    assert c.installed() == "broken"
    c.kill_all(**CALM)
    c.ends(c.world.old, "failed")


@case("killed-in-the-trial")
def killed_trial(c):
    c.updates(settle=30)
    c.wait("the new version is accepted, not settled", lambda: (UPDATE / "accepted.json").exists() and (UPDATE / "trial.json").exists(), 90)
    assert c.installed() == c.world.new
    c.kill_all(**CALM)
    c.ends(c.world.new, within=180)


@case("updater-killed-again-and-again", "mute")
def killed_often(c):
    c.updates()
    c.on_trial("mute")
    for _ in range(4):
        pid = c.wait("the updater runs", lambda: (service(WATCHER) or {}).get("pid"), 30)
        kill([pid])
        c.say(f"killed the updater, process {pid}")
        time.sleep(1)
    c.ends(c.world.old, "failed", within=200)


@case("held-by-a-scanner")
def held(c):
    """Somebody has the installed program open, and lets nobody replace it."""
    c.updates(stop_at="stopped")
    c.stopped_at("stopped")
    kernel = ctypes.windll.kernel32
    kernel.CreateFileW.restype = ctypes.c_void_p
    # Reads, and shares only reading
    handle = kernel.CreateFileW(str(BIN), 0x80000000, 1, None, 3, 0, None)
    assert handle not in (None, ctypes.c_void_p(-1).value), "it can't be opened"
    c.settings()
    time.sleep(12)
    assert c.installed() == c.world.old
    kernel.CloseHandle(ctypes.c_void_p(handle))
    c.say("held for 12 s")
    c.ends(c.world.new)
    c.watcher_said("is held, trying again")


@case("taken-by-a-scanner")
def taken(c):
    """The new program goes away right after the swap."""
    c.updates(stop_at="renamed")
    c.stopped_at("renamed")
    BIN.unlink()
    c.settings(**CALM)
    c.ends(c.world.old, "failed", within=180)


def by_hand(step, *args, name):
    """Somebody runs install.ps1 while an update is under way."""
    def run(c):
        c.updates(stop_at=step, settle=600, total=900)
        if step:
            c.stopped_at(step)
        else:
            c.on_trial()
            c.wait("a trial", lambda: (UPDATE / "trial.json").exists())
        watcher = service(WATCHER)
        assert watcher["state"] == "RUNNING" and STAGE.exists()
        # It stays where it is, and what is installed then looks for nothing
        c.settings(stop_at=step, settle=600, total=900, **CALM)
        began = time.monotonic()
        c.script(c.world.old, *args)
        c.say(f"install.ps1 {' '.join(args)} in {time.monotonic() - began:.0f} s, the updater was {watcher}")
        assert c.nothing_left(), c.standing()
        if "-Uninstall" in args:
            time.sleep(8)
            assert not DIR.exists() and not service(SERVICE) and not service(WATCHER) and not processes(), c.standing()
            assert registry("Version") is None and registry("InstallKind") is None and not firewall()
            c.say("nothing of NeoDesk is left: no service, folder, process, registry key or firewall rule")
            return
        time.sleep(8)
        looks = [line for file in sorted((DATA / "log/server").glob("*.log"), key=lambda p: p.stat().st_mtime)
                 for line in file.read_text(errors="replace").splitlines() if "first look for a new version" in line]
        c.say("the reinstalled version: " + looks[-1][:200])
        assert c.installed() == c.world.old and c.nothing_left(), c.standing()
        c.ends(c.world.old)
        assert not UPDATE.exists() or [p.name for p in UPDATE.iterdir()] in ([], ["lock"], ["state.json"], ["lock", "state.json"]), c.standing()
    case(name)(run)


by_hand("", name="install-by-hand-in-the-trial")
by_hand("watched", name="install-by-hand-before-the-swap")
by_hand("renamed", name="install-by-hand-after-the-rename")
by_hand("", "-Uninstall", "-KeepData", name="uninstall-in-the-trial")
by_hand("watched", "-Uninstall", "-KeepData", name="uninstall-before-the-swap")


@case("another-installer")
def another(c):
    """A package that is updated in another way writes another word."""
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, rf"SOFTWARE\NeoDesk\{SERVICE}", 0, winreg.KEY_WRITE | winreg.KEY_WOW64_64KEY) as key:
        winreg.SetValueEx(key, "InstallKind", 0, winreg.REG_SZ, "msi")
    stamp = time.time()
    c.updates()
    time.sleep(20)
    assert c.installed() == c.world.old and not [a for a in c.world.asked if a[0] > stamp], c.standing()
    c.say("InstallKind msi: no look for a release")
    # An install from before the word: its service starts exactly this program
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, rf"SOFTWARE\NeoDesk\{SERVICE}", 0, winreg.KEY_WRITE | winreg.KEY_WOW64_64KEY) as key:
        winreg.DeleteValue(key, "InstallKind")
    ps(f"Restart-Service '{SERVICE}'")
    c.wait("it updates without the word", lambda: c.installed() == c.world.new and c.nothing_left(), 120)
    c.say("no InstallKind, as from an older install.ps1: updated")


@case("fleet-task")
def fleet(c):
    flag = Path(os.environ["ProgramData"]) / "nd-update-test"
    shutil.rmtree(flag, ignore_errors=True)
    flag.mkdir()
    c.settings()
    ps(f"Restart-Service '{SERVICE}'")
    c.wait("the server hears from it", lambda: c.heard(time.time() - 5), 60)
    c.world.console("POST", "/api/automation/commands", {
        "device_id": c.id, "command_type": "shell",
        "payload": f"cmd /c \"echo x> {flag}\\began & ping -n 60 127.0.0.1 >nul & echo x> {flag}\\ended\""})
    c.wait("the task runs", lambda: (flag / "began").exists(), 90)
    c.neodesk("--option", OPTION, "Y")
    c.wait("the update waits", lambda: c.state()["state"] == "waiting", 55)
    assert not (flag / "ended").exists() and c.installed() == c.world.old, "the task was over before"
    c.say(f"a task runs: still {c.installed()}, console {json.dumps(c.state())}")
    c.wait("the task ended by itself", lambda: (flag / "ended").exists(), 90)
    c.ends(c.world.new, within=150)


def called_off():
    """How often the updater said it, in all logs of this case."""
    return sum(file.read_text(errors="replace").count("is called off") for file in (DATA / "log/server").glob("*.log"))


@case("firewall-without-the-updaters-rule", wsl=True)
def firewall_without(c):
    """Only the installed neodesk.exe may go out, as with the rules of an older
    install.ps1: called off before the swap, said once."""
    began = time.time()
    ps(f"Remove-NetFirewallRule -Name '{WATCHER} Outbound'")
    c.before["firewall"] = firewall()
    assert str(STAGE) not in c.before["firewall"]
    with BlockedOut(c.world):
        c.updates()
        c.wait("the update is called off", lambda: c.state()["state"] == "cannot_update", 150)
        pid, stamp, told = service(SERVICE)["pid"], time.time(), c.state()
        assert c.nothing_left() and told["reason"] == (f"the server answers NeoDesk, but not its updater: the firewall has to let {STAGE}\\old\\neodesk.exe out "
                                  "(install.ps1 -FirewallRules 1 adds the rule)"), c.standing()
        time.sleep(25)
        looks = [a for a in c.world.asked if a[0] > stamp]
        assert len(looks) > 1 and called_off() == 1, f"{looks}, said {called_off()} times\n{c.standing()}"
        assert service(SERVICE)["pid"] == pid and not (UPDATE / "trial.json").exists() and not c.failed(), c.standing()
        ps(f"Restart-Service '{SERVICE}'")
        time.sleep(20)
        assert called_off() == 1, "said again after a restart of the service"
        loads = [a for a in c.world.asked if a[0] > began and a[1].endswith(".zip")]
        assert len(loads) == 1, f"the package was downloaded {len(loads)} times"
        c.ends(c.world.old, "cannot_update", reason=told["reason"])
        c.say(f"{len(looks)} more looks and a restart: said once, one download, the service kept running")
        # What the reason says to do
        c.script(c.world.old, "-FirewallRules", "1")
        c.before["firewall"] = firewall()
        assert str(STAGE) in c.before["firewall"]
        c.ends(c.world.new, within=150)
        c.say("after install.ps1 -FirewallRules 1: updated")


@case("firewall-with-the-updaters-rule", wsl=True)
def firewall_with(c):
    assert f"{STAGE}\\old\\neodesk.exe" in c.before["firewall"], c.before["firewall"]
    with BlockedOut(c.world):
        c.updates()
        c.ends(c.world.new, within=150)
    assert not called_off()
    c.script(c.world.new, "-FirewallRules", "0")
    assert not firewall(), firewall()
    c.say("-FirewallRules 0 took all three rules away")


@case("firewall-with-the-rule-and-a-silent-version", "mute", wsl=True)
def firewall_silent(c):
    """The updater reaches the server, so a version that never registers is
    marked as failed and not taken for a server that is away."""
    with BlockedOut(c.world):
        c.updates()
        c.wait("the new version failed", c.failed, 200)
        c.ends(c.world.old, "failed", reason="could not register, the one before could")


@case("open-terminal", wsl=True)
def terminal(c):
    c.settings()
    ps(f"Restart-Service '{SERVICE}'")
    c.wait("the server hears from it", lambda: c.heard(time.time() - 5), 60)
    tick, password = Path(os.environ["PUBLIC"]) / "nd-tick.txt", c.world.work / "admin"
    tick.unlink(missing_ok=True)
    password.write_text(c.world.password)
    person = subprocess.Popen(["node", str(HERE.parent / "terminal.mjs"), c.world.playwright, c.world.page(), str(password), c.id, "50", str(tick)],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env={**os.environ, "BROWSER_CHANNEL": "chrome"})
    try:
        c.wait("the shell counts", lambda: person.poll() is not None or tick.exists(), 60)
        assert tick.exists(), person.communicate()[0]
        c.neodesk("--option", OPTION, "Y")
        c.wait("the update waits", lambda: c.state()["state"] == "waiting", 40)
        first = int(tick.read_text())
        time.sleep(12)
        ticks = int(tick.read_text())
        assert c.installed() == c.world.old and ticks >= first + 8, f"the terminal stood still: {first} {ticks}"
        c.say(f"terminal open: still {c.installed()}, console {json.dumps(c.state())}, the shell counted {first} -> {ticks}")
    finally:
        out = person.communicate(timeout=120)[0]
    assert "lost" not in out, out
    c.say("the person closed the terminal")
    c.ends(c.world.new, within=150)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("work", type=Path)
    parser.add_argument("cases", nargs="*")
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--part", default="1/1", help="which part of the cases, 2/3 for every third from the second")
    parser.add_argument("--wsl", default="", help="the WSL distribution the server runs in, for the cases that need it")
    parser.add_argument("--playwright", default="", help="node_modules/playwright-core, for the terminal")
    args = parser.parse_args()
    world = World(args.work.resolve(), args.server.resolve(), args.wsl, args.playwright)
    world.up()
    part, parts = map(int, args.part.split("/"))
    ours = [name for name in CASES if (name in WITH_WSL) == bool(args.wsl)]
    wanted = args.cases or ours[part - 1::parts]
    passed = []
    for name in wanted:
        release, run = CASES[name]
        began, c = time.monotonic(), None
        try:
            c = Computer(world, release)
            run(c)
            result = "PASS"
        except Exception as err:
            result = "FAIL " + (str(err) if isinstance(err, AssertionError) and str(err) else traceback.format_exc())
            if c and name == "registration-refused":
                world.console("POST", f"/api/devices/{c.id}/unban", {})
        passed.append(result == "PASS")
        print(f"{result.splitlines()[0][:200]} {name} ({time.monotonic() - began:.0f} s)", *(c.log if c else []), sep="\n", flush=True)
        if result != "PASS":
            print(result, flush=True)
    print(f"\n{sum(passed)} of {len(passed)} cases passed")
    return 0 if all(passed) else 1


if __name__ == "__main__":
    sys.exit(main())
