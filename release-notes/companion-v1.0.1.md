NeoDesk Companion 1.0.1 fixes a security problem of 1.0.0 and earlier on Windows, ends the sessions a password set from the console let in once the server switches unattended access off, and brings the fixes of RustDesk 1.5.4 and 1.5.5. It goes with the NeoDesk server [4.0.0](https://github.com/neodeskapp/neodesk/releases/tag/v4.0.0).

## Security fixes

- Windows: a person signed in to the computer could make the installed Companion's service write any registry value under HKEY_LOCAL_MACHINE through its privacy mode record, and so run code as SYSTEM. [GHSA-7g4h-838j-w9gr](https://github.com/neodeskapp/neodesk/security/advisories/GHSA-7g4h-838j-w9gr)
- What the person copies while the Companion asks to allow a session no longer reaches your team before **Allow**, and never when they decline.
- Keys and clicks from the remote side can no longer press **Allow** in quick support or send a chat message in the person's name.
- macOS and Linux: other programs of the signed-in person can no longer read the one-time code or change settings through the Companion's local socket.
- Windows, without installing: the SYSTEM helper that captures the screen for UAC prompts checks the Companion that started it before it sends anything, and only that Companion can read the captured frames. The helper now also starts for a quick support file.
- Windows: privacy mode says it is on only once no physical screen shows the session.

## Updating from 1.0.0

- Installed Companions on Windows and macOS take this version from the server they are paired with, once the server has imported it (automatically within 6 hours, or **Install › Companion** at once). The server can stay on 4.0.0.
- **Sessions the console's password let in end when the server switches unattended access off.** 1.0.0 only refused new logins with it. Sessions the person allowed keep running.
- **Copies stay private until Allow**, see above.
- **The installed version on Windows** is in the registry: `HKEY_LOCAL_MACHINE\SOFTWARE\NeoDesk\NeoDesk Companion`, value `Version`, with the Companion's own version. Uninstalling removes it. A silent install (`--silent-install`) ends with exit status 1 when it fails.

## Fixes

- A Companion approved by its install token no longer keeps saying it waits for approval.
- A declined or ended session tells your team why before the connection closes.
- Windows: the home page offers Install, not Start, when the service is missing; the remote side's arrows, Home, End and number pad arrive as those keys; the clipboard's file-only mode is followed and copied files show their size.
- macOS: no crash at start while the Companion lists the network interfaces; sound capture stops when the session ends; it reconnects sooner when the server's host was unreachable.
- macOS: updates complete on macOS 27 and later, and a failed update puts the old version back.
- Linux: input and screen sharing stay responsive on Wayland.
- The list of trusted root certificates is up to date.

## Known issues

- macOS: tasks that need administrator rights, Wazuh agent jobs, lock screen and isolation aren't built yet (neodeskapp/neodesk#885, #977).
