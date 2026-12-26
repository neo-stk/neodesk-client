NeoDesk Companion 1.7.2 closes security problems, so please update soon. It works with every NeoDesk server from 4.0.0 on.

## Updating from 1.7.1

- Installed Companions on Windows and macOS take this version from the server they are paired with, once the server has imported it. The server can stay on its version.
- If your server holds new versions until somebody approves them, approve this one.

## Good to know

- After many wrong passwords or two-factor codes, each further try can take some seconds.

## Fixes

- **Quick support** shows a new server's branding at once, and no longer the former server's when an invite of another server is opened (neo-stk/neodesk#1393).
- **Windows:** a link opened later from a browser that the Companion had started no longer opens in the wrong app or as quick support.
- An isolated computer stays isolated when its firewall or its state file can't be read for a while, and a change that arrives meanwhile is made up for.
- **macOS:** an update that was cut off no longer leaves its disk image mounted (neo-stk/neodesk#1390).
- **Linux and macOS:** the files of the server's tasks and a picture of the screen for a ticket can be read by their own account only.
- When the server refuses an audit record for its size, the Companion tells it that the record is missing (neo-stk/neodesk#1389).
- Removing the Wazuh agent also removes NeoDesk's empty folder for it (neo-stk/neodesk#1386).

## Known issues

- Windows and macOS: a computer with fixed DNS servers has none after a **DNS** entry from the console is removed. Don't remove one from such computers until the next version (#514).
