NeoDesk Desktop 1.8.1 closes a security problem on Windows, so please update Windows computers soon. Nothing else changes since 1.8.0. It works with every NeoDesk server from 4.0.0 on, and carries NeoDesk Headless 1.8.1 in the same signed `SHA256SUMS`.

## Before you update

- **Windows, where the app was once called NeoDesk Client or NeoDesk Support Agent:** if its old settings folder was deleted since, or you update straight from a release candidate 4 to 7 of NeoDesk Client 1.5.0, the server may have to be allowed once more and the device password set again. Allow it only if you know that this app ran on the computer.
- **From 1.8.0:** install over it, or let the app update itself.
- **From 1.7.2 or older:** read [Before you update](https://github.com/neo-stk/neodesk-client/releases/tag/desktop-v1.8.0) of 1.8.0 first.

## Known issues

These are the ones of 1.8.0:

- Linux: video is decoded in software on computers with an NVIDIA card (neo-stk/neodesk#1273).
- Linux (Xfce): the console can report a failed screen lock although the screen is locked (#589).
- A terminal and files on a managed Mac while nobody is signed in are off until an organization switches them on. What happens to an open session when somebody signs in was tried on test Macs without a real sign-in only. Try it on one Mac first (neo-stk/neodesk#1283).
