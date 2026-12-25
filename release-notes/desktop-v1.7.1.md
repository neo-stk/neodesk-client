NeoDesk Desktop 1.7.1 installs again where an antivirus program stopped 1.7.0, prints from remote Windows computers, and encrypts sessions in a quantum-safe way. It works with every NeoDesk server from 4.0.0 on. This release also carries NeoDesk Headless 1.7.1 in the same signed `SHA256SUMS`.

## Updating

- **If Bitdefender blocked 1.7.0 on a computer:** restart the computer once, then install 1.7.1 over it. Until the restart Bitdefender keeps refusing NeoDesk's entry under Apps and its shortcuts. Your settings stay.
- **If you had the remote printer in 1.6.1 and went to 1.7.0:** the printer was removed then. If it isn't back after the update, choose it again, in the installer or under **Settings**, **Advanced**, **Printing**.
- From 1.6.1 or 1.7.0: install over it, or let the app update itself. The server can stay on its version.
- **NeoDesk Headless doesn't update itself.** Install the new package on each computer, see [Update it](https://docs.neode.sk/console/servers-without-a-desktop/#update-it).
- **Check your proxy before updating** if **Connect over WebSocket** is on. These connections now go through the proxy in the app's settings. If that proxy doesn't work, the computer can't be reached afterwards.
- **Trusted devices:** set each one up once more, with "Trust this computer" when you enter the code. Both computers need this version.
- **A server that somebody without administrator rights sets** can't run tasks with full rights or change locked settings on Windows until an administrator allows it: with **Allow** on the app's Server page, or `neodesk --allow-server`. A server set before the update counts as allowed.
- **Macs and Linux desktops where nobody is signed in** give a session the sign-in screen only. A terminal, files and the file clipboard need somebody signed in. Headless is as before.

## Security

- On Windows, a server manages the computer only once an administrator allowed it, see above.
- While nobody is signed in to a Mac or a Linux desktop, a session is limited to the sign-in screen.
- Whether and where an installed app records incoming sessions can only be changed with the rights of Unlock.
- The app checks the server's signature on the rules it follows and on what the server says about a caller.
- Sessions, sign-ins, saved passwords and what the app reports to the server are encrypted in a quantum-safe way (ML-KEM-768 with X25519) when both sides can. That takes a NeoDesk server from 4.3.0 on, and this version on both computers.
- When the server requires encryption, the app refuses sessions and tunnels without it.
- The one-time password changes as soon as it has let someone in.
- A saved sign-in password for the other computer is typed only at its sign-in or lock screen.
- A download replaces a file only after a yes for that file.
- **Blocked IP addresses** under Settings, Security keeps single addresses and networks out.
- An isolation by the device's IT is put back in force when the firewall refused it for a while, and its end removes all of its rules.

## What's new

- **Request approval.** Below **More ways to connect** and in each device's menu: the other person gets the question right away, and no password goes out.
- **Print from a remote Windows computer** on your own printer. The printer uses a driver that comes with Windows, on x64 and ARM64. The app asks about one job at a time, and **Refuse all** refuses the waiting ones too. With **Print without asking** on, it asks again from the 11th job within a minute.
- **Faster tunnels.** One session carries all connections of a tunnel, and up to eight are set up at once. With two-factor sign-in a tunnel asks for the code once per window. Both computers need this version.
- **Direct connections over UDP** work between two computers behind home routers, with NeoDesk server 4.3.2 or newer. A line that went dead is noticed after about eight seconds. Switch it on with **Direct connections** in the settings.
- **A computer that moves to another server** drops the former server's device password and says so. The new server's tasks run on it, and a server from 4.3.2 on can take over its Wazuh agent.
- **Folders are copied with their hidden files.** Files that can't be opened are left out and named at the end.
- **Audit records wait for the server** for up to seven days, also through a restart or a crash. The server needs 4.3.1 for it.
- The licences of everything in the package are in it. About opens them.

## Fixes

- **Windows:** the setup no longer runs through a chain of small system programs, which some antivirus programs stopped. When Windows refuses a step, the setup says why. An update that hangs is given up, and the version before runs again. An install takes over the settings of a profile on a network share too.
- **Windows:** with NeoDesk Desktop and the Companion on one computer, a support invite opens in the Companion. Before, the Companion started again and again and the invite never opened. Both apps need this version.
- **Windows:** the first session window after the app's start shows its content right away. It could stay empty until its size changed (neo-stk/neodesk#1367).
- **Windows:** pasting files works when Windows refuses one of the names. The others are pasted, and a message names the ones left out.
- **Tunnels:** a tunnel keeps going while both sides send a lot. With **Connect over WebSocket** on, connections started at once no longer get lost.
- **Audit records** with very long names or paths reach the server.
- **Joining a server:** a computer whose name, folder and token were long together was refused by the server on every try, and nothing said so. That could happen at the first install and after a move to another server. It joins now, also on servers that are out already. 1.7.0 can have this too. This is the same in NeoDesk Headless.
- **Refused connections:** when your network has too many connections open at the server, the app says so and keeps trying. This needs NeoDesk server 4.3.2 or newer.
- **macOS and Linux:** a password set in the console while nobody is signed in on the computer is kept after the next sign-in (neo-stk/neodesk-client#472).
- **Short breaks:** files, terminals and tunnels survive an interruption of up to two minutes. The screen no longer locks under somebody who reconnected.
- **File transfers:** a file that can't be put in its place ends the transfer with an error on both sides. A full disk stops a download with the error.
- **Show my cursor:** Linux packages bring the library it needs, the screen stays visible without a compositor, the name shows with any installed font, and the caller hears when it can't work.
- **Linux:** recent sessions and favorites show without xdg-user-dirs. Letters typed quickly in the terminal arrive once. Voice calls use the default microphone. The session bar no longer covers the screen or takes the focus at the start. Desktops that offer the screen only in graphics memory, such as niri, can be captured.
- **macOS:** the screen locks at the session's end also when privacy mode was on. The background service runs from a checked copy of the app and goes back to the version before when an update doesn't last.
- **Privacy mode** ends the other remote desktop sessions of that computer.
- **Pictures** copied on Windows arrive without being shifted, and a screenshot stays until it is saved.
- **Switch sides** works with an ID that names its server or key.
- The start page says when the server can't be reached, and names the proxy when one is set. The Devices tab says when the server's key is refused or the server is busy.
- **Headless:** files open though nobody is signed in there; on Windows, Headless has to be updated for it. `--option` reaches the running service and says why an address can't be changed after `--enroll`. Headless no longer looks for updates it can't install.

## Known issues

- Windows: when somebody declines the prompt of a first install, a few prepared files stay in `C:\Windows\Temp` until the app is installed.
- Linux: video is decoded in software on computers with an NVIDIA card (neo-stk/neodesk#1273).
