# The root channel: work for the background service of a Mac

The same text is in the client repository at `docs/root-channel.md`; a
change to one is a change to both.

On Windows and on Linux Headless the process that sends the heartbeat has
full rights, and fleet tasks run in it. On a Mac that process is the app of
the signed-in person, who may be no administrator. Only the background
service (a LaunchDaemon) runs as root. This page says how that service gets
its work without trusting the person's app.

## What goes over it

- Fleet tasks that need administrator rights: every `fleet.run` whose type
  isn't `script`. Scripts, compliance scans and resources stay with the
  app and run as the signed-in person.
- `response.lock_screen`, and `response_state` for a device that lists a
  lasting capability (docs/device-response.md).

The device lists `root_channel_v1` in the `capabilities` of its heartbeat
once its service is paired and the server has answered it. It goes on doing
so over a restart of the service and while the network is down, because the
server would otherwise give root's work to the app, which refuses it. It
stops when the service couldn't fetch work for 15 minutes that the app says
waits, when the server answers without the channel, and when the service may
take no work. For such a device the server leaves this work out of the app's
answer and puts `"root_check": true` there instead while some waits. That
flag is all the app ever learns. A device without the capability gets
everything as before.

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
config the person's app syncs to the service can't change them. The app's
bundle has to be root's too, or the service takes no work: whoever can
replace its program can replace what root runs.

It is written:

- by the background service's install in the app, which asks for an
  administrator's password and names the server in the prompt. A server
  from the person's settings needs an `https` address, whose certificate
  proves that the server of that name holds the key;
- by an administrator or a device management system as root:
  `"/Applications/NeoDesk Companion.app/Contents/MacOS/NeoDesk Companion" --install-service server=<host> key=<key> api=<address>`.
  Without these arguments a run as root pairs only an embedded build,
  whose server is compiled in;
- as a file of that system, with the owner and rights above.

Uninstalling the service removes it.

The service works for the server the device is with now, told by the
server's key, so a new address of the same server changes nothing. It reads
the file again before every request and before it runs what came back, and
compares it with the server the app is set to: a build with another server
compiled in follows that one, not the file. When either names another server,
or none, the service ends without running anything and launchd starts it
anew. What it kept of the former server is forgotten then: the ledger of the
commands it ran, whose ids another server uses for its own.

## The request

`POST <api>/api/heartbeat` with `{"id": …, "neodesk_envelope": …}`. The
envelope is the heartbeat's (sealed to the server's telemetry key, signed
with the device's key) with one more member, `"channel": "root"`. The
signed text ends in `|root` after the response key, so an envelope of one
channel never passes for the other. The channel has its own sequence: the
service starts at the time in milliseconds and always goes up.
`response_public_key` is a key made for this one request.

The payload is `{"id", "version", "results", "response_report"}`: the
results of earlier commands as in the telemetry of a heartbeat, and the
report of the lasting state for a device that has one. A result waits in the
service until a sealed answer to the request that carried it opened, and goes
again after anything else, as in the app; each is in a request once.

The server refuses with 401 when the envelope doesn't open, its payload
names another id, or it has no response key. A server from before this
channel answers without an envelope; the service then takes nothing and
the device doesn't list the capability.

## The answer

Sealed to the request's key and signed with the server's signing key, as
every sealed answer:

```json
{
  "root_channel": 1,
  "device_id": "123456789",
  "key_fp": "<64 hex digits, docs/device-response.md 3.5>",
  "server_time": "2026-12-23T20:00:00.000Z",
  "commands": [ {"id": 4711, "command": "fleet.run", "args": {…}, "expires_at": "…"} ],
  "response_state": { … }
}
```

`commands` and `response_state` have the shape they have in a heartbeat's
answer.

## What each side checks

| Who | Checks |
|---|---|
| The server | The envelope's signature with the key it pinned for the device; the channel; the sequence, which must go up; that the payload names the same id. Commands go only to the device they were made for, and an enrolment or a response action only while the signer is still the pinned key. |
| The service, before it asks | It is root; the install-time file and its own program can be changed by root alone; the telemetry key of the server is signed with the key in the file; over https the certificate is valid. |
| The service, before it runs anything | The answer's signature with the key in the file, never one from the settings; it opens with the key of this request, which exists in the service's memory only; `device_id` and `key_fp` are its own; the command is one of the kinds above and `expires_at` is after `server_time`; the command's id isn't in its ledger, which outlives a restart. |
| The app | Nothing: it carries no work. |

So a forged answer, another server's, another device's, and an old one
played back all fail, whoever sends them.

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

The app holds the device's key too, since it seals the heartbeat. Someone
who took that key out of the app's memory could read the work of this one
device and answer it falsely, but not make the service run anything. The
app refuses debuggers and core dumps for that reason.
