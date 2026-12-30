#!/usr/bin/env python3
"""Proves the updater of NeoDesk Headless: each case is a computer of its own
(a container with systemd) that is joined to a real NeoDesk server.

    packaging/headless/test-update/build.sh <work>
    packaging/headless/test-update/image.sh nd-update-test
    packaging/headless/test-update/run.py <work> [--jobs 4] [--playwright <node_modules/playwright>] [case ...]
    packaging/headless/test-update/run.py <work> --clean

The network has no way out, and github.com leads to front.py, which writes
down who asks: no case may, or it would install the published version. "Power
loss" is SIGKILL to every process of the container and a start of it; that
shows every interrupted step, not what a disk loses of its cache. The case
released-reads-newer-data wants the published package in <work>/released.
"""

import argparse
import base64
import concurrent.futures
import http.cookiejar
import json
import os
import secrets
import ssl
import subprocess
import sys
import threading
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
NET, SERVER, FRONT = "hsu-net", "hsu-srv", "hsu-front"
SERVER_IMAGE = os.environ.get("ND_SERVER_IMAGE", "ghcr.io/neo-stk/neodesk:4.3.4")
OPTION = "allow-headless-auto-update"
FAST = {"first": 1, "every": 6, "settle": 4, "down": 15, "unregistered": 12, "probe": 25, "total": 30}
STAGE, DATA = "/usr/bin/.neodesk-update", "/var/lib/neodesk-update"
WATCHER = "neodesk-update-verify"


def sh(*args, check=True, data=None, timeout=90):
    done = subprocess.run(args, input=data, capture_output=True, timeout=timeout)
    out = done.stdout.decode(errors="replace").strip()
    if check and done.returncode:
        raise RuntimeError(f"{' '.join(args)[:200]}: {out[-500:]} {done.stderr.decode(errors='replace')[-500:]}")
    return out


def address(name):
    return sh("docker", "inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", name)


class Console:
    """The console's API, signed in as its first administrator."""

    def __init__(self, base, password):
        self.base, self.csrf, self.lock = base, None, threading.Lock()
        self.open = urllib.request.build_opener(
            urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
            urllib.request.HTTPSHandler(context=ssl._create_unverified_context())).open
        self.csrf = self.token(self("GET", "/api/auth/login-page"))
        self("POST", "/api/auth/login", {"username": "admin", "password": password})
        self.csrf = self.token(self("GET", "/api/console/bootstrap"))

    @staticmethod
    def token(answer):
        return answer.get("csrf_token") or answer.get("csrfToken")

    def __call__(self, method, path, body=None):
        headers = {"Accept": "application/json", "Content-Type": "application/json"}
        if self.csrf:
            headers["X-CSRF-Token"] = self.csrf
        data = None if body is None else json.dumps(body).encode()
        with self.lock:
            try:
                answer = self.open(urllib.request.Request(self.base + path, data, headers, method=method), timeout=30)
            except urllib.error.HTTPError as err:
                raise RuntimeError(f"{method} {path}: {err.code} {err.read()[:300]}") from None
            return json.loads(answer.read() or b"{}")


class Computer:
    def __init__(self, world, case):
        # An address goes to the next container once this one is gone
        self.world, self.name, self.log, self.began = world, f"hsu-{case}", [], time.time()
        sh("docker", "rm", "-f", self.name, check=False)
        sh("docker", "run", "-d", "--name", self.name, "--hostname", self.name, "--network", NET, "--privileged",
           "--cgroupns", "private", "--tmpfs", "/run", "--tmpfs", "/run/lock", world.image, "/sbin/init")
        self.booted()
        sh("docker", "cp", str(world.work / "front/ca.pem"), f"{self.name}:/usr/local/share/ca-certificates/test.crt")
        self("update-ca-certificates >/dev/null 2>&1; mkdir -p /etc/neodesk")

    def __call__(self, script, check=True, timeout=90):
        return sh("docker", "exec", self.name, "sh", "-c", script, check=check, timeout=timeout)

    def say(self, text):
        self.log.append(f"    {time.strftime('%H:%M:%S')} {text}")

    def wait(self, what, look, within=60):
        end = time.monotonic() + within
        while time.monotonic() < end:
            try:
                got = look()
            except (RuntimeError, ValueError, KeyError, subprocess.TimeoutExpired):
                got = None
            if got:
                return got
            time.sleep(0.4)
        raise AssertionError(f"not within {within} s: {what}\n{self.standing()}")

    def booted(self):
        self.wait("systemd is up", lambda: self("systemctl is-system-running", check=False) in ("running", "degraded"))

    # What the computer has

    def version(self):
        return self("neodesk --version")

    def state(self):
        return json.loads(self(f"cat {DATA}/state.json 2>/dev/null || echo '{{\"state\":\"idle\"}}'"))

    def running(self):
        """The version the service runs, from its own program file."""
        return self("p=$(systemctl show neodesk -p MainPID --value); [ $p -gt 0 ] && /proc/$p/exe --version", check=False)

    def new_unit(self):
        return "unit of the new version" in self("cat /etc/systemd/system/neodesk.service")

    def standing(self):
        return self(
            f"echo version $(neodesk --version); systemctl show neodesk {WATCHER} -p Id,ActiveState,SubState,NRestarts; "
            f"for f in {DATA}/*.json; do echo \"$f $(cat $f)\"; done; ls -R {STAGE}; "
            f"journalctl -u neodesk -u {WATCHER} --no-pager | tail -15; "
            "tail -n 25 $(ls -t /root/.local/share/logs/*/server/*.log /root/.local/share/logs/*/update-verify/*.log 2>/dev/null | head -2)",
            check=False)

    def server_took_it(self):
        """The ID server's word that this device registered since `self.mark`."""
        device = self.world.console("GET", f"/api/devices/{self.id}")
        device = device.get("data", device)
        device = device.get("device", device)
        return device if device.get("online") else None

    def looked_for_releases(self, since=0):
        return [a for a in self.world.asked() if a["from"] == address(self.name)
                and a["host"] == "releases.test" and a["at"] > max(self.began, since)]

    # What the test does to it

    def settings(self, **more):
        text = json.dumps({"releases": f"https://releases.test/{self.release}", **FAST, **more})
        self(f"cat > /etc/neodesk/update-test.json <<'E'\n{text}\nE")

    def install(self, release, api):
        """The old version from its portable package, joined to the server."""
        self.release = release
        self.settings()
        package = f"neodesk-headless-{self.world.old}"
        sh("docker", "cp", f"{self.world.work}/packages/{package}-linux-{os.uname().machine}.tar.gz", f"{self.name}:/p.tar.gz")
        self(f"tar -xzf /p.tar.gz -C /tmp && /tmp/{package}/install.sh >/dev/null && rm -rf /p.tar.gz /tmp/{package}")
        self.wait("the service runs", lambda: self("systemctl is-active neodesk"))
        self.wait("it has an ID", lambda: self("neodesk --get-id | tail -1").isdigit())
        joined = self(f"neodesk --enroll --server {SERVER}:21116 --key '{self.world.key}' --api {api} "
                      f"--token '{self.world.token}' --shell-user ops 2>&1")
        self.say("joined: " + joined.splitlines()[-1][:120])
        self.id = self("neodesk --get-id | tail -1")
        self.wait("the server has it", self.server_took_it)

    def policy(self, value):
        self(f"neodesk --option {OPTION} {value}")

    def stopped_at(self, step):
        self.wait(f"it stops at {step}", lambda: self("cat /run/neodesk-update-test-step") == step)
        self.say(f"stopped at {step}: version {self.version()}, watcher {self(f'systemctl is-enabled {WATCHER}', check=False) or 'absent'}")

    def power_loss(self, **settings):
        """SIGKILL to everything, and a boot. `settings` hold from the boot on."""
        sh("docker", "kill", "-s", "KILL", self.name)
        self.wait("it is off", lambda: sh("docker", "inspect", "-f", "{{.State.Running}}", self.name) == "false")
        text = json.dumps({"releases": f"https://releases.test/{self.release}", **FAST, **settings})
        file = self.world.work / f"{self.name}.json"
        file.write_text(text)
        sh("docker", "cp", str(file), f"{self.name}:/etc/neodesk/update-test.json")
        sh("docker", "start", self.name)
        self.booted()

    def kill_service(self, unit="neodesk", **settings):
        """kill -9 of every process of the unit, while the computer runs on.
        `settings` hold when systemd starts it again, five seconds later: until
        then the step it stopped at has to stay the one."""
        # `systemctl kill` reaches only the main process in some containers
        procs = f"/sys/fs/cgroup/system.slice/{unit}.service/cgroup.procs"
        before = self(f"cat {procs}").split()
        self(f"kill -9 {' '.join(before)}", check=False)
        left = self(f"for p in {' '.join(before)}; do [ -d /proc/$p ] && ! grep -q '^State:.Z' /proc/$p/status && echo $p; done", check=False)
        assert not left, f"still there: {left}"
        self.settings(**settings)
        self.say(f"kill -9 of all {len(before)} processes of {unit}")

    # What has to be true at the end

    def ends(self, version, state="idle", unit_new=None, within=60, reason=""):
        def settled():
            return (self(f"[ ! -e {DATA}/trial.json ] && [ ! -e {STAGE} ] && [ ! -e /etc/systemd/system/{WATCHER}.service ] && echo y")
                    and self.running() == version)
        self.wait(f"{version} runs and nothing of the update is left", settled, within)
        assert self.version() == version, self.version()
        told = self.state()
        assert told["state"] == state and reason in told.get("reason", ""), f"the console is told {told}"
        assert self.new_unit() == (version == self.world.new if unit_new is None else unit_new), "the wrong unit"
        assert not self(f"ls /etc/systemd/system/multi-user.target.wants | grep verify", check=False)
        assert not self("ls -A /etc/systemd/system | grep nd-new", check=False)
        self.joined_since_now()
        self.say(f"ends with {version}, joined, unit {'new' if self.new_unit() else 'old'}, console: {json.dumps(told)}")

    def joined_since_now(self):
        """The server hears from it now: the registration it had is taken as gone."""
        pid = self("systemctl show neodesk -p MainPID --value")
        stamp = time.time()
        self.wait("the server hears from it", lambda: self.world.heard(self, stamp), 90)
        assert self("systemctl show neodesk -p MainPID --value") == pid, "the service restarted meanwhile"

    def watcher_said(self, *words):
        """These, in this order, in what the watcher wrote down."""
        log = self("cat /root/.local/share/logs/*/update-verify/*.log")
        at = [log.find(word) for word in words]
        assert -1 not in at and at == sorted(at), f"{list(zip(words, at))}\n{log[-3000:]}"
        for line in log.splitlines():
            if any(word in line for word in words):
                self.say("watcher: " + line.split("] ", 2)[-1][:230])

    def failed(self):
        return self(f"cat {DATA}/failed.json 2>/dev/null", check=False).strip('"')


class World:
    def __init__(self, work, image):
        self.work, self.image = work, image
        packages = sorted(p.name for p in (work / "packages").glob("*.tar.gz"))
        versions = [p.removeprefix("neodesk-headless-").split("-linux-")[0] for p in packages]
        self.old = next(v for v in versions if "-rc." in v)
        self.new = next(v for v in versions if "-rc." not in v)

    def up(self):
        front = self.work / "front"
        front.mkdir(exist_ok=True)
        password = front / "admin"
        if not password.exists():
            password.touch(0o600)
            password.write_text("Test-" + secrets.token_urlsafe(18) + "!7")
        if not (front / "front.pem").exists():
            names = "DNS:desk.test,DNS:releases.test,DNS:github.com,DNS:api.github.com,DNS:objects.githubusercontent.com"
            sh("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=update test",
               "-addext", f"subjectAltName={names}", "-keyout", str(front / "key.pem"), "-out", str(front / "ca.pem"))
            # The server reads it as an account of its own
            (front / "key.pem").chmod(0o644)
            (front / "front.pem").write_text((front / "key.pem").read_text() + (front / "ca.pem").read_text())
        if sh("docker", "network", "inspect", NET, "-f", "{{.Internal}}", check=False) != "true":
            sh("docker", "network", "create", "--internal", NET)
        if sh("docker", "inspect", "-f", "{{.State.Running}}", SERVER, check=False) != "true":
            sh("docker", "rm", "-f", SERVER, check=False)
            env = {"API_HOST": "0.0.0.0", "INIT_ADMIN_USER": "admin", "INIT_ADMIN_PASS": password.read_text(),
                   "DEFAULT_ADMIN_PASSWORD": password.read_text(), "NEODESK_COMPANION_AUTO_IMPORT": "off", "AGENT_BUILD_WORKER": "off",
                   "LOGIN_RATE_LIMIT_MAX": "100000", "RATE_LIMIT_MAX": "1000000", "PANEL_READ_RATE_LIMIT_MAX": "1000000",
                   "RELAY_SERVERS": SERVER, "ALWAYS_USE_RELAY": "Y", "TRUST_PROXY": "Y",
                   "TRUSTED_PROXIES": sh("docker", "network", "inspect", NET, "-f", "{{(index .IPAM.Config 0).Subnet}}"),
                   "HTTPS_ENABLED": "true", "HTTP_REDIRECT_HTTPS": "false", "SSL_CERT_PATH": "/ssl/ca.pem", "SSL_KEY_PATH": "/ssl/key.pem", "SIGNAL_RATE_LIMIT_PER_IP": "2000"}
            file = front / "server.env"
            file.touch(0o600)
            file.write_text("".join(f"{k}={v}\n" for k, v in env.items()))
            sh("docker", "run", "-d", "--name", SERVER, "--hostname", SERVER, "--network", NET, "--env-file", str(file),
               "-v", f"{front}/key.pem:/ssl/key.pem:ro", "-v", f"{front}/ca.pem:/ssl/ca.pem:ro", SERVER_IMAGE)
        end = time.monotonic() + 60
        while True:
            try:
                for url in (f"http://{address(SERVER)}:21121/api/health", f"https://{address(SERVER)}:5443/health"):
                    urllib.request.urlopen(url, timeout=3, context=ssl._create_unverified_context()).read()
                break
            except OSError:
                if time.monotonic() > end:
                    raise
                time.sleep(0.5)
        sh("docker", "rm", "-f", FRONT, check=False)
        (front / "front.log").unlink(missing_ok=True)
        aliases = [x for name in ("desk.test", "releases.test", "github.com", "api.github.com", "objects.githubusercontent.com")
                   for x in ("--network-alias", name)]
        sh("docker", "run", "-d", "--name", FRONT, "--network", NET, *aliases, "-v", f"{HERE}:/t:ro",
           "-v", f"{self.work}/releases:/releases:ro", "-v", f"{front}:/log", self.image, "python3", "/t/front.py", SERVER)
        # Over HTTPS: the server vouches for a browser's shell only there
        self.console = Console(f"https://{address(SERVER)}:5443", password.read_text())
        self.key = sh("docker", "exec", SERVER, "cat", "/opt/neodesk/data/id_ed25519.pub")
        made = self.console("POST", "/api/panel/tokens", {"name": f"update test {secrets.token_hex(3)}", "max_uses": 100, "kind": "rollout", "expires_in_seconds": 86400})
        self.token = made["data"]["token"]

    def heard(self, computer, stamp):
        device = computer.server_took_it()
        heard = device and device.get("last_online")
        return heard and seconds(heard) >= stamp - 2

    def database(self, query):
        return sh("docker", "exec", SERVER, "sqlite3", "-cmd", ".timeout 9000", "/opt/neodesk/data/db_v2.sqlite3", query)

    def update_now(self, computer, task=""):
        """The command behind the console's "Update now", and the device's
        answer. It goes straight into the queue: the published servers take
        no such command over their API yet. The first heartbeat of the service
        brings it, after `task`."""
        computer("systemctl stop neodesk")
        if task:
            self.console("POST", "/api/automation/commands", {"device_id": computer.id, "command_type": "shell", "payload": task})
        number = self.database(
            "INSERT INTO device_telemetry_commands (device_id, command, args, status, expires_at) "
            f"VALUES ('{computer.id}', 'update_now', '{{}}', 'pending', datetime('now', '+10 minutes')); SELECT last_insert_rowid()")
        computer("systemctl start neodesk")
        answer = lambda: self.database(
            f"SELECT status || ' ' || result FROM device_telemetry_commands WHERE id = {number} AND status <> 'pending'")
        status, result = computer.wait("the device answers", answer, 90).split(" ", 1)
        computer.say(f"update_now: {status} {result}")
        return status, json.loads(result)

    def asked(self):
        log = self.work / "front/front.log"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []


def seconds(text):
    import datetime
    if isinstance(text, (int, float)):
        return text / 1000 if text > 1e11 else text
    text = text.replace("Z", "+00:00").replace(" ", "T", 1)
    at = datetime.datetime.fromisoformat(text)
    return (at if at.tzinfo else at.replace(tzinfo=datetime.timezone.utc)).timestamp()


CASES = {}
# Needs a server that sends the option, which the published ones don't yet
NOT_ALLOWED = "server-not-allowed"


def case(name, release="good", api="https://desk.test"):
    def note(run):
        CASES[name] = (release, api, run)
        return run
    return note


@case("policy-on-good-update")
def good(c):
    c.policy("Y")
    c.ends(c.world.new)
    assert not c.failed()


@case("policy-off")
def off(c):
    time.sleep(15)
    c.ends(c.world.old)
    mine = c.looked_for_releases()
    assert not mine, f"it looked for releases: {mine}"
    c.say("asked for no release in 15 s, with a look due every 6 s")


@case("does-not-start", "broken")
def broken(c):
    c.policy("Y")
    c.wait("a trial of the new version", lambda: c("cat " + DATA + "/trial.json"))
    c.wait("the new version failed", c.failed)
    c.ends(c.world.old, "failed", reason="did not keep running")
    assert c.failed() == c.world.new
    failed = time.time()
    time.sleep(14)
    c.ends(c.world.old, "failed")
    packages = [a for a in c.looked_for_releases(failed) if a["path"].endswith(".tar.gz")]
    assert not packages, "the failed version was downloaded again"
    c.say("two more looks: the failed version is not tried again")


@case("new-version-at-fault", "mute")
def mute(c):
    """The new version never registers, and the old one does right away."""
    c.policy("Y")
    c.wait("the new version failed", c.failed, 90)
    c.ends(c.world.old, "failed", reason="could not register, the one before could")
    assert c.failed() == c.world.new
    c.watcher_said("the new version is not registered", f"{c.world.old} is back", f"Asked {c.world.old}: the new version could not register")
    c.say("rolled back first, then the old version registered: marked failed")


@case("updater-cut-off")
def cut_off(c):
    """The service reaches the server and the updater's own program doesn't, as
    behind a firewall that goes by the program: called off before the swap,
    said once."""
    dropin = f"/etc/systemd/system/{WATCHER}.service.d"
    c(f"mkdir {dropin} && printf '[Service]\\nPrivateNetwork=yes\\n' > {dropin}/cut.conf")
    pid, began = c("systemctl show neodesk -p MainPID --value"), time.time()
    c.policy("Y")
    c.wait("the update is called off", lambda: c.state()["state"] == "cannot_update", 90)
    time.sleep(20)
    said = lambda: int(c("cat /root/.local/share/logs/*/server/*.log | grep -c 'is called off'", check=False))
    looks = [a["path"] for a in c.looked_for_releases(began)]
    assert said() == 1 and sum(p.endswith(".tar.gz") for p in looks) == 1 and len(looks) > 5, f"said {said()} times, {looks}"
    assert c("systemctl show neodesk -p MainPID --value") == pid and not c.failed(), c.standing()
    c.ends(c.world.old, "cannot_update", reason=f"the firewall has to let {STAGE}/old/neodesk out")
    c("systemctl restart neodesk")
    time.sleep(14)
    assert said() == 1, "said again after a restart of the service"
    c.say(f"{len(looks)} requests, one of them the package; said once, also after a restart")
    # A day later: tried again, which is no news for the log
    note = f"{DATA}/called-off.json"
    a_day_later = f"python3 -c 'import json; n = json.load(open(\"{note}\")); n[\"at\"] -= 86400; json.dump(n, open(\"{note}\", \"w\"))'"
    c(a_day_later)
    first = json.loads(c(f"cat {note}"))["at"]
    c("systemctl restart neodesk")
    c.wait("it is tried again and called off", lambda: json.loads(c(f"cat {note}"))["at"] > first, 90)
    c.ends(c.world.old, "cannot_update", reason="the firewall has to let")
    assert said() == 1, "said again a day later"
    c.say("a day later: tried again and called off, not said again")
    # Somebody opened the firewall meanwhile
    c(f"rm -r {dropin} && systemctl daemon-reload")
    c(a_day_later)
    c("systemctl restart neodesk")
    c.ends(c.world.new)


@case("registration-down")
def registration_down(c):
    """The API answers over HTTPS, the ID server is there for neither version."""
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    # Only the ID server has this name for the computer, the API is desk.test
    c(f"echo '127.0.0.9 {SERVER}' >> /etc/hosts")
    c.settings()
    c.wait("the new version is on trial", lambda: c.running() == c.world.new)
    c.wait("both were asked", lambda: c.state()["state"] == "rolled_back", 100)
    c.watcher_said("server: true", "the new version is not registered", f"{c.world.old} is back", "neither version could register")
    assert c.running() == c.world.old and not c.failed(), c.standing()
    assert c("curl -s https://desk.test/api/health"), "the API doesn't answer"
    c.say(f"registration down: {c.running()} runs, console: {json.dumps(c.state())}, failed mark: none")
    c("sed '/^127.0.0.9/d' /etc/hosts > /tmp/hosts && cat /tmp/hosts > /etc/hosts")
    c.ends(c.world.new, within=150)


@case("loop-restarts-in-trial")
def loop_restarts(c):
    """The loop that registers is made to start again while the new version is
    on trial: only the server's answer to a registration counts."""
    slow = {"unregistered": 600, "total": 600}
    c.settings(stop_at="watched", **slow)
    c.policy("Y")
    c.stopped_at("watched")
    c(f"echo '127.0.0.9 {SERVER}' >> /etc/hosts")
    c.settings(**slow)
    c.wait("the new version is on trial", lambda: c.running() == c.world.new)
    service = c("systemctl show neodesk -p MainPID --value")
    c.wait("the settings answer", lambda: c("neodesk --option disable-udp Y >/dev/null; neodesk --option disable-udp | tail -1") == "Y")
    time.sleep(5)
    words = c(f"ls {DATA}")
    assert "accepted" not in words and "rejected" not in words and "trial" in words, words
    c.say(f"restarted without the ID server: {words.split()}")
    c("sed '/^127.0.0.9/d' /etc/hosts > /tmp/hosts && cat /tmp/hosts > /etc/hosts")
    c("neodesk --option disable-udp N")
    restarts = int(c("cat /root/.local/share/logs/*/server/*.log | grep -c 'server restart'"))
    assert restarts >= 2, f"{restarts} restarts of the loop"
    c.ends(c.world.new, within=90)
    assert c("systemctl show neodesk -p MainPID --value") == service, "the service restarted"
    c.say(f"{restarts} restarts of the loop in the same service, then the server took it")


@case("registration-refused", api=f"http://{SERVER}:21121")
def registration_refused(c):
    """The server says no to the device, here because an administrator blocked
    it: to the new version and to the old one, so neither is at fault. Its
    refusals are never about a version, so only a unit test has that case.
    The API has no HTTPS: updates go by the address the Companion's use."""
    # No clock may decide here
    slow = {"unregistered": 600, "probe": 600, "total": 600}
    c.settings(stop_at="watched", **slow)
    c("systemctl restart neodesk")
    c.policy("Y")
    c.stopped_at("watched")
    c.world.console("POST", f"/api/devices/{c.id}/ban", {"reason": "update test"})
    c.settings(**slow)
    c.wait("both were asked", lambda: c.state()["state"] == "rolled_back")
    c.watcher_said("rejected: true", "the server refused the registration of the new version", f"{c.world.old} is back", "the server refuses this device")
    assert c.running() == c.world.old and not c.failed(), c.standing()
    c.say(f"blocked: {c.running()} runs, console: {json.dumps(c.state())}, failed mark: none")
    c.world.console("POST", f"/api/devices/{c.id}/unban", {})
    c.ends(c.world.new, within=150)


@case("server-away")
def away(c):
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    sh("docker", "network", "disconnect", NET, c.name)
    c.settings(every=600, first=864000)
    c.wait("the new version is on trial", lambda: c.running() == c.world.new)
    c.wait("the old version is back", lambda: c.running() == c.world.old and c.state()["state"] == "rolled_back")
    assert not c.failed(), "the version was marked as failed"
    c.say(f"server away: back to {c.version()}, console: {json.dumps(c.state())}, failed mark: none")
    sh("docker", "network", "connect", NET, c.name)
    c.ends(c.world.old, "rolled_back", reason="could not be reached")
    # Not failed, so the next look installs it
    c.settings()
    c("systemctl restart neodesk")
    c.ends(c.world.new)


def fill(folder):
    """Leaves no room for a single file there."""
    return f"dd if=/dev/zero of={folder}/fill bs=64k 2>/dev/null; dd if=/dev/zero of={folder}/fill2 bs=4k 2>/dev/null; ! echo x > {folder}/probe; rm -f {folder}/probe"


@case("full-var", "broken")
def full_var(c):
    """/var takes nothing any more once the new version is about to come."""
    c(f"mkdir -p -m 700 {DATA} && mount -t tmpfs -o size=256k,mode=700 tmpfs {DATA}")
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    c(fill(DATA))
    c.say("/var is full: " + c(f"df --output=size,avail {DATA} | tail -1 | xargs"))
    c.settings()
    c.ends(c.world.old, "failed", within=90, reason="did not keep running")
    assert c.failed() == c.world.new
    c.watcher_said("goes back to", "The way back isn't noted: No space left on device", f"{c.world.old} is back")


@case("full-disk", "broken")
def full_disk(c):
    """The program and /var lie on one disk, and what filled it takes every
    byte that gets free: there is no room for a copy of the backup."""
    c("mkdir /t && mount -t tmpfs -o size=$(( $(du -sm /usr/bin | cut -f1) + 180 ))m,mode=755 tmpfs /t && cp -a /usr/bin/. /t/ && "
      f"mkdir -m 700 /t/.var && mount --move /t /usr/bin && mkdir -p -m 700 {DATA} && mount --bind /usr/bin/.var {DATA}")
    c.settings(stop_at="watched")
    c("systemctl restart neodesk")
    c.policy("Y")
    c.stopped_at("watched")
    c(fill("/usr/bin"))
    sh("docker", "exec", "-d", c.name, "sh", "-c", "while [ ! -e /tmp/enough ]; do cat /dev/zero >> /usr/bin/fill3; sleep 0.1; done 2>/dev/null")
    c.say("the disk is full: " + c("df -m --output=size,avail /usr/bin | tail -1 | xargs"))
    c.settings()
    c.wait("the old version is back", lambda: c.running() == c.world.old and c(f"[ ! -e {STAGE} ] && echo y"), 90)
    c.watcher_said("it is put back itself", f"{c.world.old} is back")
    c("touch /tmp/enough; sleep 0.5; rm -f /usr/bin/fill*")
    # Nothing could be written down, not even that it failed: tried again
    c.wait("the console hears no more of an update", lambda: c.state()["state"] != "updating")
    c.joined_since_now()
    c.say(f"{c.running()} runs, console: {json.dumps(c.state())}")


@case("watcher-ended", "mute")
def watcher_ended(c):
    """The watcher gets a SIGTERM. The new version doesn't start it again."""
    c.settings(unregistered=15)
    c.policy("Y")
    # That program answers nothing, not even --version: it is told by its size
    c.wait("the new version is on trial", lambda: c(
        "[ $(stat -c %s /usr/bin/neodesk) -lt 9000000 ] && cmp /proc/$(systemctl show neodesk -p MainPID --value)/exe /usr/bin/neodesk && echo y"))
    pid = c(f"systemctl show {WATCHER} -p MainPID --value")
    c(f"kill -TERM {pid}")
    c.say(f"SIGTERM to the watcher, process {pid}")
    c.ends(c.world.old, "failed", within=90, reason="could not register, the one before could")


@case("damaged-record", "broken")
def damaged(c):
    """The record of the trial doesn't read, and the new version doesn't start."""
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    c(f"echo '{{' > {DATA}/trial.json; systemctl kill -s KILL {WATCHER} || kill -9 $(systemctl show {WATCHER} -p MainPID --value)")
    c.settings()
    c.wait("the new program is in place", lambda: c("head -c2 /usr/bin/neodesk") == "#!")
    time.sleep(20)
    kept = c(f"{STAGE}/old/neodesk --version", check=False)
    assert kept == c.world.old, f"the backup is gone: {kept}\n{c.standing()}"
    told = c.state()
    assert told["state"] == "failed" and f"{STAGE}/old" in told["reason"], told
    c.say(f"the backup is still there, console: {json.dumps(told)}")
    # What a person does with it. The next look comes later: nothing marked it
    c.settings(first=864000, every=600)
    c(f"install -m 755 {STAGE}/old/neodesk /usr/bin/neodesk && rm {DATA}/trial.json && systemctl restart neodesk")
    c.ends(c.world.old, "failed", unit_new=True, within=90, reason="is damaged")


@case("swap-keeps-failing")
def swap_fails(c):
    """Nothing may take the place of the program, as after chattr +i."""
    c("mount --bind /usr/bin/neodesk /usr/bin/neodesk")
    pid = c("systemctl show neodesk -p MainPID --value")
    c.policy("Y")
    c.wait("the console is told", lambda: c.state()["state"] == "cannot_update")
    time.sleep(30)
    loads = [a for a in c.looked_for_releases() if a["path"].endswith(".tar.gz")]
    looks = [a for a in c.looked_for_releases() if a["path"].endswith("releases.json")]
    assert len(loads) == 1 and len(looks) > 2, f"{len(loads)} downloads in {len(looks)} looks"
    assert c("systemctl show neodesk -p MainPID --value") == pid and c.running() == c.world.old
    c.say(f"{len(looks)} looks at the list, 1 download, console: {json.dumps(c.state())}")
    # A day later
    c(f"umount /usr/bin/neodesk; rm {DATA}/not-installed.json; systemctl restart neodesk")
    c.ends(c.world.new)


def cut(step, how, version, release="good", state="idle", unit="neodesk"):
    """The power goes, or the processes are killed, at `step`."""
    def run(c):
        c.settings(stop_at=step)
        c.policy("Y")
        c.stopped_at(step)
        # No look of its own afterwards: what is left has to settle by itself
        calm = {"first": 864000, "every": 600}
        if how == "power":
            c.power_loss(**calm)
        else:
            c.kill_service(unit, **calm)
        c.ends(getattr(c.world, version), state)
    case(f"{how}-at-{step}", release)(run)


for way in ("power", "kill9"):
    cut("staged", way, "old")
    cut("backed_up", way, "old")
    cut("watched", way, "old")
    cut("renamed", way, "new")
    cut("committed", way, "new")
    cut("restored", way, "old", "broken", "failed", WATCHER)


def stays_stopped(c):
    """Longer than a service may be down in a trial (FAST), and the check
    waits: nothing starts the service, and no version is marked failed."""
    c("systemctl stop neodesk")
    time.sleep(FAST["down"] + 10)
    assert c("systemctl is-active neodesk", check=False) == "inactive", c.standing()
    assert not c.failed(), f"marked failed: {c.failed()}"
    c.say(f"stopped for {FAST['down'] + 10} s and still down, version {c.version()}")


@case("stopped-after-the-swap")
def stopped_after_swap(c):
    """Before the watcher's first look, which would restart the service."""
    c.settings(stop_at="committed")
    c.policy("Y")
    c.stopped_at("committed")
    c.settings(first=864000)
    stays_stopped(c)
    assert c.version() == c.world.new
    c("systemctl start neodesk")
    c.ends(c.world.new)


@case("stopped-in-trial")
def stopped_in_trial(c):
    c.settings(settle=25)
    c.policy("Y")
    c.wait("the new version is accepted, not settled", lambda: c(f"cat {DATA}/accepted.json") and c(f"cat {DATA}/trial.json"))
    stays_stopped(c)
    assert c(f"cat {DATA}/trial.json"), "the check is over"
    c("systemctl start neodesk")
    c.ends(c.world.new, within=90)


@case("stopped-on-the-way-back", "broken")
def stopped_on_way_back(c):
    c.settings(stop_at="restored")
    c.policy("Y")
    c.stopped_at("restored")
    c("systemctl stop neodesk")
    c.settings(first=864000)
    c.wait("the way back is done", lambda: c(f"[ ! -e {DATA}/trial.json ] && [ ! -e {STAGE} ] && echo y"))
    time.sleep(5)
    assert c("systemctl is-active neodesk", check=False) == "inactive", c.standing()
    c.say(f"{c.version()} is back and still stopped")
    c("systemctl start neodesk")
    c.ends(c.world.old, "failed", reason="did not keep running")


@case("power-in-trial")
def trial_power(c):
    c.settings(settle=25, first=864000)
    c.settings(settle=25)
    c.policy("Y")
    c.wait("the new version is accepted, not settled", lambda: c(f"cat {DATA}/accepted.json") and c(f"cat {DATA}/trial.json"))
    c.say(f"cut in the trial: version {c.version()}, accepted, no verdict yet")
    c.power_loss(first=864000, every=600)
    c.ends(c.world.new)


@case("kill9-in-trial")
def trial_kill(c):
    c.settings(settle=20)
    c.policy("Y")
    c.wait("the new version is accepted, not settled", lambda: c(f"cat {DATA}/accepted.json") and c(f"cat {DATA}/trial.json"))
    c.say(f"cut in the trial: version {c.version()}, accepted, no verdict yet")
    c.kill_service(first=864000, every=600)
    c.kill_service(WATCHER, first=864000, every=600)
    c.ends(c.world.new)


@case("read-only-usr")
def read_only(c):
    c("mount --bind /usr /usr && mount -o remount,bind,ro /usr")
    c("systemctl restart neodesk")
    c.policy("Y")
    c.wait("the console is told", lambda: c.state()["state"] == "cannot_update")
    told = time.time()
    time.sleep(14)
    mine = c.looked_for_releases(told)
    assert not mine, "it goes on trying"
    c.ends(c.world.old, "cannot_update", reason="read-only /usr")


def copy_deb(c):
    file = f"neodesk-headless_{c.world.old}_{'amd64' if os.uname().machine == 'x86_64' else 'arm64'}.deb"
    sh("docker", "cp", f"{c.world.work}/packages/{file}", f"{c.name}:/p.deb")


def deb(c):
    copy_deb(c)
    c("export DEBIAN_FRONTEND=noninteractive; dpkg -i --force-depends /p.deb 2>&1")


@case("deb-that-fails-to-unpack")
def deb_fails(c):
    """The portable program stays, so it has to go on updating itself."""
    copy_deb(c)
    units = "/usr/lib/systemd/system"
    c(f"mount -t tmpfs -o size=4k tmpfs {units}")
    c("! dpkg --unpack /p.deb")
    c(f"umount {units} && systemctl daemon-reload")
    assert c("cat /etc/neodesk/install-kind") == "portable"
    c.policy("Y")
    c.ends(c.world.new)


@case("deb-over-portable")
def deb_over(c):
    deb(c)
    assert c("cat /etc/neodesk/install-kind") == "deb"
    link = c("ls -l /etc/systemd/system/multi-user.target.wants/neodesk.service", check=False)
    c.say(f"after the deb: {link.split('wants/')[-1]}; is-enabled {c('systemctl is-enabled neodesk', check=False)}")
    c.policy("Y")
    sh("docker", "restart", "-t", "20", c.name)
    c.booted()
    c.wait("the service comes up after a real restart", lambda: c("systemctl is-active neodesk"), 30)
    boot = c("systemctl show neodesk -p ActiveEnterTimestamp,FragmentPath,MainPID | xargs")
    c.say(f"after a real restart: {boot}")
    time.sleep(14)
    assert c.running() == c.world.old and c("cat /etc/neodesk/install-kind") == "deb"
    mine = c.looked_for_releases()
    assert not mine, f"a deb looked for releases: {mine}"
    c.joined_since_now()
    c.say("policy on, two looks due: no self-update, still joined")


@case("stable-before-the-swap", "beta")
def stable_before_swap(c):
    c.settings(stop_at="watched", every=600)
    c("neodesk --option update-channel beta")
    c.policy("Y")
    c.stopped_at("watched")
    c("neodesk --option update-channel stable")
    since = time.time()
    c.settings(every=600)
    c.wait("a fresh release check", lambda: any(a["path"].endswith("releases.json")
                                               for a in c.looked_for_releases(since)), 30)
    assert c.version() == c.world.old and c.state()["state"] == "idle"
    assert c(f"[ ! -e {DATA}/trial.json ] && [ ! -e {STAGE} ] && echo y")


@case("deb-before-the-swap")
def deb_before_swap(c):
    """The pre-install step must already own the program before unpack."""
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    copy_deb(c)
    c("dpkg --unpack /p.deb")
    assert c("cat /etc/neodesk/install-kind") == "deb"
    c.settings()
    c.wait("the pending swap is cancelled", lambda: c(f"[ ! -e {DATA}/trial.json ] && [ ! -e {STAGE} ] && echo y"))
    assert c.version() == c.world.old
    c("dpkg --configure --force-depends neodesk-headless")


@case("remove-with-a-stopped-verifier")
def remove_with_verifier(c):
    c.settings(settle=600, total=600)
    c.policy("Y")
    c.wait("a trial", lambda: c.running() == c.world.new)
    c(f"systemctl stop {WATCHER}")
    deb(c)
    c("dpkg --remove neodesk-headless")
    c.power_loss()
    assert c(f"systemctl show {WATCHER} -p LoadState --value") == "not-found"
    assert c(f"[ ! -e /etc/systemd/system/multi-user.target.wants/{WATCHER}.service ] && echo y")


@case("deb-while-waiting")
def deb_waiting(c):
    """Stop with a staged download before the trial exists."""
    c.settings(first=12)
    c("systemctl restart neodesk")
    c.wait("the server hears from it", c.server_took_it)
    c.world.console("POST", "/api/automation/commands", {
        "device_id": c.id, "command_type": "shell", "payload": "touch /tmp/began; sleep 60"})
    c.wait("a task is open", lambda: c("ls /tmp/began"))
    c.policy("Y")
    c.wait("the update waits", lambda: c.state()["state"] == "waiting", 35)
    c("systemctl stop neodesk")
    assert c(f"[ -f {STAGE}/new/neodesk ] && [ ! -e {DATA}/trial.json ] && echo y")
    deb(c)
    c.wait("the interrupted download is gone", lambda: c.state()["state"] == "idle"
           and c(f"[ ! -e {STAGE} ] && echo y"))
    assert c.running() == c.world.old


@case("deb-over-previous-units")
def deb_previous_units(c):
    units = ("neodesk.service", "neodesk-isolation.service")
    c("sed -i '1,2d' /etc/systemd/system/neodesk.service")
    c("""cat > /etc/systemd/system/neodesk-isolation.service <<'EOF'
# NeoDesk's isolation at boot: while the device's IT isolates this
# computer, the service saves its nftables rules to the script below on
# every change and removes it on the release. This unit loads them before
# any network interface comes up; the service takes over once it runs.
#
# The folder and the script are root's alone (another account on the host,
# such as the NeoDesk server's, can't put a script there); the unit loads
# nothing when either is a link, isn't root's or can be written by anyone
# else. It runs after nftables.service and firewalld.service, whose start
# flushes the ruleset.
[Unit]
Description=NeoDesk Headless isolation before the network
Documentation=https://neode.sk/docs/console/servers-without-a-desktop
DefaultDependencies=no
Before=network-pre.target
Wants=network-pre.target
After=local-fs.target nftables.service firewalld.service
ConditionPathExists=/var/lib/neodesk-isolation/isolation.nft

[Service]
Type=oneshot
ExecStart=/bin/sh -c 'd=/var/lib/neodesk-isolation; f=$$d/isolation.nft; for p in $$d $$f; do if [ -L "$$p" ] || [ "$$(stat -c %%u "$$p")" != 0 ] || [ $$(( 0$$(stat -c %%a "$$p") & 022 )) -ne 0 ]; then echo "$$p is not root-only: the isolation is not loaded" >&2; exit 1; fi; done; [ -d "$$d" ] && [ -f "$$f" ] || exit 1; exec nft -f "$$f"'

[Install]
WantedBy=sysinit.target
EOF""")
    deb(c)
    for unit in units:
        assert c(f"systemctl show {unit} -p FragmentPath --value") == f"/usr/lib/systemd/system/{unit}"
    c("cp /usr/lib/systemd/system/neodesk.service /etc/systemd/system/ && "
      "echo '# local edit' >> /etc/systemd/system/neodesk.service")
    deb(c)
    assert c("tail -1 /etc/systemd/system/neodesk.service") == "# local edit"


@case("deb-in-the-trial")
def deb_trial(c):
    """apt takes the program over while a new version is on trial."""
    c.settings(settle=600, total=600)
    c.policy("Y")
    c.wait("the new version is on trial", lambda: c.running() == c.world.new)
    deb(c)
    c.wait("the watcher stands down", lambda: c(f"[ ! -e {DATA}/trial.json ] && [ ! -e {STAGE} ] && echo y"))
    assert c.running() == c.world.old and c.version() == c.world.old and c.state()["state"] == "idle"
    c.joined_since_now()
    c.say("the watcher left apt's program alone")


@case("released-reads-newer-data")
def released(c):
    """The published version on the data the new one wrote: what a way back needs."""
    package = next((c.world.work / "released").glob("neodesk-headless-*.tar.gz"))
    c.policy("Y")
    c.ends(c.world.new)
    identity = c.id
    c("systemctl stop neodesk")
    sh("docker", "cp", str(package), f"{c.name}:/r.tar.gz")
    c("tar -xzf /r.tar.gz -C /tmp && /tmp/neodesk-headless-*/install.sh")
    c.wait("the published version runs", lambda: c("systemctl is-active neodesk"))
    published = c("sha256sum < /usr/bin/neodesk") == c("sha256sum < $(ls -d /tmp/neodesk-headless-*)/neodesk")
    assert published and c("neodesk --get-id | tail -1") == identity, "another ID"
    c.joined_since_now()
    assert c(f"neodesk --option {OPTION} | tail -1") == "Y"
    c.say(f"the published {package.name} joined with the same ID and settings")


@case(NOT_ALLOWED)
def not_allowed(c):
    """The server switches the updates on, first without an administrator's
    word on this computer (server_rights.rs), then with it."""
    c("systemctl stop neodesk")
    # --enroll as root is an administrator's word: it wrote the file that fixes
    # the server. Here the server is only in the settings, and nobody allowed it
    server = {"custom-rendezvous-server": f"{SERVER}:21116", "key": c.world.key, "api-server": "https://desk.test", "nd-allowed-server": "none"}
    c(f"""rm /etc/neodesk/neodesk-install.txt; python3 - <<'E'
import glob
path, = glob.glob('/root/.config/*/*2.toml')
server = {server!r}
lines = [line for line in open(path).read().splitlines() if line.split(' = ')[0] not in server]
at = lines.index('[options]') + 1
lines[at:at] = [f"{{key}} = '{{value}}'" for key, value in server.items()]
open(path, 'w').write('\\n'.join(lines) + '\\n')
E""")
    c("systemctl start neodesk")
    c.wait("the server hears from it", c.server_took_it)
    api, word = c.world.console, secrets.token_hex(3)
    org = api("POST", "/api/panel/org", {"name": f"Update test {word}", "slug": f"update-test-{word}"})
    org = org.get("data", org)
    org = org.get("org", org)["id"]
    api("POST", f"/api/panel/org/{org}/devices", {"device_id": c.id})
    api("PUT", f"/api/panel/policies/{org}/update", {"auto_update": True})
    stamp = time.time()
    # The answer with the policy came: Desktop's setting, which needs no word, is in it
    c.wait("the policy arrives", lambda: c("neodesk --option allow-auto-update | tail -1") == "Y", 90)
    time.sleep(14)
    assert c(f"neodesk --option {OPTION} | tail -1") != "Y", "the server switched it on"
    assert not c.looked_for_releases(stamp) and c.running() == c.world.old
    assert c("neodesk --option nd-allowed-server | tail -1") == "none"
    c.say(f"not allowed: the policy came, {OPTION} is not set, two looks due, no release asked for")
    c.say("neodesk --allow-server: " + c("neodesk --allow-server").splitlines()[-1])
    c.ends(c.world.new, within=150)
    assert OPTION in c("neodesk --option nd-server-managed | tail -1")
    c.say("allowed: the same policy switched it on, and it updated")


@case("fleet-task")
def fleet(c):
    c.settings(first=12)
    c("systemctl restart neodesk")
    c.wait("the server hears from it", c.server_took_it)
    c.world.console("POST", "/api/automation/commands", {
        "device_id": c.id, "command_type": "shell", "payload": "touch /tmp/began; sleep 40; touch /tmp/ended"})
    c.wait("the task runs", lambda: c("ls /tmp/began"))
    c.policy("Y")
    c.wait("the update waits", lambda: c.state()["state"] == "waiting", 35)
    assert not c("ls /tmp/ended", check=False), "the task was over before"
    c.say(f"a task runs: still {c.running()}, console: {json.dumps(c.state())}")
    c.wait("the task ended by itself", lambda: c("ls /tmp/ended"), 50)
    c.ends(c.world.new, within=80)


@case("update-now")
def update_now(c):
    """The updates are off, and the server asks for one while a task runs."""
    status, result = c.world.update_now(c, "touch /tmp/began; sleep 40; touch /tmp/ended")
    assert (status, result["state"]) == ("queued", "waiting") and "task" in result["waits_for"], result
    assert c("ls /tmp/began")
    c.wait("the server knows that it takes update_now", lambda: "headless_update_now_v1" in c.world.database(
        f"SELECT payload FROM device_telemetry_snapshots WHERE device_id = '{c.id}' AND kind = 'identity_verified'"))
    c.wait("the update waits", lambda: c.state()["state"] == "waiting", 35)
    assert not c("ls /tmp/ended", check=False), "the task was over before"
    assert c.running() == c.world.old
    c.wait("the task ended by itself", lambda: c("ls /tmp/ended"), 50)
    c.ends(c.world.new, within=80)


@case("update-now-without-a-release", "none")
def update_now_fails(c):
    """The updates are off. Why the one that was asked for didn't come stays."""
    status, result = c.world.update_now(c)
    assert (status, result["state"]) == ("queued", "started"), result
    c.wait("the console hears why", lambda: c.state()["state"] == "cannot_update")
    time.sleep(14)
    c.ends(c.world.old, "cannot_update", reason="no source has the list of releases")
    c.release = "good"
    c.settings()
    c.world.update_now(c)
    c.ends(c.world.new)


def browser(c, *args):
    """term.mjs in the background: a person's terminal in the console."""
    web = c.world.playwright
    script = HERE / "terminal.mjs"
    return subprocess.Popen(["node", str(script), web, c.world.console.base, str(c.world.work / "front/admin"), c.id, *args],
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)


@case("open-terminal")
def terminal(c):
    c.settings(first=12)
    c("systemctl restart neodesk")
    c.wait("the server hears from it", c.server_took_it)
    person = browser(c, "36")
    try:
        c.wait("the shell runs", lambda: c("ls /tmp/tick"), 40)
        c.policy("Y")
        c.wait("the update waits", lambda: c.state()["state"] == "waiting", 40)
        first = int(c("cat /tmp/tick"))
        time.sleep(12)
        ticks = int(c("cat /tmp/tick"))
        assert c.running() == c.world.old and ticks >= first + 8, f"the terminal stood still: {first} {ticks}"
        c.say(f"terminal open: still {c.running()}, console: {json.dumps(c.state())}, the shell counted {first} -> {ticks}")
    finally:
        out = person.communicate(timeout=80)[0]
    assert "lost" not in out, out
    c.say("the person closed the terminal")
    c.ends(c.world.new, within=80)


@case("refused-while-updating")
def refused(c):
    c.settings(stop_at="watched")
    c.policy("Y")
    c.stopped_at("watched")
    out = browser(c, "3").communicate(timeout=80)[0]
    assert "being updated" in out, out[-600:]
    c.say("a new terminal hears: NeoDesk is being updated on this computer")
    c.settings()
    c.ends(c.world.new)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("work", type=Path)
    parser.add_argument("cases", nargs="*")
    parser.add_argument("--image", default="nd-update-test")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--playwright", default="", help="node_modules/playwright, for the terminal cases")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--clean", action="store_true")
    parser.add_argument("--list", action="store_true")
    args = parser.parse_intermixed_args()
    if args.list:
        print("\n".join(CASES))
        return 0
    if args.clean:
        for name in [f"hsu-{n}" for n in CASES] + [FRONT, SERVER]:
            sh("docker", "rm", "-f", "-v", name, check=False)
        sh("docker", "network", "rm", NET, check=False)
        return 0
    world = World(args.work.resolve(), args.image)
    world.playwright = args.playwright
    world.up()
    wanted = args.cases or [name for name in CASES if name != NOT_ALLOWED or "ND_SERVER_IMAGE" in os.environ]

    def one(name):
        release, api, run = CASES[name]
        began, c = time.monotonic(), None
        try:
            c = Computer(world, name)
            c.install(release, api)
            run(c)
            result = "PASS"
        except Exception as err:
            result = "FAIL " + (str(err) if isinstance(err, AssertionError) else traceback.format_exc())
        lines = "\n".join(c.log if c else [])
        print(f"{result.splitlines()[0][:160]:5} {name} ({time.monotonic() - began:.0f} s)\n{lines}", flush=True)
        if result != "PASS":
            print(result, flush=True)
        if c and not args.keep and result == "PASS":
            sh("docker", "rm", "-f", "-v", c.name, check=False)
        return result == "PASS"

    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        passed = list(pool.map(one, wanted))
    asked = world.asked()
    github = [a for a in asked if "github" in a["host"]]
    print(f"\n{sum(passed)} of {len(passed)} cases passed")
    print(f"requests for GitHub: {len(github)}; for the fake releases: {sum(a['host'] == 'releases.test' for a in asked)}")
    print("way out of the network:", sh("docker", "network", "inspect", NET, "-f", "internal={{.Internal}}"))
    return 0 if all(passed) and not github else 1


if __name__ == "__main__":
    sys.exit(main())
