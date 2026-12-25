NeoDesk Companion 1.7.1 installs again where an antivirus program stopped 1.1.0, and encrypts sessions in a quantum-safe way. It works with every NeoDesk server from 4.0.0 on. From this version on the Companion has the same version number as NeoDesk Desktop, so 1.7.1 follows 1.1.0.

## Updating from 1.1.0

- **If Bitdefender blocked the Companion's setup on a computer:** restart it once, then install 1.7.1.
- Installed Companions on Windows and macOS take this version from the server they are paired with, once the server has imported it. The server can stay on its version.
- **Check the proxy before updating** if **Connect over WebSocket** is on. These connections now go through the proxy in the app's settings.
- **A server that somebody without administrator rights sets** on Windows can't run tasks with full rights until an administrator allows it on the app's Server page or with `--allow-server`. A server set before the update, or by the installer, counts as allowed.
- **A Mac or Linux computer where nobody is signed in** shows your team the sign-in screen only.

## Security

- On Windows, your server manages the computer only once an administrator allowed it, see above.
- The Companion checks the server's signature on the rules it follows and on what the server says about a caller.
- Sessions and what the Companion reports are encrypted in a quantum-safe way when both sides can. That takes a NeoDesk server from 4.3.0 on.
- The one-time password changes as soon as it has let someone in.

## What's new and fixed

- **Windows:** the setup no longer runs through a chain of small system programs, and says why when Windows refuses a step.
- **Windows:** a support invite also opens when NeoDesk Desktop is on the computer, and when it comes from another server than the Companion's own. Before, the Companion started again and again and the invite never opened. Both apps need this version.
- **macOS:** the background service runs tasks that need administrator rights, once an administrator allowed it on the Mac and somebody approved it in the console. It goes on after a wrong clock, a full disk or a move to another server. This needs NeoDesk server 4.3.2 or newer.
- **macOS:** on a Mac your organization manages, the background service installs, takes over, upgrades and removes the Wazuh agent. It needs the same server.
- **macOS:** your organization can isolate a Mac it manages, lock its screen and show a message on it. An administrator ends an isolation on the Mac with `--release-response`. It isn't tested together with another firewall product on the Mac. It needs the same server.
- **macOS:** the device's page in the console says when the Companion's app was deleted from a Mac while its background service still runs. It needs the same server.
- **macOS:** the background service runs from a checked copy of the app and goes back to the version before when an update doesn't last.
- Your team can print from this computer on their own printer, on Windows.
- Your team can ask for approval without sending a password.
- A computer that moves to another server drops the former server's password, says so and takes the new server's tasks.
- Audit records wait for the server for up to seven days, also through a restart. The server needs 4.3.1 for it.
- **Audit records** with very long names or paths reach the server.
- **Joining a server:** a computer whose name, folder and token were long together was refused by the server on every try, and nothing said so. It joins now, also on servers that are out already. 1.1.0 can have this too.
- Folders are copied with their hidden files. Pasted files arrive also when Windows refuses one of the names.
- **macOS and Linux:** a password set in the console while nobody is signed in on the computer is kept after the next sign-in (neo-stk/neodesk-client#472).
