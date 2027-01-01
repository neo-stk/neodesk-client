# The root channel: work for the background service of a Mac or a Linux desktop

The same text is in the client repository at `docs/root-channel.md`; a
change to one is a change to both.

On Windows and on Linux Headless the process that sends the heartbeat has
full rights, and fleet tasks run in it. On a Mac and on a Linux desktop that
process is the app of the signed-in person, who may be no administrator. Only
the background service (a LaunchDaemon, or the systemd unit `neodesk`) runs as
root. This page says how that service gets its work without trusting the
person's app. Where it says Mac, a Linux desktop works the same unless
[On a Linux desktop](#on-a-linux-desktop) says otherwise.

## What goes over it

- Fleet tasks that need administrator rights: every `fleet.run` whose type
  isn't `script`. Scripts and compliance scans stay with the app and run as
  the signed-in person, once an administrator allowed the server on that
  computer. Until then the app answers `not_elevated`.
- `fleet.resources` for a device that lists `root_resources_v1`: on a Mac and
  on Linux Desktop its DNS servers and proxy. The app then neither sets them up
  nor passes the list on. An app without the capability gets the list itself and
  answers `not_elevated`.
- `response.lock_screen`, and `response_state` for a device that lists a
  lasting capability (docs/device-response.md).

The device lists `root_channel_v1` in the `capabilities` of its heartbeat
once its service is paired and the server has given it work or could. It goes on doing
so over a restart of the service and while the network is down, because the
server would otherwise give root's work to the app, which refuses it. It
stops when the service couldn't fetch work for 15 minutes that the app says
waits, when the server says that the service's key isn't approved, and when
the service may take no work. For such a device, and for every device whose
service has asked for approval, the server leaves this work out of the app's
answer and puts `"root_check": true` there instead while some waits. That
flag is all the app ever learns. A device without either gets everything as
before.

## Which server

The service works for one server: the one in the install-time file
`/Library/Application Support/<app name>/neodesk-install.txt`.

```text
companion=Y
server=desk.example.com
key=<the server's public key>
api=https://desk.example.com
```

The file counts only while root owns it and every folder above it, none of
them is a link, and no group and nobody else can write any of them. Its
server, key and API address are then fixed in every process of the app: the
config the person's app syncs to the service can't change them. An access
list that allows somebody something counts like a write right. The service's
own program, a copy of the app that only root can change, has to pass the
same check, or the service takes no work.

An address counts only when it reads as what it is: `http` or `https`, no
name in front of the host, no backslash. The prompt shows the host of the API
address, and the one of the ID server when it is another.

It is written:

- by the background service's install in the app, which asks for an
  administrator's password and names the server in the prompt. A server
  from the person's settings needs an `https` address, whose certificate
  proves that the server of that name holds the key;
- by an administrator or a device management system as root:
  `"/Applications/NeoDesk Companion.app/Contents/MacOS/NeoDesk Companion" --install-service server=<host> key=<key> api=<address>`.
  Without these arguments a run as root pairs only an embedded build,
  whose server is compiled in. `--shell-user <account>` names the account of
  [terminal and file sessions while nobody is signed in](#while-nobody-is-signed-in),
  and `--allow-root-shell` lets it be root. The file keeps them as
  `shell-user=<account>` and `allow-root-shell=Y`. An install from the app for
  the same server leaves them as they are, a command says everything anew;
- as a file of that system, with the owner and rights above.

The service looks for it every ten seconds while there is none, so a system
can bring it at any time. Uninstalling the service removes it.

The service works for the server the device is with now, told by the
server's key, so a new address of the same server changes nothing. It reads
the file again before every request and before it runs what came back, and
compares it with the server the app is set to: a build with another server
compiled in follows that one, not the file. When either names another server,
or none, the service ends without running anything and launchd starts it
anew. What it kept of the former server is forgotten once another one is
named: its key, the ledger of the commands it ran, whose ids another server
uses for its own, and the lasting response state with its revisions. An
isolation in force ends with it, and also once no file has named a server for a
minute, as an administrator's release does: only an administrator can move the
Mac.

### On a Linux desktop

- The install-time file is `/etc/neodesk/neodesk-install.txt`, with a line
  `product=desktop`. NeoDesk Headless uses the same path for a file of its own;
  each app reads and removes only the one that is its own. Root owns it,
  everybody may read it, and it holds no token.
- `sudo neodesk --join <link>` writes it, for a link that names its console over
  `https`. Any other link or code joins the computer without managing it.
- `sudo neodesk --leave-server` ends it: the service takes the server's rights
  back, and its key and the file go.
- The service's key is `/etc/neodesk/service-key`. systemd starts the service
  anew when it ends for another server.
- Terminal and file sessions while nobody is signed in are for Macs only.

## The service's key

The person's app seals the heartbeat, so it has the device's key. The service
therefore makes an Ed25519 key of its own for each server it works for. It
lies next to the install-time file, for root alone to read, and never leaves
the service.

The server gives work for that key only after somebody approved it, on the
device's page or through the API; it needs the right to admit computers, and
the device has to be one the account may see.

- The service asks by asking for work. Its request brings the key and the
  device's signature for it, so the request comes from the computer the server
  knows. The page shows the computer's name, model, serial number, macOS
  version and address, and the key's fingerprint.
- A device has one request at a time. A newer one replaces it, and the page
  says so. An approval names the fingerprint that was shown, and fails when
  another key waits by then.
- Whoever has the device's key can also ask with another key beside the
  approved one. The request then says that approving it replaces the approved
  key, which stays in force until then. The list for several devices doesn't
  tick such a request, nor one that replaced another.
- While the computer itself waits for approval, or a new key of it does, one
  approval can take both. It names the service's fingerprint as well.
- A refused key stays refused until somebody approves that key after all. The
  same goes for an approval that was taken back: the channel is off with the
  next request, and waiting work goes on waiting. An isolation in force stays,
  since the answers no longer say anything about it; it ends once the key is
  approved again and the server releases it, at its set time, or through an
  administrator of the computer. The same goes for a device deleted on the
  server.
- The approval holds as long as the device keeps the key that vouched for the
  service's. It moves along with a new ID and goes with the device.
- Approving, refusing and taking back stand in the audit log, with the
  computer's name and the fingerprint.

## The request

`POST <api>/api/heartbeat` with `{"id": …, "neodesk_envelope": …}`. The
envelope is the heartbeat's (sealed to the server's telemetry key), but signed
with the service's key, and has two more members, `"channel": "root"` and
`"service_key": "<the key, base64>"`, in either of its formats:

- Format 1: the signed text starts with `root|`, in front of the version, so
  no other field can take the channel's place.
- Format 2 (docs/hybrid-encryption.md): the request's label is
  `neodesk telemetry2 root request` instead of `neodesk telemetry2 request`,
  for its key and, with ` signed`, for its signature. The rest is a
  heartbeat's.

So an envelope of one channel never passes for the other, and an older server
refuses it before it notes its number. The channel has its own sequence: the
service starts at the time in milliseconds and always goes up. A number more
than 24 hours ahead of the server's clock is refused. The response key is made
for this one request.

The payload is `{"id", "version", "service_key", "device_proof", "computer",
"results", "snapshots", "response_report", "app_missing", "shell",
"fleet_revision"}`: the key once more;
`device_proof`, the signature of the device's key under
`neodesk root service key|<id>|<service_key>|<the server's public key>`;
`computer` with `name`, `model`, `serial` and `system`; the results of earlier commands as in the telemetry of
a heartbeat, every hour the `wazuh_agent` snapshot (docs/wazuh-agent-job.md),
which only root can take on a Mac, and the report of the lasting state for a
device that has one. The server stores no other kind of snapshot from here. A
result waits in the service until a sealed answer to the request that carried
it opened, and goes again after anything else, as in the app; each is in a
request once.

`app_missing` is an optional boolean the service sends when it knows whether
the NeoDesk app is still on the computer. The app's own sealed heartbeat stops
when the app is deleted, so the server can't tell a deleted app from one that
is merely quiet; the service, which keeps running, says so here. `true` marks
the device as app-deleted with the time it was first seen, shown on its page in
the console; a repeated `true` keeps that first time. `false` clears the mark at
once. The field is taken only from an approved service, and omitting it changes
nothing.

Where a service runs, only its report sets and clears the mark: a managed Mac's
root runs a stand-in copy of the app that sends the app's normal heartbeats
while the real app is gone, so a heartbeat clears the mark only from a device
that no longer lists the `root_channel_v1` capability. While that capability is
there, the heartbeat leaves the mark to the service.

`shell` is `{"user": "<account or empty>", "root": <bool>, "signed_in":
<bool>}`. The first two are what the install-time file says about terminal and
file sessions while nobody is signed in. `signed_in` says whether anybody has a
session at the Mac, at the screen or behind it; what the service can't tell
counts as a session. It goes along with every request, and the service asks at
once when it changes: after a sign-in at the screen within about ten seconds,
after the last person left within about twenty. The server goes by it only
before a session, and only for seven minutes. The Mac looks itself when one
opens, as [below](#while-nobody-is-signed-in). A service that can't open them leaves it out. The server keeps it from an
approved service only, and it goes with the approval.

`fleet_revision` is the `revision` of the last `fleet.resources` list the
service took, as it has it on record, and empty when it has none. A service that
takes these lists always sends it. When it is another one than the server sent
last, the record of one side is gone, as after a reinstall that kept the
settings. The server then sends the current list again, unless one is on its
way, and at most once an hour for each revision.

The server refuses with 401 when the envelope doesn't open, its payload
names another id or service key, or it has no response key, and when it brings
a new key without the device's signature for it. It takes from this channel only
the results of root's commands, and from the app of a device that lists the
channel only those of the others. An answer brings the ten oldest commands of
its channel, whatever waits for the other. A server from before this
channel answers without an envelope; the service then takes nothing and
the device doesn't list the capability.

## The answer

Sealed to the request's key and signed with the server's signing key, as
every sealed answer:

```json
{
  "root_channel": 1,
  "device_id": "123456789",
  "key_fp": "<64 hex digits, of the service's key, as in docs/device-response.md 3.5>",
  "service_key": "approved",
  "server_time": "2026-12-23T20:00:00.000Z",
  "commands": [ {"id": 4711, "command": "fleet.run", "args": {…}, "expires_at": "…"} ],
  "response_state": { … }
}
```

`service_key` is `approved`, `waiting` or `refused`. Only an approved one gets
the last two members, and only then has the server taken the results. `commands`
and `response_state` have the shape they have in a heartbeat's answer.
`response_state` is in every answer to an approved service, whatever the app
lists; an answer that can't have it fails with HTTP 503. The
service answers `unsupported` to a command it doesn't know.

## What each side checks

| Who | Checks |
|---|---|
| The server | The envelope's signature with the key it names, and that this key is approved for the device; the channel; the sequence, which must go up; that the payload names the same id. Commands go only to the device they were made for, and an enrolment or a response action only while the device has the key it was made for. |
| The service, before it asks | It is root; the install-time file and its own program can be changed by root alone; the telemetry key of the server is signed with the key in the file; over https the certificate is valid. |
| The service, before it runs anything | The answer's signature with the key in the file, never one from the settings; it opens with the key of this request, which exists in the service's memory only; `device_id` and `key_fp` are its own; the key is approved; the command is one of the kinds above and `expires_at` is after `server_time`; the command's id isn't in its ledger, which outlives a restart. |
| The app | Nothing: it carries no work. |

So a forged answer, another server's, another device's, and an old one
played back all fail, whoever sends them.

## While nobody is signed in

At the login window the app runs as root, from root's own copy. It opens
neither a terminal nor files there, except on a managed Mac whose
organizations switched on `security.allow_shell_signed_out`. Then a relayed
session without a password gets in when the server vouches for its account, by
the rules of a device without a desktop: "Open a shell on devices", the
account's devices and client features, the allowed operators, and an account of
the Mac that the session runs as. A password or a direct connection never opens
one.

- **The switch** is off until it is switched on, and it is an organization's.
  A Mac in no organization opens none. On a Mac of several organizations every
  one of them has to switch it on. `security.allow_shell` off closes the
  terminal here too, and `security.shell_login` `device_password` refuses both,
  since no password opens them.
- **The account** is the one set in the console, else the one in the
  install-time file. There is none by default. Root counts only when the file
  allows it, and every account with the user ID 0 is root, whatever its name.
  An account that is missing on the Mac, disabled or expired refuses: macOS's
  directory service is asked whether it may sign in. Use an account of its own
  for this, one that nobody works with: all sessions share its home folder.
- **The proof.** The server takes the question only with a signature of the
  service's key, approved at that moment. Only root reads that key, so the app
  of a signed-in person can't ask.
- **Nobody signed in** also means nobody in the background. While somebody
  still has a session open there, as after fast user switching, the Mac
  refuses and says so. It also refuses while somebody is signed in over SSH as
  the session's own account.
- **The end.** The session ends when its caller leaves, when somebody signs in,
  or when somebody's session begins elsewhere on the Mac. Both the app at the
  login window and the background service stop everything that belongs to it
  first and then kill it, so nothing starts anew meanwhile. To it belong:
  - what has its number: each session is an audit session of its own, whose
    number its programs inherit and only root can change. Root notes it before
    the session gives root's rights up, and a Mac that doesn't tell the numbers
    opens no session
  - what descends from those programs
  - what else its account started since the session began, once no other session
    of that account is open. Programs of a session at the screen are left out.
    This never applies to a session as root.
- **What goes on.** The end stops what runs. It leaves the account's settings
  alone, so jobs scheduled with cron, `at` or launchd run again at their next
  time. What was started with `sudo` or as another account, and detached itself
  from the session, goes on.
- **What macOS keeps back.** On a Mac with FileVault nothing answers after a
  start until somebody unlocks the disk. The session gives up what macOS's
  privacy settings allow NeoDesk, so macOS may refuse it folders it protects,
  such as Desktop and Documents.
- **The record** of these sessions is the server's audit log. macOS's own
  auditing, where it is still on, has no events of them.

The app asks `POST /api/nd/shell/caller` twice, each time with
`"signed_out": true` beside the members of the question. The first answer is
409 `{"error": "proof_required", "challenge": "<text>.<signature>"}`. The
challenge's text is base64url of `{"device", "session", "kind", "account",
"at"}` (`at` is Unix time in milliseconds), its signature the server's over the
frame of [hybrid-encryption.md](hybrid-encryption.md) with the label `neodesk
shell challenge` and that text. The app checks the signature and that the
challenge names its own device, session and kind. The second question brings
`challenge` as it came, and `proof`: base64 of the service's signature over the
frame with the label `neodesk shell caller` and two parts, the challenge and
the SHA-256 of the caller's secret. A challenge can be answered for a minute,
and only the second question claims the session.

## The service's socket

The app and the service talk over the service's socket
`/tmp/<app>-service/ipc_service`. It accepts root and the user at the
screen, when the program at the other end is the installed app, and only the
app's own login agent gets more than the public settings. Two messages
belong to this channel, and both only from that login agent: "how is your
channel" (the answer goes into the heartbeat's capabilities), and "ask the
server now". Neither names work or a server. The service asks at most every
5 seconds, and every 5 minutes on its own, so an app that never tells it
only delays the work.

The app holds the device's key, since it seals the heartbeat, and not the
service's. Someone who took the device's key out of the app's memory can ask
for approval of a key of their own, which somebody then sees on the device's
page; they can neither read nor answer the service's work.
