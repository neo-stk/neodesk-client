NeoDesk Companion 1.1.0 encrypts TCP and RDP tunnels and tightens what your team's app may send. It works with every NeoDesk server from 4.0.0 on.

## Security fixes

- TCP and RDP tunnels to this computer are encrypted when your team's app has the new version too. Before, NeoDesk carried what runs in a tunnel as it came. [GHSA-wc93-fqvr-8vxj](https://github.com/neo-stk/neodesk/security/advisories/GHSA-wc93-fqvr-8vxj)
- The Companion completes the key exchange with the server before it sends anything.
- A WebSocket connection takes only encrypted messages once it is encrypted.
- Clipboard contents and files are taken only in a remote desktop session. The Companion limits how much clipboard data it unpacks at once.
- Your team's sound plays only during a call the person accepted.
- Discovery answers only on the local network.

## Updating from 1.0.1

- Installed Companions on Windows and macOS take this version from the server they are paired with, once the server has imported it (automatically within 6 hours). The server can stay on its version.
- Windows: a silent install with `FIREWALLRULES=0` adds no firewall rules. Updates keep that choice.

## What's new and fixed

- The question to allow a session names the person and the organization when the server confirms them.
- When privacy mode is turned down, your team hears why and where the person can allow it.
- macOS: an update checks the new app and says when it went back to the old version. A running background service is replaced.
- Linux: the Wayland login screen shows completely.
- Results of tasks from the console are sent again until the server has them.

## Known issues

- macOS: tasks that need administrator rights, Wazuh agent jobs, lock screen and isolation aren't built yet (neo-stk/neodesk#885, #977).
