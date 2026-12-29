NeoDesk Companion 1.8.0 makes a computer that was set up with an invite's setup file a managed Companion, and there is a Companion for Linux. It works with every NeoDesk server from 4.0.0 on. This release also closes security problems, so please update soon.

## Before you update

- **Installed Companions** on Windows and macOS update themselves.
- **Linux:** the download called Companion up to 1.7.3 was NeoDesk Desktop. Computers with it stay NeoDesk Desktop and are updated as such, with their settings. For the Companion, install it new and join again. Update your server to 4.3.6 first: its one-line install for Linux installs NeoDesk Desktop, as before.
- **With a proxy in the settings:** check first that it works. The Companion connects only through it, and so does the support chat. A computer with a wrong one is offline until the setting is right.

## Added

- **Setup files with an invite (Windows)** install the managed Companion: the server's rules, **Get help** and support links are in one app, with the computer's own ID. The page before the install names the server.
- **What waits for an administrator there:** unattended access, a device password, tasks and the block on removing the app. **Get help** says so and has **Allow**. Computers that joined before stay as they are.
- With NeoDesk Server 4.3.6 or older, set a device password from the console again after the administrator allowed the server. From 4.3.7 on the server does that.
- **Another server's setup file:** the Companion asks before the computer moves, and an administrator has to confirm. Without a yes nothing changes.
- **Idle time and app activity:** when a policy turns on sharing them, the Companion says so under **Get help**. Idle time needs NeoDesk Server 4.3.7, and a server can't turn it on while it still waits for the administrator's yes.

## Changed

- **Servers without HTTPS:** a join and the install after quick support show the server and its key and ask an administrator before the server may manage the computer.
- Installing the Companion again keeps its server.

## Fixed

- **Quick support** can be raised to administrator rights in the Companion, and says when that fails.
- Quick support shows the branding of its own server from the start.
- The person at the computer can type again in the chat under the session bar.
- Text, files, links and pictures in chats and tickets are no longer lost.

## Known issues

- After a support session the page of a finished join can show again (#569).
- A password set in the console can take up to five minutes until it counts (#576).
- Windows: after an update with a setup file while the app is open, an **Install NeoDesk** window can stay open. You can close it (#577).

> [!WARNING]
> **Beware of support scams.** Only install NeoDesk if you asked for help yourself, from your own IT team or a company you already work with. If someone calls or messages you out of the blue and asks you to install it, for example claiming to be from Microsoft, your bank or the police, hang up and don't give them your ID or password.
