NeoDesk Desktop 1.6.1 fixes two security problems of 1.6.0 and earlier, ends the sessions a permanent password let in once the server switches unattended access off, and brings the fixes of RustDesk 1.5.4 and 1.5.5. It goes with the NeoDesk server [4.0.0](https://github.com/neodeskapp/neodesk/releases/tag/v4.0.0). This release also carries NeoDesk Headless 1.6.1 in the same signed `SHA256SUMS`.

## Security fixes

- Windows: a person signed in to the computer could make the NeoDesk service write any registry value under HKEY_LOCAL_MACHINE through its privacy mode record, and so run code as SYSTEM. Also NeoDesk Headless for Windows. [GHSA-7g4h-838j-w9gr](https://github.com/neodeskapp/neodesk/security/advisories/GHSA-7g4h-838j-w9gr)
- Linux: a terminal session opened while the computer showed its login screen ran as root or as the login screen's account. [GHSA-75m5-4p6m-rwcw](https://github.com/neodeskapp/neodesk/security/advisories/GHSA-75m5-4p6m-rwcw)
- What the person copies while the window asking to allow a session is open no longer reaches the caller before **Allow**, and never when they decline.
- Keys and clicks from the remote side can no longer send a chat message in the person's name or press **Allow**, **Decline**, **Disconnect** or the permission switches of the connection window.
- Linux and macOS: other programs of the signed-in person can no longer read the one-time password or change settings through the app's local socket.
- Linux: keyboard and mouse input of a session stops when another desktop becomes active (switching users, signing out, the login screen).
- Windows, without installing: the SYSTEM helper that captures the screen for UAC prompts checks the app that started it before it sends anything, and only that app can read the captured frames.
- Windows: privacy mode says it is on only once no physical screen shows the session, and says when one comes back.
- Two-factor codes sent through Telegram go over checked HTTPS only, and the bot's token stays out of the logs. System reports leave out the preset address book password.

## Updating

- From 1.6.0: install over it, or let the app update itself. The server can stay on 4.0.0.
- **Sessions let in by the permanent password end when the server switches unattended access off.** 1.6.0 only refused new logins with it. Now the app also ends the open sessions the permanent password let in, at its next heartbeat; the caller sees "This session ended: the IT of this computer switched unattended access off". Sessions let in by the one-time password or accepted at the computer keep running. The device audit file writes the end with the reason `policy`. NeoDesk Headless ends nothing.
- **A Linux login screen opens no terminal.** A terminal session while the computer shows its login screen ends with "Remote terminal access requires an active desktop session". A root terminal opens only while root itself is signed in at the computer's screen. NeoDesk Headless keeps its shell account as before.
- **Copies stay private until Allow**, see above.
- **The installed version on Windows** is in the registry: `HKEY_LOCAL_MACHINE\SOFTWARE\NeoDesk\NeoDesk Desktop` (or `NeoDesk Headless`), value `Version`, whichever installer was used. Uninstalling removes it. A silent install (`--silent-install`) now ends with exit status 1 when it fails, also when started with `--elevate`, and gives up after 10 minutes.

## What's new since 1.6.0

- **Send message on Linux.** The response action shows its window on Linux desktops with zenity, or kdialog where zenity is missing, in the signed-in person's session. A desktop with neither doesn't offer it. The window's title now names who sent it, on Windows too.
- **Keyboard mode for new computers.** **Settings › Advanced**, under New sessions you start, sets the keyboard mode new computers start with: Map, as before, Translate or Legacy. Computers you already set keep their mode.
- **Enable Unicode input** (Windows, **Settings › General**, Sessions you start, off by default) passes the text of tools such as KeePassXC Auto-Type to the remote computer.
- **Resizable panels.** Drag the edge of the address book's tags or of the computer groups to make it wider or narrower; each keeps its width. In a narrow window the panel moves above the list.

## Fixes

- Windows: arrows, Home, End, Insert, Delete and the number pad reach the remote computer as those keys.
- Windows: the home page offers Install, not Start, when the service is missing.
- Windows: privacy mode no longer holds up the session while it prepares the virtual display, and removes a virtual display it added and no longer needs.
- Windows clipboard: the file-only mode is followed, copied files show their size, and a memory leak is gone.
- Windows on Arm: the cursor stays where you type when a dialog gets the focus back.
- macOS: no crash at start while the app lists the network interfaces; sound capture stops when the session ends; the app reconnects sooner when the server's host was unreachable.
- macOS: updates complete on macOS 27 and later, and a failed update puts the old version back.
- Linux: the tray menu answers while the app is idle, a maximised window keeps its layout after minimising, the mouse wheel works through the Wayland screen sharing, and switching displays on Wayland keeps the picture.
- A declined or ended session tells the caller why before the connection closes.
- File manager: Windows drives stay in the list when sorted by type or size, an interrupted download of the same file continues, and a partial file larger than the original starts over.
- A Companion approved by its install token no longer keeps waiting for approval.
- Connection errors name every address that failed.
- The terminal's background is no longer see-through, and some controls show the right translation.
- The list of trusted root certificates is up to date.

## NeoDesk Headless

- Windows: the fix of the privacy mode record above applies to it, and it writes its version to `HKEY_LOCAL_MACHINE\SOFTWARE\NeoDesk\NeoDesk Headless`. `install.ps1` started from a 32-bit PowerShell now installs to and removes from the 64-bit Program Files.
- Linux: the check of the local socket above, the close message and the connection fixes apply to it too. It still runs its terminals as its shell account.

## Known issues

- Windows: the setup exe with `--silent-install` on a computer where the MSI installed Desktop removes the MSI's install and then fails, now with exit status 1 (neodeskapp/neodesk#1155). Update an MSI install with the MSI.
- Windows: in the first session to a NeoDesk Desktop that isn't installed, the connection window stayed blank once; the next session was fine (neodeskapp/neodesk#1169).
- Windows: the privacy mode entries do nothing and say nothing when the computer hasn't allowed privacy mode (neodeskapp/neodesk#1168).
- A TCP or RDP tunnel closes without telling the caller why when unattended access is switched off (neodeskapp/neodesk#1141).
- macOS: no Wazuh agent jobs (neodeskapp/neodesk#885), no lock screen, isolation or message window (neodeskapp/neodesk#977). The device audit file isn't switched on from the server for macOS and Linux desktops (neodeskapp/neodesk#925).
- Linux: a login manager that logind doesn't report as a login screen, and that runs under another account than gdm, sddm or lightdm, isn't recognised as one yet (neodeskapp/neodesk#1154).
