# The `wazuh_agent` job

How the NeoDesk server has the NeoDesk client install, enrol and report a
Wazuh 4.x agent (plan parts C1 and C3). The same text is in the client
repository at `docs/wazuh-agent-job.md`; a change to one is a change to
both.

## Capability

A client that knows this job lists `wazuh_agent_v1` in the `capabilities`
of its device identity (register, sysinfo and the verified heartbeat), and
`wazuh_agent_v2` when it takes remove, manage and upgrade (below). `wazuh_agent_v3`
says that it takes over an agent of a former server (`take_over`). A client
on Linux that runs as root (NeoDesk Headless, or the root service) and a
client on Windows that runs as the SYSTEM service list both. On macOS the
installed Companion lists them while its background service, which runs the
job as root, takes work over its own channel (docs/root-channel.md);
NeoDesk Desktop there lists nothing. The server sends the
job only to a device whose last verified identity lists it and whose
system is Linux, Windows or macOS; to
any other device it refuses before anything is registered in Wazuh, with
the code `client_too_old` or `os_unsupported`. It refuses `ensure`,
`manage` and `upgrade` the same way, with `agents_sync_off`, while the
connection's agents sync is off: only the sync sees the agent connected
(neodesk#1010). A client that gets
the job without knowing it answers `unsupported_type`, as for any unknown
fleet task type. A client keeps working with a server that never sends it:
the report in the snapshot is then stored like any other snapshot kind and
read by nobody.

## The job

A fleet task of type `wazuh_agent`, delivered as a `fleet.run` command in
the sealed answer to a verified heartbeat, like every fleet task. The
server puts commands only into an answer it seals to a response key the
device signed; a heartbeat without one gets no commands. Instead of
`script` the command carries the object `wazuh_agent`:

```json
{
  "run_id": 12, "task_id": 3, "type": "wazuh_agent", "timeout_seconds": 900,
  "wazuh_agent": {
    "v": 1,
    "action": "ensure",
    "connection": "8c0f3a51e2d94b7c",
    "ref": "3f9c0d7e21b84a6f9e0c5d2b7a1e4f60",
    "manager": {"address": "wazuh.example.com", "port": 1514, "protocol": "tcp", "version": "4.14.11"},
    "packages": [
      {"os": "linux", "arch": "x86_64", "format": "deb", "version": "4.14.11",
       "url": "https://packages.wazuh.com/4.x/apt/pool/main/w/wazuh-agent/wazuh-agent_4.14.11-1_amd64.deb",
       "sha512": "be316bf7…", "size": 13673850}
    ],
    "labels": {"neodesk.device_id": "123456789", "neodesk.url": "https://desk.example.com/devices?open=123456789", "neodesk.org": "Example Ltd"},
    "audit_file": true,
    "enrolment": {"agent_id": "017", "agent_name": "pc-01-123456789", "key": "<64 hex digits>"}
  }
}
```

| Field | Type and limits |
|---|---|
| `v` | 1. Another number is refused (`invalid_job`). |
| `action` | `ensure` or `report`; `remove`, `manage` and `upgrade` for a client that lists `wazuh_agent_v2` (below). A client without them answers them `unsupported_action`. |
| `connection` | The connection's id, `[A-Za-z0-9_-]{1,64}`. The client keeps it in its own state (below) and echoes it. |
| `ref` | The install this job belongs to, `[A-Za-z0-9_-]{1,64}`. The server finds its enrolment by it; the client only checks its form. |
| `manager.address` | A DNS name (`[A-Za-z0-9.-]`, labels of 1 to 63, at most 253) or an IPv4 or IPv6 address, without brackets. |
| `manager.port` | 1 to 65535, 1514 when missing. |
| `manager.protocol` | `tcp` (default) or `udp`. |
| `manager.version` | The manager's version, `X.Y.Z`. The client installs no package above it. |
| `packages` | 1 to 8 entries; the client takes the first whose `os`, `arch` and `format` fit this device. |
| `packages[].os` | `linux`, `windows` or `macos`. The server names no macOS and no rpm package of Wazuh 4.10.5: the checksums Wazuh publishes for them don't match the files it serves. |
| `packages[].arch` | `x86_64`, `aarch64` or `any`. |
| `packages[].format` | `deb` or `rpm` (`msi` for Windows, `pkg` for macOS: Wazuh's `intel64` package as `x86_64`, its `arm64` as `aarch64`). Linux takes `deb` where dpkg is the package manager, else `rpm`. |
| `packages[].version` | `X.Y.Z`, never above `manager.version`. |
| `packages[].url` | `https://`, at most 2048 characters, no user part. Wazuh's own address, or the https address of a mirror the server's administrator named. |
| `packages[].sha512` | 128 hex digits. The download is hashed while it is written and nothing runs unless the hash is this one. |
| `packages[].size` | Optional, bytes. The download stops above it, and above 200 MiB in any case. |
| `labels` | Exactly the three keys shown. Values up to 256 characters, no control characters and none of `<>&"'`; `neodesk.url` is empty or `https://`. |
| `audit_file` | Whether the block reads the device audit file (part E). |
| `take_over` | Optional, `false` when missing; in `ensure`, `manage` and `remove`. `true`: the agent that is there is one another NeoDesk server managed, the one the device was on before (below, "An agent of a former server"). Only for a client that lists `wazuh_agent_v3`. |
| `sca_policy` | Optional, in `ensure` and `manage`: the configuration-check (SCA) policy the server generated for this installation, `{"name", "sha256", "content"}` (below, "The policy file"). Only while the connection's switch "Check the NeoDesk client's settings with Wazuh" is on; a job without it removes a policy the device has. |
| `enrolment` | Only in `ensure`, only in the sealed answer. `agent_id` is `[0-9]{3,9}`, `agent_name` `[A-Za-z0-9_.-]{1,128}`, `key` 64 hex digits. An `ensure` without it is refused (`enrolment_missing`). |

`timeout_seconds` bounds the whole job (10 to 3600; the server sends 900).
Every step runs inside it: the download, the package manager, the service
commands, the reads of the agent's files and the wait for the connection.

### Remove, manage and upgrade

A client that takes these three actions lists `wazuh_agent_v2` in its
capabilities besides `wazuh_agent_v1`; the server sends them only to such a
client and refuses them before anything is queued for any other
(`client_too_old`). None of them carries a key or an `enrolment`. Each
runs within `timeout_seconds` like `ensure`, refuses unless the client
runs with full rights (`not_elevated` as for `ensure`),
and treats the agent's folder as `ensure` does (below). Only the codes in
"The answer" end them, plus `uninstall_failed`.

One job that changes the agent (`ensure`, `remove`, `manage`, `upgrade`)
runs at a time on a device: a second one waits for the first within its
own time and, when that runs out, answers `error` with code `busy`,
nothing changed. `report` never waits. The server takes `busy` as no
failure: it doesn't count for the rollout's stop and the rollout tries
again at its next run.

**`remove`**: the device uninstalls the agent NeoDesk manages.

```json
"wazuh_agent": {"v": 1, "action": "remove", "connection": "8c0f3a51e2d94b7c",
  "ref": "3f9c0d7e21b84a6f9e0c5d2b7a1e4f60", "agent_id": "017"}
```

1. Reads the agent as `report` does, and NeoDesk's state. The agent must be
   NeoDesk's: a valid record of this `connection` naming `agent_id`, and
   `client.keys` holding that agent id with a key of the recorded
   fingerprint. Otherwise status `error`, code `agent_not_managed` (no
   record, or one of another connection) or `agent_managed_elsewhere` (the
   record or `client.keys` names another agent or key), nothing changed.
   When the agent's program is gone but parts of it are still there (a
   `remove` that stopped half way, after the package took `client.keys`),
   the valid record alone is enough and what is left is removed.
2. When the agent is gone already (no service, no folder, no package) and
   the record is valid: the record is removed and the answer is `ok` with
   `installed: false`.
3. Stops the service, then uninstalls the package with its configuration:
   `apt-get purge -y wazuh-agent` (or `dpkg --purge wazuh-agent`), else
   `dnf remove -y`, `yum remove -y` or `rpm -e wazuh-agent`. Whatever the
   package left under `/var/ossec` is removed through the folder handles,
   without following links and without entering another file system than
   the one `/var/ossec` itself is on. NeoDesk's block and its labels go with the
   configuration. A failure ends the job with `uninstall_failed` and the
   report as it is then.
4. Removes `managed.json`.
5. Answers `ok`, `changes: ["removed"]`, with the report: `installed:
   false`, `agent_id` and `key_fp` empty.

The server deletes the agent in Wazuh (`older_than=0s`) only after an `ok`
whose report says `installed: false`, while the agent is still linked to
that device and managed by NeoDesk through it, and only after it read the
agent back on the same manager with the id, name and registration time it
recorded. Any other answer ends the job and deletes nothing; the device
then stays out of the rollout until someone installs the agent again.

On Windows the service `WazuhSvc` is stopped, the product is removed with
`msiexec /x <product code> /qn /norestart` (the product code is the name of
the uninstall entry called "Wazuh Agent" in the registry; 3010 and 1605
count as done), and what is left of the agent's folder is removed once only
administrators can change it (below). `installed: false` needs the folder,
the product and the service gone.

macOS has no uninstaller for a package, so the client takes the steps Wazuh
documents: `wazuh-control stop` and `launchctl bootout
system/com.wazuh.agent`, the job's file in `/Library/LaunchDaemons` and the
launcher older packages keep in `/Library/StartupItems/WAZUH` removed,
`/Library/Ossec` removed as the folder is on Linux, the `wazuh` user and
group deleted, and `pkgutil --forget com.wazuh.pkg.wazuh-agent`. A user or
group that can't be deleted doesn't fail the job. `installed: false` needs
the folder, the package's receipt and the launchd job gone.

**`manage`**: NeoDesk takes over an agent someone else installed, without
reinstalling it or enrolling it again.

```json
"wazuh_agent": {"v": 1, "action": "manage", "connection": "8c0f3a51e2d94b7c",
  "ref": "…", "agent_id": "017",
  "manager": {"address": "wazuh.example.com", "port": 1514, "protocol": "tcp", "version": "4.14.11"},
  "labels": {"neodesk.device_id": "123456789", "neodesk.url": "https://…", "neodesk.org": "…"},
  "audit_file": true}
```

1. Reads the agent and NeoDesk's state. The agent must be installed, its
   version readable and not above `manager.version`
   (`agent_newer_than_manager`), and the first line of `client.keys` must
   name `agent_id` with a key of 64 hex digits; otherwise `error`,
   `agent_missing` (no agent or no key) or `agent_managed_elsewhere`
   (another agent id). A valid NeoDesk record of another connection or
   agent: `agent_managed_elsewhere`, nothing changed. A record of this
   connection and agent: the job only checks the block (step 2) and
   answers. The agent's `ossec.conf` must name a manager: a `<server>`
   with an address that passes the check of `manager.address`, its port
   and protocol (`tcp` or `udp`); otherwise `config_failed`, nothing
   changed.
2. Writes NeoDesk's block as `ensure` does, with one difference: the
   block holds no `<client><server>`, so the agent keeps the manager it
   was installed with. It holds `<enrollment><enabled>no`, the three labels,
   with `audit_file` the device audit file and with `sca_policy` the policy
   file. A block already there
   that NeoDesk's state doesn't name is `block_changed`, nothing changed.
   The rights of `ossec.conf` and `client.keys` are put right without
   changing their content (on Linux `root:wazuh` 0660 and 0640, on
   Windows SYSTEM and Administrators only, with a protected list that
   inherits nothing from the folder, as after an install).
3. Restarts the service and waits for `connected` as `ensure` does
   (`not_connected` otherwise, and the earlier `ossec.conf` is put back).
4. Writes NeoDesk's state: `connection`, the job's `manager.address` and
   `manager.port`, `agent_id`, the fingerprint of the key in `client.keys`,
   the block's digest, `installed: true`, and in `servers` the managers
   the agent's own `ossec.conf` names (the first 4, in the file's order; a
   name without a trailing dot; the answer says when the file names
   more): an isolation keeps those reachable, not the job's. They are
   read once, at the adoption: a later `manage` for the same connection,
   agent and key keeps the recorded ones, because Wazuh's own account can
   write `ossec.conf` and an isolation in force must not widen through
   it. `client.keys`'s content is never written.
5. Answers `ok`, `changes: ["config", "service"]`, with the report:
   `managed: true`, `agent_id`, `key_fp`.

The server records the agent as NeoDesk's (an adoption) only when the
answer's report names `agent_id` with the `key_fp` of the key Wazuh holds
for that agent (read from Wazuh's API when the answer comes): a device
that reports another machine's agent can't prove it. When Wazuh can't
be read at that moment, the job stays open and the server checks again
every few minutes, for a day at most. The server never registers or
deletes anything for `manage`. A later `ensure` is not sent for an adopted
agent: its upgrades go through Wazuh, and through `upgrade` when Wazuh
can't.

**`upgrade`**: the device installs a newer package over the agent NeoDesk
manages and keeps its block and keys.

```json
"wazuh_agent": {"v": 1, "action": "upgrade", "connection": "…", "ref": "…", "agent_id": "017",
  "manager": {"address": "…", "port": 1514, "protocol": "tcp", "version": "4.14.11"},
  "packages": [ "…as for ensure…" ]}
```

1. The agent must be NeoDesk's as for `remove` (same codes); with no agent
   there but a valid record, `agent_missing`.
2. Picks the package as `ensure` does; never above `manager.version`
   (`package_newer_than_manager`), never a downgrade (an agent as new or
   newer answers `ok` with empty `changes`).
3. Downloads, checks the hash and installs as `ensure` does, then checks
   that the block's digest and `client.keys` are still the recorded ones
   (`block_changed`, `file_changed` otherwise; the package stays, and
   Wazuh's Linux packages have restarted an agent that was running), that
   the agent's version is the package's (`install_failed` otherwise; on
   Windows a package waiting for a restart of Windows, msiexec's 3010 or
   1641, is `install_failed` with that sentence), puts the rights of
   `ossec.conf` and `client.keys` right as `manage` does, and restarts the
   service.
4. Waits for `connected` (`not_connected` otherwise).
5. Answers `ok`, `changes: ["upgraded", "service"]`, with the report and
   its new `version`.

### An agent of a former server

A device that moves to another NeoDesk server keeps the agent the former
one installed or adopted, and its record names a connection the new server
doesn't have. The new server sees that in the device's report: `managed`,
with a `key_fp` that none of its connections registered or adopted. It goes
by the fingerprint, because agent ids repeat from one Wazuh to the next.
Its job then says `take_over: true`. It sends that only to a client that
lists `wazuh_agent_v3` and answers `client_too_old` before anything is
registered for another one.

The client takes the record of another connection for the job's own only
when the job says so, the record is a finished one, and `client.keys` holds
the agent id and a key of the fingerprint it names. Without `take_over`, or
when one of these doesn't hold, everything is refused as above. An agent
without NeoDesk's record is never taken over.

- `ensure` installs over an agent the former server installed: its block
  and its key are replaced, and the agent connects to the new manager. An
  older agent is upgraded on the way, a newer one refused as above. One the
  former server had only adopted is refused with `agent_not_managed`,
  nothing changed: its own configuration names its manager.
- `manage` needs the agent linked to the device in the new server's Wazuh,
  as always: both servers use the same Wazuh. The record changes to the new
  connection, the key and the managers stay.
- `remove` uninstalls an agent the former server installed. From an adopted
  one it takes NeoDesk's block, its policy file and the record, and restarts
  the agent, which stays with its own configuration; the report then says
  `installed: true, managed: false`. The
  server deletes nothing in its own Wazuh for either: the same id is
  another computer's agent there.
- There is no `upgrade`: an agent newer than the manager it still reports to
  couldn't connect any more.

A take-over that fails puts the former server's configuration and key back
like any other `ensure`, and the record stays.

## NeoDesk's own state

Whether NeoDesk manages the agent is NeoDesk's record, not something read
from the agent's files. The client keeps it in the file `managed.json` of
its own folder `/var/lib/neodesk-wazuh` (`C:\Program Files\NeoDesk Wazuh` on
Windows, SYSTEM and Administrators only; `/Library/Application
Support/NeoDesk Wazuh` on macOS), which it opens as it opens the
device audit folder (parent chain checked, made with its final rights,
root only), as a state file of that folder (a regular file of root with
one link, at most a few KiB, replaced by an exclusive new file and a
rename):

```json
{"v": 1, "connection": "8c0f3a51e2d94b7c", "manager_address": "wazuh.example.com",
 "manager_port": 1514, "agent_id": "017", "key_fp": "<64 hex digits>",
 "block": "<64 hex digits>", "installed": true,
 "servers": [{"address": "wazuh.example.com", "port": 1514, "protocol": "tcp"}]}
```

| Member | Meaning |
|---|---|
| `connection` | The job's `connection`. |
| `manager_address`, `manager_port` | The job's `manager.address` and `manager.port`. |
| `agent_id`, `key_fp` | After `ensure` the registration: the enrolment's agent id and the fingerprint of its key. After `manage` the agent's own: its id and the fingerprint of the key in its `client.keys`. |
| `block` | The digest of NeoDesk's block as written: SHA-256, in lower-case hex, of the block's text from the first byte of its begin line to the end of its end line with that line's break. |
| `installed` | `true`: the install finished. |
| `policy` | Optional: the name of the policy file NeoDesk placed. A job that names another policy or none removes it once it finished. |
| `servers` | The managers an isolation keeps reachable, 1 to 4, each `address` (checked as `manager.address`), `port` and `protocol` (`tcp` or `udp`): after `ensure` the job's manager, after `manage` those of the agent's own configuration, read at the adoption and kept by later ones. |

The folder goes with the record when nothing else is in it. A new record or a
download makes it again, looking for a record doesn't.

The client writes it only when an `ensure` or a `manage` finished: the
agent is connected with this job's block and with the key the record
names. A record that lacks a member, has
an empty or invalid one, or doesn't say `installed: true` proves nothing:
the client treats it as no record and removes it when an `ensure` fails.
The agent counts as NeoDesk's when the record is valid and the agent's
`client.keys` holds its agent id and a key with its fingerprint.

## The key's fingerprint

`key_fp` is the SHA-256, in lower-case hex, of the ASCII text
`neodesk-wazuh-agent-key-v1:` followed by the key (the 64 hex digits of
the fourth field of `client.keys`, as Wazuh wrote them). Server and client
compute it the same way. It names a key without revealing it: the server
keeps it with each registration it made, the client reports it, and the
key itself never leaves the function that read it (the client wipes its
copy after hashing).

## What `ensure` does

1. Refuses unless the client runs as root on Linux and macOS or as SYSTEM
   on Windows. Answer: status `permission_denied`, code `not_elevated`.
2. Reads the agent as `report` does, and NeoDesk's state. When an agent is
   there (its folder or its package) and NeoDesk has no valid record of a
   finished install: status `error`, code `agent_not_managed`, nothing
   changed. When parts of an agent are there without its program (its
   folder, package, Windows product or service; another install folder or
   a broken install): `agent_not_managed` too, before any installer runs. When the record names another connection, another manager
   (address or port) or another registration (agent id or key fingerprint)
   than the job, or the agent's `client.keys` holds another agent id or a
   key with another fingerprint than the record: code
   `agent_managed_elsewhere`, nothing changed. A connection pointed at
   another manager is such a case, unless the job takes the agent over
   (`take_over`, "An agent of a former server"). An
   installed agent whose version can't be read is refused with
   `version_unreadable` before anything is installed, so no install can
   downgrade it.
3. Picks the package. Refuses one above `manager.version`
   (`package_newer_than_manager`) and an installed agent above it
   (`agent_newer_than_manager`). Installs when the agent is missing or older
   than the package; never downgrades.
4. Downloads into `/var/lib/neodesk-wazuh`, at most 200 MiB and within the
   job's time, hashing as it writes. Every hop is https to the host of the
   package's `url`: a redirect elsewhere or to plain http ends the job with
   `download_failed` before anything of the answer is read, and the client
   sends no request before the download that could go out over http. A
   wrong hash removes the file and ends the job with `hash_mismatch`; the
   file is removed in every other case too.
5. Installs without questions: `apt-get install ./…deb` (or `dpkg -i`) or
   `dnf`/`yum`/`rpm` with `WAZUH_MANAGER` and `WAZUH_MANAGER_PORT` in the
   environment. Wazuh's installer writes the manager into its own stock
   block; without it the agent tries the placeholder `MANAGER_IP` first and
   connects a minute late on every reconnect (measured on 4.14.11).
   On macOS `installer -pkg … -target /`, which hands no environment on:
   the package's postinstall runs `/tmp/wazuh_envs` as a shell script of
   root's instead, and packages of 4.10 do so whoever wrote it. So the
   client removes whatever is at that name, makes the file itself (new,
   root, 0600; the manager for a fresh install, empty for an upgrade)
   before every installer run and removes it afterwards.
6. Writes the NeoDesk block into the agent's `ossec.conf` (below).
7. Writes `client.keys` as the single line
   `<agent_id> <agent_name> any <key>`. When the file holds that line
   already, with its fixed owner and mode, nothing is written.
8. Starts the service (`wazuh-agent` through systemd, else
   `wazuh-control`; on macOS the launchd job `com.wazuh.agent`, taken out
   and put in again), restarting it when the block or the keys changed.
   The launchd job is a launcher that stays when the agent ended, so on
   macOS the service counts as running while the process of the agent's
   pid file is there.
9. Waits up to 90 seconds (within the job's time) for `status='connected'`
   in the agent's state file `wazuh-agentd.state`, counted only from a
   state file written after this run started or restarted the service
   (after the job started when it didn't touch the service). Not
   connected by then: status `error`, code `not_connected`, with the
   report.
10. Writes NeoDesk's state: the connection, the manager, the registration,
    the block's digest and `installed: true`.

A second `ensure` with the same job changes nothing: the result has an
empty `changes` list. A refusal changes nothing. A failure after the
first write (a write, the service, `not_connected`, the state) puts the
earlier `ossec.conf` and `client.keys` back and restarts the service when
this run had restarted it. Each file is put back only while it is still
the file this job wrote; a file that can't be put back ends the job with
code `rollback_failed` (status `error`), whose sentence names the file. A
package this run installed stays; with no record of a finished install
the next `ensure` answers `agent_not_managed` for it.

### Files in the agent's folder

The client trusts nothing it finds in `/var/ossec/etc`
(`/Library/Ossec/etc` on macOS, where everything below holds with
`/Library/Ossec` for `/var/ossec`), which belongs to Wazuh's own account
(`wazuh:wazuh` 0770):

- It walks to the folder through folder handles without following links,
  each folder from `/` to `/var/ossec` owned by root and writable by no
  one else, then takes the handle of `etc`.
- Every open is relative to that handle, with `O_NOFOLLOW` and
  `O_NONBLOCK`, takes only a regular file with one link, and reads a
  bounded amount: at most 1 MiB of `ossec.conf`, the first line of
  `client.keys` (at most 4 KiB).
- Every write happens first in a staging folder of root's,
  `/var/ossec/.neodesk-staging` (on the same file system as `etc`), made
  fresh for the job through the handle of `/var/ossec` with mode 0700.
  Wazuh's account can't enter it, and can't add or rename anything in
  `/var/ossec`, which must be root's and writable by no one else, or the
  job ends with `agent_folder_unsafe`. What a crashed run left at that
  name is removed, never used, and the folder is removed when the job
  ends.
- In the staging folder the client creates a new file exclusively, sets
  its owner and mode to fixed values, never copied from the file it
  replaces, syncs it, and renames it into `etc` in one step:
  `ossec.conf` `root:wazuh` 0660, `client.keys` `root:wazuh` 0640, what
  Wazuh's own packages set. No path-based `chmod` or `chown`.
- Right before that rename the client checks through the handle of `etc`
  that the name still holds the file it read (device, inode, size and
  modification time; no file when there was none). If not, the job ends
  with `file_changed` and the file is left as it is. A small moment stays
  between that check and the rename; Wazuh's account can still replace
  the file in it.
- Anything else at those names (a link, a FIFO, a file too large, a file
  with two links) ends the job with `agent_folder_unsafe`, nothing
  changed.

On Windows the agent's folder (`C:\Program Files (x86)\ossec-agent`, where
`ossec.conf`, `client.keys`, `wazuh-agent.state` and the version files
are) has no account of Wazuh's own:

- The client uses it only when it and every folder above it is a real
  folder (no reparse point) owned by SYSTEM, Administrators or
  TrustedInstaller, nobody else may delete, rename or re-permit any of
  them, and nobody else may create anything in the agent's folder or its
  parent. Otherwise `agent_folder_unsafe`. No account with fewer rights
  than the client's can then change anything there, so names in the
  folder are used as paths.
- Every file is opened without following a reparse point and taken only
  when it is a plain file with one link, with the same bounds as on
  Linux.
- A write creates a new file next to the old one with its final security
  descriptor from the first moment (owner Administrators; SYSTEM and
  Administrators full control, nothing inherited), syncs it, checks that
  the name still holds the file that was read (volume, file index, size
  and last write; `file_changed` otherwise) and moves it over the name in
  one step. Unchanged text is not written when only SYSTEM,
  Administrators and TrustedInstaller have rights on the file.
- The MSI installs with `msiexec /i <file> /qn /norestart`, a fresh install
  with `WAZUH_MANAGER` and `WAZUH_MANAGER_PORT` as properties: the one
  place job text reaches a command line. The address passed the check of
  `manager.address` (an IP literal or labels of `[A-Za-z0-9-]`), so it
  can't hold a space, quote, `=` or `;` that would add a property; it doesn't
  start the service, the job does (`WazuhSvc`, set to start
  automatically).

### The policy file

`ensure` and `manage` place the configuration-check (SCA) policy the
server generated for the installation, when the job carries `sca_policy`:

```json
"sca_policy": {"name": "neodesk-client-1a2b3c4d.yml", "sha256": "<64 hex digits>", "content": "policy:\n  id: …"}
```

The server sends it while the connection's switch "Check the NeoDesk
client's settings with Wazuh" is on (off by default), one text per kind
of device: its system (Linux, Windows), its product (NeoDesk Desktop, the
Companion, NeoDesk Headless) and its access policy. The server writes the
name `neodesk-client-<8 hex digits>.yml`, the digits the start of the
SHA-256 of the text without its `file:` line, so a changed policy is a
changed name. The policy's id is `neodesk_client`; its checks have
NeoDesk's ids 950000 to 950099. The text holds this installation's ID
server, relay and key, and the connection's minimum client version, each
only after it matched a strict pattern; the only commands in it are the
package manager's version query (`dpkg-query -W <package>` or
`rpm -q <package>`, Linux only, only with a minimum version, the one the
device's system name says it uses), with nothing of the device's or the
job's text in them.

A check that can't apply to a kind of install is left out of that
kind's text rather than reading "not applicable" or failed. macOS gets no
policy yet. Elsewhere:

- On Windows the version check reads `HKEY_LOCAL_MACHINE\SOFTWARE\NeoDesk\<app name>`,
  value `Version`, which NeoDesk Desktop and NeoDesk Headless write at
  install, at an update and at each start of their service, for the exe
  installer and the MSI alike. Clients released up to 1.6.0 don't write
  it and fail the check until they are updated: the check's first rule
  asks for the key, so a missing value reads as failed in Wazuh, not as
  "not applicable".
- The Companion gets a policy only when its identity says `companion`
  (the MSI's install-time file with `companion=Y`); its ID server and
  key checks read that file. It has no version check: its version
  counts on its own and is not the client version the minimum names. One
  built by the console's generator has its server in the signed config,
  which no check can read, and gets no policy.
- Linux has a version check only when the device's system name says
  whether it uses dpkg or rpm. NeoDesk Headless from the tar.gz has no
  package to ask and fails the version check: set no minimum version for
  such a fleet.
- On every system a pre-release of the minimum itself counts as older:
  with a minimum of 1.6.0, 1.6.0-rc.4 (1.6.0~rc.4 in a package) fails and
  1.6.1-rc.1 passes.
- The unattended check (Desktop) follows what the server decides for the
  device: the organization's connection mode first (`ask_always`: off,
  `unattended`: on), then the device's access policy; it is there only
  when that says off, and not at all without a mode and an access
  policy.

A changed policy reaches devices only through the connection's agent
rollout while it is on. A single device's `ensure` or `manage` carries
the policy as it is at that moment. A rollout run that can't read this
installation's ID server or key judges no device by its policy, so a
value missing for a moment changes no name; switching the policy on or
off, or another minimum version, starts a new judgement for the
rollout's stop.

- `name` is `neodesk`, then up to 56 of `[a-z0-9_-]`, then `.yml`: no
  file of Wazuh's has such a name. `content` is the policy's text, 1 byte
  to 256 KiB, without NUL; `sha256` its SHA-256 in hex. A policy that
  fails any of this is `invalid_job`, nothing runs. The client never
  builds or changes policy text.
- The file goes next to `ossec.conf` (`/var/ossec/etc/<name>`, on Windows
  the agent's folder) like the other files: through the folder handle,
  staged, `root:wazuh` 0640 on Linux, SYSTEM and Administrators on
  Windows. Not into Wazuh's `ruleset/sca`, which the agent loads whole and
  its packages replace.
- It is written before the block, which names it by its full path in
  `<sca><policies><policy>`. Wazuh adds the policies of a second `<sca>`
  element to those of the first, and the path holds no `etc/shared/`, so
  the agent treats it as a local policy (its commands run).
- A failure after the write takes it away again with the block. A
  finished job whose policy has another name than NeoDesk's state, or
  that has none, removes the earlier file. `remove` takes it with the
  agent's folder.
- Wazuh can take until the agent's next scan (12 hours by default) to
  show a new or changed policy, and until then show none or the earlier
  policy's results: the agent evaluates it right after the job's
  restart, but in the first seconds after a start the agent's event
  buffer is often full and drops the policy's results. A later restart
  meets the same full buffer.
- Its text is in no log line, result or report. Its name is in the
  report's `policy` (below): the server's rollout compares it with the
  name the device should have and sends `ensure` (`manage` for an
  adopted agent) when they differ in a report newer than the device's
  last job.
- On Linux the `wazuh` group can write `/var/ossec/etc`, so Wazuh's own
  account could replace the file and have root run its commands at the
  next scan. That gives it nothing new: the same account can already
  edit `ossec.conf` and add a command root runs. On Windows only SYSTEM
  and Administrators can.

### NeoDesk's block

NeoDesk's part of `ossec.conf` is a second `<ossec_config>` root at the end
of the file between two exact lines:

```xml
<!-- NeoDesk begin: managed by NeoDesk, changes here are replaced -->
<ossec_config>
  <client>
    <server><address>wazuh.example.com</address><port>1514</port><protocol>tcp</protocol></server>
    <enrollment><enabled>no</enabled></enrollment>
  </client>
  <labels>
    <label key="neodesk.device_id">123456789</label>
    …
  </labels>
  <localfile>…the device audit file, with audit_file…</localfile>
  <sca><policies><policy>/var/ossec/etc/neodesk-client-1a2b3c4d.yml</policy></policies></sca>
</ossec_config>
<!-- NeoDesk end -->
```

It holds the manager (`<client><server>`; not for `manage`),
`<enrollment><enabled>no` (no enrolment through port 1515), the three
labels, with `audit_file` a `<localfile>` for the device audit file with
`log_format` json and `only-future-events` no, and with `sca_policy` the
policy file. Values are checked as above and XML-escaped. The report's
`manager` is the block's server, else the first one of the file.

The client finds the two lines with a scanner that knows XML comments and
CDATA: a marker inside another comment or inside CDATA is text, not a
marker. It reads bytes, so any UTF-8 text in the file is safe. Only a
begin line followed by an end line, both outside any other comment or
CDATA, is the block. A begin without an end, a second begin, or an end
before a begin ends the job with `config_failed`, nothing changed.

The client rewrites only the block it wrote: the text between the markers
must be exactly one `<ossec_config>` element, with nothing but white
space and comments around it, and the block's digest must be the one in
NeoDesk's state. On an agent this job installed there must be no block,
and one is appended at the end. Any other block (changed, removed, or
there without NeoDesk's record) is left as it is and the job ends with
`block_changed`. The replacement covers exactly the block's lines;
nothing after the end marker's line is consumed. A result larger than the
1 MiB the client reads of `ossec.conf` is refused with `config_failed`
before anything is written. Unchanged text with the fixed owner and mode
is not written.

## The answer

Every final answer of a `wazuh_agent` run is a `fleet.run` result with these
members besides `run_id`, `started_at`, `finished_at`:

```json
{
  "exit_code": null,
  "code": "",
  "output": "The Wazuh agent 4.14.11 is installed and connected (agent 017).",
  "changes": ["installed", "config", "keys", "service"],
  "wazuh_agent": { "…": "the report, below" },
  "snapshot": {"kind": "wazuh_agent", "status": "ok", "collected_at": "…", "data": { "…": "the report" }}
}
```

| Status | When |
|---|---|
| `ok` | Done; for `ensure` the agent is connected. |
| `error` | `code` says why: `invalid_job`, `unsupported_action`, `no_package`, `package_newer_than_manager`, `agent_newer_than_manager`, `agent_not_managed`, `agent_managed_elsewhere`, `version_unreadable`, `agent_folder_unsafe`, `file_changed`, `block_changed`, `rollback_failed`, `enrolment_missing`, `download_failed`, `download_too_large`, `hash_mismatch`, `install_failed`, `config_failed`, `keys_failed`, `service_failed`, `not_connected`, `busy` (another changing job ran for all of this one's time); for `remove` also `uninstall_failed`, for `manage` and `upgrade` `agent_missing`. |
| `permission_denied` | `not_elevated`. |
| `unsupported` | `unsupported_os` (a system Wazuh has no agent for here). |

`changes` names what this run changed: `installed`, `upgraded`, `config`,
`keys`, `service`, `removed`. `output` is a sentence for the console and never holds a
key, a path of `client.keys`' contents or anything the package manager
printed about the key.

The server takes a successful `ensure` only when its report names the
agent id and the `key_fp` of the registration it made for that run;
anything else ends the install (`not_confirmed`).

## The report (`wazuh_agent` snapshot)

The client sends it in the hourly snapshots (with the hardware inventory),
in each `wazuh_agent` answer, and for `action: report`:

```json
{
  "v": 1,
  "supported": true,
  "readable": true,
  "installed": true,
  "managed": true,
  "version": "4.14.11",
  "agent_id": "017",
  "key_fp": "<64 hex digits>",
  "manager": "wazuh.example.com:1514",
  "service": "running",
  "state": "connected",
  "last_keepalive": "2026-12-06T20:31:28Z",
  "last_ack": "2026-12-06T20:31:30Z",
  "error": "",
  "policy": "neodesk-client-1a2b3c4d.yml",
  "servers": [{"address": "wazuh.example.com", "port": 1514, "protocol": "tcp"}]
}
```

| Member | Source |
|---|---|
| `supported` | `false` on a system the job doesn't run on; the rest is then empty. |
| `readable` | Whether the client could read the agent's files. A client without full rights on Linux and macOS can't (the agent's folder is `root:wazuh` 0750). On a Mac whose background service takes work, that service sends the report. |
| `installed` | The service (`wazuh-agent.service`) or the agent's folder exists. |
| `managed` | NeoDesk's state is a valid record of a finished install with the same agent id and key fingerprint as `client.keys`. |
| `version` | `VERSION.json` (4.12 and later), else `VERSION="v…"` in `bin/wazuh-control`. |
| `agent_id` | The first field of the first line of `client.keys`, only when it is 3 to 9 digits. |
| `key_fp` | The fingerprint of the fourth field of that line (above), only when it is 64 hex digits; empty otherwise. |
| `manager` | The first `<server>` of NeoDesk's block, else of the file: `address:port`. |
| `policy` | The `policy` of NeoDesk's state (the policy file NeoDesk placed), `""` without a record or a policy. Always present; the server judges no device by a report without it (a client from before). |
| `servers` | With `managed`, the managers NeoDesk's record keeps reachable in an isolation (`address`, `port`, `protocol`); empty otherwise. |
| `service` | `running`, `stopped`, `missing`, `unknown`. |
| `state` | `status` of the agent's state file `wazuh-agentd.state`: `connected`, `pending`, `disconnected`; `stopped` when the service doesn't run, `not_installed`, `unknown`. |
| `last_keepalive`, `last_ack` | From the state file, as RFC 3339 UTC, empty when the file has none (4.14.11 leaves `last_keepalive` empty while connected; `last_ack` is set). |
| `error` | A short code when something could not be read: `not_readable`, `keys_unreadable`, `state_unreadable`, `folder_unsafe`. |

Never in the report, a result, a log line or an error text: the key, any
field of `client.keys` but the first, `authd.pass`.

### What authenticates the report, and what it can't prove

The report travels in the telemetry of a verified heartbeat: sealed to the
server's key and signed with the device's own key, which the server pinned
when the device enrolled with NeoDesk. So it proves that the NeoDesk client
holding device D's key sent it. It does not prove that it is true: an
administrator of D controls the files the client reads (and the client
itself), so D's report can name any agent id, version and state.

What it can't fake is a key it never had. The server takes a report as
proof of a link (W60, W70, "reported") only when it names an agent NeoDesk
registered for D's device row, Wazuh still lists that agent with the
registration time NeoDesk recorded, and the report's `key_fp` is the
fingerprint NeoDesk recorded for that registration. A report that is
missing or older than 26 hours ends the proof. A report that names an
agent without that (one NeoDesk didn't register for D, or with another
fingerprint) proves nothing; it becomes the strongest suggestion
(`device_report`), which a person confirms. Version and state from a
report are shown as what the device says; whether the agent is connected
comes from Wazuh.

## The enrolment key

The server reserves the install first (one per device and connection),
then registers the agent with `POST /agents` under the name
`<host name>-<device id>` (the host name reduced to `[A-Za-z0-9_.-]`),
reads back its registration time, puts it into the connection's agent
group when the connection names one, and keeps the registration with the
key's fingerprint. It reuses an agent it registered before only when
Wazuh's id and registration time are still the recorded ones; when they
can't be read it refuses.

The key is sealed with the integrations' Box into the table
`wazuh_enrolments`, bound to the install's `ref`, the fleet run, the
device row with its signing key, its organization and the connection's
generation, with an expiry of 24 hours, the time the command waits for its
device. The fleet command in the database holds no key: the server adds
`enrolment` while it builds the sealed answer for the device, and only
when the answer is sealed and everything it is bound to still holds.
When any of them changed (the connection switched off, deleted or
re-pointed; the device deleted, re-keyed or moved; the run cancelled or
timed out), the install ends: the key row is deleted, the waiting command
is withdrawn before it goes out, and the registration is removed from
Wazuh, or noted for removal by the job when Wazuh can't be reached. The
key row is deleted too when the device's answer confirms the agent and the
key's fingerprint. Deleting the row never needs the key.

After a successful answer the device's state is `installed` until a sync
of Wazuh has seen that agent connected after the install; `connected`
always comes from Wazuh.
