NeoDesk Desktop 1.7.2 closes several security problems, so please update soon. It works with every NeoDesk server from 4.0.0 on. This release also carries NeoDesk Headless 1.7.2 in the same signed `SHA256SUMS`.

## Updating

- From 1.6.1 or 1.7: install over it, or let the app update itself. If you run your own server, update that to 4.3.4 first.
- **Linux, Mac, and NeoDesk without an installation:** a server that somebody joined runs no tasks, reads no files and sets no device password until an administrator allows it. Installed Windows computers have done that since 1.7.1. Allow the server on the app's Server page or with `neodesk --allow-server`. A server set before 1.7.1 counts as allowed on an installed computer.
- **Where NeoDesk runs without its service** (portable, Flatpak, AppImage, a Mac without the background service), staff of the server ask for each session. A device password set before the update keeps working, a new one is refused. To reach such a computer with nobody there, set a permanent password on it or install NeoDesk with its service.
- **A Mac enrolled by the install link without sudo** asks an administrator once.
- **Switch Sides** asks the person at the other computer first. They have 30 seconds to answer, or 8 when the caller has an older version. With nobody there, the sides can't be switched. A switch back is possible for a day.
- **After many wrong passwords** callers can have to wait before each further try, up to 3 seconds, and up to 10 for a two-factor code.

## NeoDesk Headless

Headless 1.7.2 closes security problems too. It doesn't update itself: install the new package on each computer, see [Update it](https://docs.neode.sk/console/servers-without-a-desktop/#update-it). The server can stay on its version.

- After many wrong passwords, each further try can take some seconds.
- **Headless that runs without root**, for example in a container with an account of its own: a server joined with 1.7.1 gets no sessions and tasks after the update. Run Headless as root and join again as root.

## Fixes

- **Joining a server:** the scam warning stays until an administrator allows the server.
- **Windows:** printers, network drives and VPNs are set up and removed by their exact name.
- **Windows:** a link opened later from a browser that NeoDesk had started no longer opens in the wrong app or as quick support.
- An isolated computer stays isolated when its firewall or its state file can't be read for a while, and a change that arrives meanwhile is made up for.
- **macOS:** an update that was cut off no longer leaves its disk image mounted (neo-stk/neodesk#1390).
- **Linux and macOS:** the files of the server's tasks and a picture of the screen for a ticket can be read by their own account only.
- When the server refuses an audit record for its size, the app tells it that the record is missing (neo-stk/neodesk#1389).
- Removing the Wazuh agent also removes NeoDesk's empty folder for it (neo-stk/neodesk#1386).

## After updating

1. Update the computers people connect to first.
2. On computers that say "The server can't manage this computer yet", press **Allow** on the Server page or run `neodesk --allow-server` as administrator. Do it only for your own server.
3. Send a list of printers and drives or a device password that a computer refused once more. The server doesn't do that by itself.
4. If you joined a server you don't know, leave it, remove the permanent password under **Settings**, **Security**, and look through the permissions there.
5. Look in the console whether all your computers are back.

## Known issues

- Windows and macOS: a computer with fixed DNS servers has none after a **DNS** entry from the console is removed. Don't remove one from such computers until the next version (#514).
- Windows: when somebody declines the prompt of a first install, a few prepared files stay in `C:\Windows\Temp` until the app is installed.
- Linux: video is decoded in software on computers with an NVIDIA card (neo-stk/neodesk#1273).
