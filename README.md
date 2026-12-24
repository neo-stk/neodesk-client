<p align="center">
  <a href="https://neode.sk">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/hero-dark.png">
      <img src="docs/assets/readme/hero-light.png" alt="NeoDesk: the desktop client for your own server. For Windows, macOS and Linux. It connects through your NeoDesk server and never through a public one." width="100%">
    </picture>
  </a>
</p>

<p align="center">
  <a href="https://github.com/neodeskapp/neodesk-client/releases"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/badges/dark/version.svg"><img alt="Version: latest" src="docs/assets/badges/light/version.svg"></picture></a>
  <a href="LICENCE"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/badges/dark/license.svg"><img alt="License: AGPL-3.0" src="docs/assets/badges/light/license.svg"></picture></a>
  <a href="#download-and-install"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/badges/dark/platforms.svg"><img alt="Runs on Windows, macOS and Linux" src="docs/assets/badges/light/platforms.svg"></picture></a>
  <a href="https://docs.neode.sk"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/badges/dark/docs.svg"><img alt="Docs: docs.neode.sk" src="docs/assets/badges/light/docs.svg"></picture></a>
</p>

This repository holds the two NeoDesk apps for
[NeoDesk](https://github.com/neodeskapp/neodesk), the remote desktop server you
run yourself. Both run on Windows, macOS and Linux and are a fork of
[RustDesk](https://github.com/rustdesk/rustdesk):

- **NeoDesk Desktop** connects to other computers and takes connections. Your
  staff use it, and it goes on any computer you want to reach.
- **NeoDesk Companion** goes on the computers you support. It only takes
  connections. Downloaded from a quick support link it runs the quick support
  session without installing; installed it stays with its service, chat and
  tickets. Its MSI installs it silently with your server's values.

Neither has a public server built in: until an invite, a pairing code or its
settings give it your server, it connects to no server at all. NeoDesk
Desktop was called NeoDesk Client and NeoDesk Companion was the Support Agent
until November 2026; their installers update the old ones in place.

Getting help: ask on the [NeoDesk Discord](https://discord.gg/nwERSawufr) or in
[GitHub Discussions](https://github.com/neodeskapp/neodesk/discussions).

| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/screen-home-dark.png"><img src="docs/assets/readme/screen-home-light.png" alt="NeoDesk's Home: this computer's ID and one-time password on the left, and on the right the ID field with Connect and the list of recent computers, with example data"></picture> |
|---|
| NeoDesk Desktop's Home, with example data |

## What NeoDesk Desktop does

- **Join your server with an invite:** an invite link from the console's
  **Add a computer** installs NeoDesk and joins the computer, already approved
  and in its folder. On a computer that has NeoDesk, type the invite's code in
  **Settings**, **Server**, **Join a server**. **Pair with code** and
  **Set up by hand** are on the same page.
- **Connect to another computer:** by its ID, or from **Recent**,
  **Favorites**, **On this network** and **Address book** on Home. A session
  has the keyboard, files, chat and full screen in its bar, and the client
  also opens a terminal or a TCP tunnel to the other computer.
- **Quick support:** a link from the console gives the person NeoDesk
  Companion. They click **Allow**, you connect without an ID or a password,
  and nothing gets installed.
- **Unattended access:** installed with its service, NeoDesk takes connections
  when nobody is at the computer, with a permanent password set in
  **Settings**, **Security**.
- **Sign in at the Windows lock screen:** when a Windows account is saved for
  the computer in the console, NeoDesk Viewer in the browser signs in at the
  lock screen through NeoDesk's service.
- **Your account and address book:** sign in with your account on the server
  to get your address book and the contacts your organization shares.
- **Pause connections:** **Stop accepting connections** in the tray (the menu
  bar on macOS) pauses all connections and keeps NeoDesk installed.
  **Accept connections** turns them back on.
- **Made for your console:** the client sends the server its hardware and
  system information for the device's page, and takes the logo and colors
  set under **Client app branding**.

| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/screen-files-dark.png"><img src="docs/assets/readme/screen-files-light.png" alt="File transfer: the local and the remote computer side by side, with Send and Receive, and the list of transfers on the right, with example data"></picture> |
|---|
| File transfer, with example data |

The NeoDesk server also works with the stock RustDesk client. Invites, quick
support, pairing codes, hardware information and branding need NeoDesk's apps
([what needs NeoDesk's client](https://docs.neode.sk/development/rustdesk-compatibility/#what-needs-neodesks-client)).

## Download and install

The [releases page](https://github.com/neodeskapp/neodesk-client/releases) has
installers for x86-64 and ARM64: `desktop-v*` releases for NeoDesk Desktop and
`companion-v*` releases for NeoDesk Companion (`support-v*` before the
rename). From 2027 a version is year, release and fix: 27.1.0 is the first
release of 2027 and 27.1.1 a fix for it. The apps and the server of a release
share the first two numbers. An invite from **Add a computer** downloads and installs the right
one for you.

### Windows

Windows 10 or newer, and Windows Server 2016 or newer. For Windows 7 and 8,
NeoDesk Client 1.5.0 (the app's name then) is the last version; it stays on
the releases page.

- **MSI** (`...-windows-x86_64.msi`): installs NeoDesk Desktop for all users,
  with its service. A newer MSI installs over the old one, also over NeoDesk
  Client, the app's name before.
- **exe** (`...-windows-x86_64.exe`): starts NeoDesk right away. Click
  **Install** in it to install. Windows' permission prompt then names Windows
  Command Processor by Microsoft: that is the NeoDesk setup installing itself.
  A newer exe can't update an installed NeoDesk yet; update with the MSI, or
  uninstall first.
- **Portable** (`...-windows-x86_64.tar.gz`): runs without installing.

### macOS

Download the `.dmg` for Apple silicon (`aarch64`) or Intel (`x86_64`), open it
and drag NeoDesk Desktop to Applications. A portable `.zip` is there too.

### Linux

The releases have `.deb` packages for Debian and Ubuntu, `.rpm` packages for
Fedora and RHEL, separate `.rpm` packages for openSUSE, and a portable
`.tar.gz`.
NeoDesk Desktop installs next to a stock RustDesk and leaves it in place: the
package is `neodesk`, it runs as the service `neodesk.service`, and its
program is `/usr/bin/neodesk`.

The signed package repository at [pkg.neode.sk](https://pkg.neode.sk) lets your
system update NeoDesk Desktop with its normal updates: `stable` has the
releases, `testing` the releases and the release candidates. The key's
fingerprint is
`D9D7 D06A FB85 0424 31C6 08AB 79E8 A31B 2625 AA7B`.

Debian and Ubuntu:

```bash
sudo apt install curl
sudo install -d -m 0755 /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/neodesk.gpg https://pkg.neode.sk/neodesk.gpg
echo "deb [signed-by=/etc/apt/keyrings/neodesk.gpg] https://pkg.neode.sk/deb stable main" \
  | sudo tee /etc/apt/sources.list.d/neodesk.list
sudo apt update
sudo apt install neodesk
```

Fedora, RHEL, Rocky Linux and AlmaLinux:

```bash
sudo curl -fsSLo /etc/yum.repos.d/neodesk.repo https://pkg.neode.sk/rpm/neodesk.repo
sudo dnf install neodesk
```

openSUSE and SLES:

```bash
sudo zypper addrepo https://pkg.neode.sk/suse/neodesk.repo
sudo zypper refresh
sudo zypper install neodesk
```

dnf and zypper ask once whether to trust the NeoDesk key: compare the
fingerprint above first. For the release candidates write `testing` instead
of `stable` in the apt line, or enable `neodesk-testing` in dnf and zypper.
[Install from the package repository](https://docs.neode.sk/getting-started/connect-a-client/#install-from-the-package-repository)
also covers removing it.

## Connect to your server

1. In the NeoDesk console, open **Devices**, then **All devices**, and click
   **Add a computer**. Pick a name and folder if you like, then
   **Create invite**.
2. Send the **Invite link** to the person at the computer. The link's page
   offers the download for their system and lists the steps.
3. Once NeoDesk Desktop is installed, the computer shows up under **Devices**,
   approved. If it doesn't, type the invite's **Code** in NeoDesk Desktop under
   **Settings**, **Server**, **Join a server**.

Without an invite, use **Pair with code** with a code from the console, or
**Set up by hand** with the server's address and key from the console's
**Overview** page. [Add a computer](https://docs.neode.sk/console/add-a-computer/)
and [Connect a client](https://docs.neode.sk/getting-started/connect-a-client/)
have the details, and [Unattended access](https://docs.neode.sk/console/unattended-access/)
explains the permanent password.

## Build from source

[docs/BUILD_DESKTOP.md](docs/BUILD_DESKTOP.md) has the steps for Windows x64
and Linux x64 with the tool versions CI uses (Flutter 3.24.5, the Rust version
in rust-toolchain.toml, vcpkg, LLVM/Clang). In short:

```sh
git submodule update --init --recursive
python build.py --flutter --hwcodec --vram --skip-portable-pack   # Windows
python3 ./build.py --flutter --hwcodec                            # Linux
```

The release builds for every system come from
[.github/workflows/flutter-build.yml](.github/workflows/flutter-build.yml).

## Help and community

- [NeoDesk Discord](https://discord.gg/nwERSawufr) for questions and bugs.
- [GitHub Discussions](https://github.com/neodeskapp/neodesk/discussions) of
  the NeoDesk server. This repository has no issue tracker.
- The [documentation](https://docs.neode.sk) covers the server, the console
  and the apps.
- Paid support and help with a setup, on request: support@neode.sk.

## Security

Report a security problem privately, not on Discord or in the
Discussions: use [Report a vulnerability](https://github.com/neodeskapp/neodesk-client/security/advisories/new)
on the Security tab, or email security@neode.sk. The
[security policy](https://github.com/neodeskapp/.github/blob/main/SECURITY.md)
says what to include and what happens next.

## Contributing

Changes come in as pull requests against `main`.
The [contributing guide](https://github.com/neodeskapp/.github/blob/main/CONTRIBUTING.md)
has the build steps, the checks to run and how commit messages look, and
the [code of conduct](https://github.com/neodeskapp/.github/blob/main/CODE_OF_CONDUCT.md)
applies.
Every author of a pull request signs the
[Contributor License Agreement](https://github.com/neodeskapp/cla/blob/main/CLA.md)
once; a bot asks for it on the first pull request.

## Attribution and license

NeoDesk Desktop and NeoDesk Companion are a modified version of [RustDesk](https://github.com/rustdesk/rustdesk), copyright Purslane Ltd. and the RustDesk contributors, and include work from BetterDesk-Client by UNITRONIX. Both are licensed under the AGPL-3.0, and so are NeoDesk Desktop and NeoDesk Companion (see [LICENCE](LICENCE)). The About page and the system information keep the RustDesk credit and the links to the source code.

RustDesk is made by Purslane Tech Pte. Ltd. NeoDesk is not affiliated with or endorsed by RustDesk or Purslane Tech.

The language flags in `flutter/assets/flags` are from [Twemoji](https://github.com/jdecked/twemoji) (`@twemoji/svg` 15.0.0), licensed under [CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/).
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) lists the other fonts and
pictures from other projects that the apps ship.

The developers of this software don't condone or support any unethical or
illegal use. Misuse, such as unauthorized access, control or invasion of
privacy, is strictly against our guidelines. The authors aren't responsible
for any misuse of the application.

NeoDesk Desktop and NeoDesk Companion are created and maintained with the assistance of AI tools.
