NeoDesk Companion 1.7.3 is the same app as 1.7.2. Only the archive for Linux is packed differently: its files belong to root now, so the one-line install of a NeoDesk server older than 4.3.5 no longer changes the owner of system folders.

**What to do**

- **Servers with "Require approval" for client updates:** approve 1.7.3 soon. Until then the server goes on handing out the old archive.
- **Linux computers where the one-line install ran since server 4.1.0:** check them, also where the command stopped with an error. How to do that and how to put them right is in the [notes of NeoDesk Server 4.3.5](https://github.com/neo-stk/neodesk/releases/tag/v4.3.5).
- **Update the server to 4.3.5.** On an older one, the one-line install for Linux still doesn't join a computer that never had NeoDesk, and on Fedora and other systems with SELinux it leaves wrong labels on system folders. With `?app=desktop` after `install.sh` it installs NeoDesk Desktop, and that works.

**Windows and macOS:** installed Companions update to 1.7.3 by themselves. Nothing changes there but the version number.
