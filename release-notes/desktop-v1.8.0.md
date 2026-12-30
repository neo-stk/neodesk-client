In NeoDesk Desktop 1.8.0 the chat under the session bar takes text again, joining a server shows whose key it is, and managed Linux desktops do what managed Macs do. It works with every NeoDesk server from 4.0.0 on. It carries NeoDesk Headless 1.8.0 too, in the same signed `SHA256SUMS`. This release also closes security problems, so please update soon.

## Before you update

- **From 1.6.1 or 1.7:** install over it, or let the app update itself. A Mac with 1.5.0 can't update itself, download 1.8.0 there by hand.
- **With a proxy in the settings:** check first that it works. NeoDesk connects only through it. A computer with a wrong one is offline until the setting is right, and Home says so. A plain `host:port` counts as a socks5 proxy. The support chat and connections over WebSocket use the proxy too.
- **Servers without HTTPS:** a join shows the server and its key and asks an administrator before the server may manage the computer. In a script, add `--key` and the server's key to `--join`. The commands in the console have it from NeoDesk Server 4.3.6 on. Computers that already allow their server keep it that way, and servers with HTTPS need nothing new.
- **Linux, after removing NeoDesk and installing it again:** the computer is still joined, but an administrator has to allow the server again with `sudo neodesk --allow-server`. A managed Linux desktop has to join again with its https link instead. An update needs neither.

## Added

- **Managed Linux desktops:** `sudo neodesk --join <link>` with an https link lets the server manage the computer once somebody approved it in the console: tasks with administrator rights, also while nobody is signed in, network isolation and locking the screen. `sudo neodesk --leave-server` ends it.
- **Lock** from the console works on other Linux desktops too, for the person who runs NeoDesk.
- **Share idle time with the server**, under **Settings**, **Security**, **Permissions**: for alert rules on idle time. It is off, and an organization's policy can set it. The app sends whole minutes. It needs NeoDesk Server 4.3.7.
- **A terminal and files on a managed Mac while nobody is signed in**, when its organization switched that on (neo-stk/neodesk#1283).
- Alert rules on disk use get the computer's own fullest disk, without USB disks and network drives. It needs NeoDesk Server 4.3.7.

## Changed

- **On a line that changes,** the picture stays smooth through a short hiccup and is back to normal within seconds. On a slow line it stays current instead of falling behind (neo-stk/neodesk#1301).
- **A first install on Linux or a Mac** takes over what the person who installs it had set, and passwords, two-factor authentication and other locked settings only from an administrator. An update keeps everything.
- A computer stays reachable when its server answers from more than one address or changes its address.
- `neodesk` commands that change settings, run as root, save them for the service also while it is stopped.

## Fixed

- **Chat:** the person at the controlled computer can type again in the chat under the session bar (#517).
- Text, files, links and pictures in chats and tickets are no longer lost, for example when a connection breaks.
- A folder is copied with its hidden files (#515), and files that couldn't take their name are named.
- The app stays open when a connection breaks while it sends, and the service keeps running when an install, update or join fails.
- **Windows and macOS:** removing a **DNS** entry from the console gives the computer its own DNS servers back (#514).
- A shared printer from the console that couldn't be added or removed is reported with the reason.
- **Windows:** an update with a setup file no longer leaves an install window open beside the app (#577).

## NeoDesk Headless

- **Terminal on Windows:** it opens with a standard account as the shell account, and with nobody signed in at the computer (neo-stk/neodesk#1513).
- **Updates on Linux:** NeoDesk Headless is in the package repository at pkg.neode.sk, so `apt` and `dnf` update it with the system.
- **Updates on Windows, and on Linux without a package:** Headless can update itself. That is off. NeoDesk Server 4.3.7 brings the switch and **Update now**, before that run `neodesk --option allow-headless-auto-update Y` as administrator. It waits for open sessions, and the old version comes back when the new one doesn't run.
- **Windows, once:** update an install up to 1.7.2 by hand with the `install.ps1` from this release. Don't only replace `neodesk.exe`.
- **Linux without a package, once:** update a portable install up to 1.7.2 to 1.8.0 by hand. After that it can update itself, once that is switched on.

## Known issues

- Linux: video is decoded in software on computers with an NVIDIA card (neo-stk/neodesk#1273).
- Linux (Xfce): the console can report a failed screen lock although the screen is locked (#589).

> [!WARNING]
> **Beware of support scams.** Only install NeoDesk if you asked for help yourself, from your own IT team or a company you already work with. If someone calls or messages you out of the blue and asks you to install it, for example claiming to be from Microsoft, your bank or the police, hang up and don't give them your ID or password.
