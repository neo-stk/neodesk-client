NeoDesk Desktop 1.7.0 encrypts TCP and RDP tunnels, closes a security hole in NeoDesk Headless and tightens what a caller's app may send. It works with every NeoDesk server from 4.0.0 on. This release also carries NeoDesk Headless 1.7.0 in the same signed `SHA256SUMS`.

## Security fixes

- TCP and RDP tunnels are encrypted between the two computers. Before, NeoDesk carried what runs in a tunnel as it came. **Both computers need this version for it.** When one side has an app without this, the tunnel still runs, but without NeoDesk's encryption. [GHSA-wc93-fqvr-8vxj](https://github.com/neo-stk/neodesk/security/advisories/GHSA-wc93-fqvr-8vxj)
- NeoDesk Headless: when the server's address starts with `http://`, somebody who can change the traffic to the server could open a terminal or reach files without a password. Headless with an `https://` address wasn't affected. [GHSA-3qfc-9254-r3c4](https://github.com/neo-stk/neodesk/security/advisories/GHSA-3qfc-9254-r3c4)
- The app completes the key exchange with the server before it sends anything, and follows the server's setting for the oldest key exchange in every session.
- A WebSocket connection takes only encrypted messages once it is encrypted.
- Clipboard contents and files are taken only in a remote desktop session, and copied files are handed out only where they were offered. The app limits how much clipboard data it unpacks at once.
- Downloads stay inside the folder the person chose.
- A caller's sound plays only during a call the person accepted.
- Virtual displays change only with the keyboard permission and with View Only off.
- A browser sign-in opens only web addresses. Links and sign-in codes stay out of the logs.
- Discovery answers only on the local network.
- Linux and macOS: the app's local sockets check which program is on the other end.

## Updating

- From 1.6.1: install over it, or let the app update itself. The server can stay on its version.
- **NeoDesk Headless doesn't update itself.** Install the new package on each computer, see [Update it](https://docs.neode.sk/console/servers-without-a-desktop/#update-it).
- **Update both ends of a tunnel**, see above.
- **NeoDesk Headless with an `http://` server address** refuses a session that needs the server to vouch for the caller. A device password works as before where the policy allows it. Give the server an HTTPS address and join the computer again with it: changing the address with `--option` has no effect on a computer that has joined.
- **The remote printer is gone from the Windows apps for now.** It could be set up but never started, so nothing printed on it arrived. The update removes the printer, its driver and its port. Jobs that come in from other computers still print. The printer comes back in the next version.
- Windows: a silent install with `FIREWALLRULES=0` adds no firewall rules, with the MSI and the exe. Updates keep that choice.

## What's new

- **Who is calling.** The question to allow a session and the bar at the top name the person and the organization when the server confirms them.
- **Tunnels say why they end.** The caller hears why the other computer ended a tunnel.
- **Files are compared by content** before a transfer continues or a file counts as identical.

## Fixes

- Two tunnels used at the same time reach their own targets. The computer that opens the tunnels needs this version.
- The sign-in shows the methods the server offers.
- When privacy mode is turned down, the caller hears why and where the person at the computer can allow it.
- Block user input is in the session's More menu, under Their computer.
- Windows: Unicode text from tools such as KeePassXC arrives in the right order. An install that leaves an old library behind says that it failed.
- macOS: an update checks the new app and says when it went back to the old version. A running background service is replaced.
- Linux: the picture is decoded in software on computers with an NVIDIA card. The Wayland login screen shows completely, and more login screens are recognised.
- Results of tasks from the console are sent again until the server has them.

## Known issues

- A picture copied on Windows can arrive on Linux shifted by three pixels (neo-stk/neodesk#1281).
- Folders downloaded on Windows leave out hidden files, and a folder stops at a file that is locked. A download that breaks off can leave a half file behind.
- When a remembered password changed on the other computer, a tunnel can send the old one until sign-ins are blocked for a minute.
- With two-factor sign-in, a tunnel asks for the code again for each new connection (neo-stk/neodesk#1304).
- Linux: Show my cursor needs the library `libxkbcommon-x11` (neo-stk/neodesk#1306).
