# Device response actions on the client

How the NeoDesk client carries out the response actions a NeoDesk server
sends: end sessions, lock the screen, message the user, block new
sessions, isolate from the network, and the heartbeat nudge. The wire
format is the server's (WIRE-RESPONSE.md, version 7); this page says what
the client does with it and where. The code is in `src/response/`.

## Where it runs

Everything runs in the device's server process, the one that seals the
heartbeat and opens the sealed answer:

| Build | Server process | Lists |
|---|---|---|
| Windows Desktop, the installed Companion, Windows Headless | the service's, as LocalSystem | all six |
| Linux Headless | root | nudge, end sessions, block, lock, isolate (with working nftables) |
| Linux Desktop | the signed-in person's (root at the sign-in screen) | nudge, end sessions; message with zenity or kdialog installed; lock (the person's own session, or every session as root at the sign-in screen) |
| a Linux Desktop its server manages | the signed-in person's, and the background service as root | nudge, end sessions and message with zenity or kdialog (the person's session); lock and isolate (the service, with working nftables) |
| macOS Desktop | the signed-in person's | nudge, end sessions, message |
| the Companion on a Mac its server manages | the signed-in person's, and the background service as root | nudge, end sessions and message (the app); lock and isolate (the service) |
| Linux Companion, and any other incoming-only app that isn't an installed Companion | the person's | nudge only |

An installed Companion is the one whose installer wrote `companion=Y`: the
MSI with `SERVER` on Windows, the background service's install on a Mac
(`docs/root-channel.md`). Nothing writes it on Linux.

A lasting state (block, isolation) is taken only where the privileged
process owns it. On an unmanaged Linux or macOS desktop the server process
runs as the signed-in person, who could edit the state file, the servers
and the ledger, and it changes between root and the person when someone
signs in: they list neither the block nor the isolation, and the server
blocks on its side alone and says so. The exception is a desktop its server
manages, a Linux desktop (`docs/root-channel.md`) or a Mac: there the
background service as root owns the isolation and lists it.

On a Mac its server manages, the background service owns the isolation: it
asks the server itself (`docs/root-channel.md`), keeps the state file and
the rules, and reports. The app never holds the state; it asks the service
for the note its window shows. The block stays with the server: every
session to such a Companion comes through the server's relay.

The capabilities are `heartbeat_nudge_v1`, `response_end_sessions_v1`,
`response_block_sessions_v1`, `response_lock_screen_v1`,
`response_message_v1` and `response_isolate_v1`.

## The nudge

The ID server sends `NdHeartbeatNow` (`RendezvousMessage` member 1001).
Over UDP the client takes it only from the ID server's address; over TCP
and WebSocket on its own connection. It wakes the heartbeat loop, which
sends a sealed heartbeat with telemetry at once. At most one nudged
heartbeat goes per 5 seconds; a nudge inside that gap is remembered and
answered when it ends. Results of response actions go out with the next
heartbeat as soon as they are ready, at most 3 seconds later.

## One-shot commands

`response.end_sessions`, `response.lock_screen` and `response.message`
come in `telemetry_commands` of the sealed answer only. The client checks,
in this order: `v`, the members and their limits, with no control or
format characters (Unicode Cf) in a message (`invalid_command`), the
device id (`wrong_device`), the key fingerprint (`wrong_key`) and the
expiry by the server's clock: `server_time` of the answer plus the time
since it arrived on the monotonic clock (`expired`). Each action runs once
per `action_id`: the ledger `<app>_response_actions.json` next to the
config (owner-only) keeps the result until the command's expiry plus 24
hours, and a command sent again gets that result.

- End sessions closes every incoming connection as the console's
  disconnect list does and waits up to 8 seconds for them to close. It
  reports the number and their kinds.
- Lock screen: the signed-in sessions this process may lock. Windows locks
  each session someone is signed in to (`LockWorkStation` in its own session,
  the system's `rundll32 user32.dll,LockWorkStation` started in the others)
  and checks each is locked; Linux runs `loginctl lock-session` and reads
  logind's `LockedHint` afterwards — the root service for every person's
  graphical session, a non-root desktop process only for the person's own,
  since it can lock no one else's; on a Mac
  the service starts its own program in the session at the screen, as the
  person, which calls macOS's `SACLockScreenImmediate`, and reads
  `CGSSessionScreenIsLocked` afterwards. The result
  is `done` only when every session is locked. It is `failed` with the code
  `failed` and how many were locked when one is known to be open, and with
  the code `lock_unconfirmed` ("not known") when none is known to be open
  but the desktop doesn't say whether it locked. Only Linux sends that one.
- Whether a Linux screen is locked (`linux_lock.rs`): Xfce's locker and
  light-locker never set `LockedHint`, so for every session without it the
  running locker is asked `GetActive` over the session bus. The client
  starts its own program for that (`--nd-lock-probe`) as the session's
  account, with the uid from logind and no other group; it prints `locked`,
  `open` or `unknown` and is ended after 5 seconds. An `unknown` is asked
  once more a second later.
  - Locked: any screen saver name on the bus says active.
  - Open: none does, and a running locker says not active, under its own
    name (Xfce, GNOME, KDE, Cinnamon, MATE) or under
    `org.freedesktop.ScreenSaver` when the process that has that name is a
    known locker.
  - Not known: everything else, such as no locker, no answer in time, or a
    service that only keeps the screen awake. Also an account with several
    graphical sessions: they share one bus, so an answer there doesn't say
    which session it is about.
- The message window (Windows): `WTSSendMessageW` from the service into
  the signed-in session, on top, with one OK button, the title and the
  text as plain text, "From your IT" with the organization's name above
  the text in the device's language, and the system's own OK label. It
  reports `running` when shown, `done` on OK, `timeout` after
  `wait_seconds`. A second message waits for the first; more than five
  waiting are refused `busy`. The window's close box counts as OK:
  Windows has no message box without one.
- The message window (Linux Desktop): zenity, or else kdialog, run in the
  session of the person at the screen (`desktop_message.rs` and
  `linux_message.rs`), with the same results. Nobody signed in, or a
  display that can't be told for certain, is `no_user_session`.

- The message window (macOS): `CFUserNotificationDisplayAlert`, the
  system's own alert, from the app in the signed-in person's session, with
  the same texts as on Windows, one OK button and no close box. The app at
  the login window answers `no_user_session`.

## Lasting state

`response_state` is read from every sealed answer and kept in
`<app>_response.json` next to the config (owner-only). The rules of the
wire format's section 5 are in `state.rs` and tested there with a fake
clock and a fake firewall: newest revision wins, the isolation waits 10
minutes (monotonic clock) for a sealed answer that carries its revision
and rolls back with `server_unreachable` without one, a confirmed
isolation holds without the server, `until` counts from the server's
time, three sealed answers without a state over 5 minutes release with
`server_silent`. `response_report` goes into every verified heartbeat.

At the start of the server process the saved state goes back in force
before the rendezvous connections open, with the addresses saved, without
asking DNS. Rules the firewall kept (Windows keeps them over a reboot; on
Linux the boot unit loaded them) stay as they are when the firewall
enforces them. When the rules can't go back yet (the firewall service not
up, a failed call), the device tries again at every tick for five minutes
and reports not isolated meanwhile, `failed` with the reason; only then it
gives the isolation up. A higher revision that applies meanwhile is
reported at once. A restart inside
the confirmation window starts the 10 minutes anew; `until` counts from
the saved end on the wall clock, since the monotonic clock doesn't survive
a restart. Rules with no saved isolation behind them (a process stopped in
the middle of an isolation, before it saved the state) are removed once
after the start; the server sends the isolation again if it still stands.
A state file that is there and can't be read (cut short, damaged) never
opens the device: rules of NeoDesk's found at the start stay in force, the
report says `isolated` with the code `state_unreadable`, and the next
sealed answer's state settles it, whatever its revision. Every member of
the saved state has a default, so a later build that adds one reads the
file of an earlier one.

While isolated the device checks at every tick (15 seconds) that its rules
are in force: on Linux that its table is there with its chains, on
Windows that the firewall service runs and no profile is off, and every
two minutes that every rule is enabled in the active policy store. Rules
that went (`systemctl reload nftables` and other `flush ruleset`, a policy
refresh) go back at once; when they can't, the report says not isolated,
`failed` with the reason, and the device tries again as after a start.

A new revision that keeps a confirmed isolation stays confirmed, also when
the list changes: the device's own configured servers and the addresses
already allowed stay in the list, so a new list can't cut it off. A new
set of rules replaces the one in force without a moment between them: on
Linux nftables loads the new table in one transaction, which changes
nothing when it fails; on Windows the new set goes in before the old one
goes out (Windows Firewall has no transaction; while both are in force
only what both allow passes) and a failed new set is removed alone. When a
new revision fails to apply, the isolation in force stays; where it didn't
(checked), it goes back as it was; if that fails too, the device is not
isolated and reports so with the failure's code. A revision that blocks and isolates, where the block took
effect and the isolation didn't, is reported `failed` with the isolation's
code. A command's expiry counts from when the answer arrived, also when a
lasting state of the same answer took its time.

### Block new sessions

While in force every new incoming session is refused at its login with
the reason `sessions_blocked`, the server's reason for the same refusal,
which the apps show as "Blocked by your IT"; direct and relayed, and again
when a login that waited for a second factor or the person's click would
be let in. Running sessions go on. Pause is locked as the servers are: only an administrator
of the device pauses while a state is in force, and the answer to a paused
heartbeat carries the state like any other heartbeat's.

### Isolation

Each platform's rules carry NeoDesk's own name, and the removal takes
exactly those:

- Linux: the nftables table `inet neodesk_isolation` (one transaction
  replaces it), IPv4 and IPv6. Its base chains come before other tables'
  at the same hooks and a drop there is final, so no rule another product
  adds lets traffic past it. Without working nftables Linux doesn't list
  the isolation (iptables isn't used: a rule inserted above a jump would
  pass it). Routed and NATed traffic of containers and VMs is dropped too;
  VMs on a plain bridge (without `br_netfilter`) and macvlan or ipvlan
  containers don't pass the forward hook and aren't covered.
  At boot: every apply also writes the rules to
  `/var/lib/neodesk-isolation/isolation.nft` and every release removes
  it. The folder is the isolation's own, root's alone (0700; not
  `/var/lib/neodesk`, the home of the NeoDesk server's account on a host
  that runs both); the device writes into it only when the folder and the
  script are root's and nobody else can write them, through a new file
  opened with `O_NOFOLLOW | O_EXCL`. A failed write leaves the live table in
  force and is tried again at every tick; only a failed load of the rules
  is a failed apply. The oneshot unit `neodesk-isolation.service` (ordered
  after `nftables.service` and `firewalld.service`, whose start flushes the
  ruleset, and before `network-pre.target`) loads it before any interface
  comes up, and only when the folder and the script are root's alone; the
  service takes over once it runs. The unit ships with the NeoDesk packages
  (Headless and Desktop). Removing the package releases the isolation for
  good (the prerm reports it released and the server takes its isolation
  back), so a reinstall of the same product stays released and the console
  shows it released, by whom. Replacing Headless with Desktop or the other
  way round isolates again once the new installation is joined and its
  service is approved, because the other product keeps its own state file.
- Windows: Windows Firewall block rules named `NeoDesk-isolation-<n>-<i>`
  in the group "NeoDesk isolation".
  A block rule wins over every allow rule, so NeoDesk adds only block
  rules, and what no rule names passes: everything to every address
  outside the allow list (IPv4's link-local and multicast ranges among
  them, whole); to the allowed addresses their other ports and ICMP; to
  IPv6 link-local and multicast addresses as strictly as IPv4's, TCP, UDP
  but DHCPv6 to its servers' group `ff02::1:2` on 547 and DNS to a
  link-local resolver the system is configured with, and ICMPv6 but
  neighbour discovery and router messages; inbound every new TCP
  connection, UDP but DHCP's answers to the client ports 68 and 546 from
  the servers' ports 67 and 547, ICMP but the errors (path MTU discovery)
  and neighbour discovery from the local link; and every IP protocol but
  TCP, UDP and ICMP both ways to and from every address but loopback, a
  rule per protocol number and direction, since a rule takes one number
  (about 500 rules). Unicast DHCP renewal works: the DHCP servers the
  interfaces got their leases from are allowed on UDP 67.
  Answers to the device's own connections pass as Windows Firewall tracks
  them. The rules are in the group "NeoDesk isolation"; one PowerShell
  process adds a set through the firewall's COM interface, and a new set goes
  in before the old one goes out. The rules for TCP, UDP and ICMP go in first:
  other connections, new and open ones, are cut within a few seconds. The rules
  for the other IP protocols follow, and the device reports the isolation once
  every rule is in and counted. That takes from several seconds to over half a
  minute on a slow computer. The same process first reads every profile of the
  active policy store (`Get-NetFirewallProfile -PolicyStore ActiveStore`,
  where Group Policy, MDM and the local settings meet) and adds nothing
  when a profile is off or keeps local rules out of force ("Apply local
  firewall rules: No"); after adding it checks that every rule is enabled
  in the active policy store. Either way the device refuses
  `firewall_unavailable` and removes the new set. Windows Filtering Platform filters were
  the other choice; firewall rules can be listed, read and removed with
  the system's own tools by an administrator, and need no native code.
  When the Windows Firewall service doesn't run or a network profile is
  off (as when another product took over the firewall), the device
  refuses to isolate with `firewall_unavailable`.
- macOS: the pf anchor `com.apple/000.neodesk.isolation`, every rule
  `quick`. pf's main rules call the anchors below `com.apple/` in the order
  of their names, so it comes before macOS's own. The device refuses to
  isolate (`firewall_unavailable`) when the main rules don't call them, or
  when a rule or another product's anchor comes first; empty main rules are
  loaded from `/etc/pf.conf`. pf is enabled with a reference of NeoDesk's
  own (`pfctl -E`, its token in `/var/run/neodesk-isolation.token`), which a
  release gives back, so pf is off again when it was off before. The first
  isolation clears pf's states, which would carry connections past the new
  rules; `flags any` takes in the open connections to the allowed servers.
  At every tick the device checks that pf is on, that the main rules still
  reach the anchor and that every rule is in it. A restart of the Mac
  empties pf: the rules go back when the service starts, which launchd does
  without waiting for a sign-in. Until then, for the first seconds, nothing
  is isolated.
  DHCP goes out from root's programs only, as macOS's own DHCP client is
  one. So an isolated Mac still gets its address renewed, and the DHCP
  server of its network stays in reach.

What stays open: loopback; DHCP (UDP 67/68, DHCPv6 546/547) and ICMPv6
neighbour discovery and router advertisements; DNS (UDP and TCP 53) to
the resolvers the system is configured with, read again every 15
seconds; each allowed address on its allowed ports. The allow list gets
the device's own API, ID and relay servers on top, and the managers of
the Wazuh agent NeoDesk manages, as its record names them (the job's
manager for an agent NeoDesk installed, those of the agent's own
configuration for one it took over; each on its port over TCP or UDP as
the agent uses it), with the ports of the same role. A `null` list (an isolation the server took over from the device's report) keeps the list in force; with none in force the device doesn't isolate. Names
are resolved when the list is applied and every 5 minutes; addresses a
name no longer resolves to stay allowed until the next isolation. If the
server's own `api` or `signal` entries don't resolve, nothing is
isolated (`server_unresolved`). A failure while applying removes what was
added and reports `failed`: the device is never half isolated.

The rule text for a sample list is in
`src/response/testdata/windows-rules.txt`; the test
`windows_blocks_everything_it_doesnt_name` walks it the way Windows
Firewall does for packets that must pass and packets that must not.

Connections opened before the isolation are cut: on Linux their packets
out are dropped (the output chain allows only the allow list); on Windows
the firewall checks existing connections again against the new rules (the
harness sends a request on a TCP connection to an outside address before
isolating, and on the same connection after: it is reset, where an orderly
close by the far end would fail the check; measured over IPv4, the runners
have no IPv6).

While isolated the client takes sessions through the relay only, and the
home window and the Companion show "Isolated by your IT" with the
organization's name and the end time (option `nd-isolation-note`).

### The local way out

An administrator of the device releases the block and the isolation:

```sh
neodesk --release-response            # Linux and macOS as root, Windows elevated
```

The server process does it (on a Mac its server manages, the background
service, which takes the command from root alone), writes `client.response.released` to the
device audit file, and reports `released_by: local_admin` with its next
heartbeat; on Linux and macOS the command releases the rules
itself when the service doesn't run. The uninstallers' `--lift-resource-rules`
removes the rules too, and an administrator's `--import-config` releases
first. While a block or an isolation is in force the device's API, ID and
relay servers change only through an administrator of the device (the
window's settings, a server's strategy and a policy can't change them),
and such a change releases both first.
