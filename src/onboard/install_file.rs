//! The Companion's install-time file: what the installer was told about the
//! server, written next to the app as key=value lines.
//!
//! The Companion MSI writes it from its properties SERVER, KEY, API, TOKEN
//! and GROUP (res/msi, lead/receiver-app/MSI-CONTRACT.md), and the offer
//! after quick support writes it with the server of the session and the
//! session's admission. The app reads it only from its own folder under
//! Program Files and only while nobody but the system and administrators
//! can change the file or the folder ([`only_admins_can_write`]); then it
//! is the Companion, takes the server from it and enrolls with the token,
//! the group or the admission. Desktop's MSI writes the file without
//! companion=Y: Desktop stays Desktop and takes the server as a preset
//! (onboard/companion.rs, `apply_server_preset`). After the server answered the enrollment the
//! app writes the file again without them ([`InstallFile::without_secrets`]).
//!
//! ```text
//! companion=Y
//! server=support.example.com:21116
//! key=<the server's public key>
//! api=https://support.example.com
//! token=<enrollment token>
//! group=12
//! ```
//!
//! A setup file with a join invite installs the managed Companion too, but
//! nobody has said there which server may act without the person. Its file has
//! `invited=<number>` in the place of companion=Y ([`InstallFile::invited`]):
//! the server follows from the join, and what it may do alone waits for an
//! administrator's word (server_rights.rs).
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/install_file.rs`.

/// The file's name in the app's folder.
#[allow(dead_code)]
pub const FILE_NAME: &str = "neodesk-install.txt";

/// `product=` for the Desktop app's managed note.
pub const PRODUCT_DESKTOP: &str = "desktop";
/// `product=` for NeoDesk Headless's install-time file.
pub const PRODUCT_HEADLESS: &str = "headless";

/// What the file says. Empty strings are values the installer was not given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallFile {
    /// `companion=Y` (`receiver=Y` before the rename): the app is the
    /// Companion.
    pub companion: bool,
    /// The Companion of a setup file's join invite: a number of its own for
    /// each such install, "" for every other one. It fixes no server. An app
    /// from before it doesn't know the line, and is then the Companion that
    /// only joined.
    pub invited: String,
    /// `product=desktop` or `product=headless`: which installed app the file
    /// belongs to, so Desktop and Headless (which share
    /// /etc/neodesk/neodesk-install.txt but never run together) don't take a
    /// file the other left behind. Empty on a legacy file, which stays
    /// Headless's.
    pub product: String,
    /// The ID server, host[:port] (SERVER).
    pub server: String,
    /// The server's public key (KEY).
    pub key: String,
    /// The API address (API).
    pub api: String,
    /// The web console where a bare support code goes; the offer after
    /// quick support knows it, the MSI does not.
    pub console: String,
    /// The enrollment token (TOKEN).
    pub token: String,
    /// The folder, by id or name (GROUP).
    pub group: String,
    /// The one-time admission of a quick support session.
    pub admission: String,
    /// A managed Mac only: the account terminal and file sessions run as
    /// while nobody is signed in (signed_out.rs). "" for none
    pub shell_user: String,
    /// The same: the server may name root for them.
    pub allow_root_shell: bool,
}

/// The longest value taken; anything longer is left out.
const VALUE_MAX: usize = 2048;

impl InstallFile {
    /// Reads the file's text. Keys are taken in any case, blank lines and
    /// lines starting with # are skipped, unknown keys are ignored, and a
    /// value with a control character is left out.
    pub fn parse(text: &str) -> Self {
        let mut file = Self::default();
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            if value.len() > VALUE_MAX || value.chars().any(char::is_control) {
                continue;
            }
            let value = value.to_owned();
            match key.trim().to_ascii_lowercase().as_str() {
                // receiver=Y in files written before the rename
                "companion" | "receiver" => file.companion = yes(&value),
                "invited" => file.invited = value,
                "product" => file.product = value.to_ascii_lowercase(),
                "server" => file.server = value,
                "key" => file.key = value,
                "api" => file.api = value,
                "console" => file.console = value,
                "token" => file.token = value,
                "group" => file.group = value,
                "admission" => file.admission = value,
                "shell-user" => file.shell_user = value,
                "allow-root-shell" => file.allow_root_shell = yes(&value),
                _ => {}
            }
        }
        file.companion |= !file.invited.is_empty();
        file
    }

    /// The file's text: one line per value that is set, in a fixed order.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if self.companion && self.invited.is_empty() {
            out.push_str("companion=Y\n");
        }
        if !self.product.trim().is_empty() && !self.product.chars().any(char::is_control) {
            out.push_str("product=");
            out.push_str(self.product.trim());
            out.push('\n');
        }
        for (name, value) in [
            ("invited", &self.invited),
            ("server", &self.server),
            ("key", &self.key),
            ("api", &self.api),
            ("console", &self.console),
            ("token", &self.token),
            ("group", &self.group),
            ("admission", &self.admission),
            ("shell-user", &self.shell_user),
        ] {
            let value = value.trim();
            if !value.is_empty() && !value.chars().any(char::is_control) {
                out.push_str(name);
                out.push('=');
                out.push_str(value);
                out.push('\n');
            }
        }
        if self.allow_root_shell {
            out.push_str("allow-root-shell=Y\n");
        }
        out
    }

    /// What `before` said about sessions while nobody is signed in stays when
    /// the app writes the file again for the same server. A command that
    /// names the server says everything itself.
    pub fn with_shell_of(self, before: &Self) -> Self {
        if self.key.trim() != before.key.trim() {
            return self;
        }
        Self { shell_user: before.shell_user.clone(), allow_root_shell: before.allow_root_shell, ..self }
    }

    /// Whether the file still holds what admits the computer once.
    pub fn has_secrets(&self) -> bool {
        !self.token.is_empty() || !self.admission.is_empty()
    }

    /// Whether the file is the Desktop app's (`product=desktop`). Desktop
    /// takes only its own file at /etc/neodesk/neodesk-install.txt, never one
    /// NeoDesk Headless left behind.
    pub fn is_desktop(&self) -> bool {
        self.product == PRODUCT_DESKTOP
    }

    /// Whether the file is Headless's: its own marker, or a legacy file with
    /// no marker, which stays Headless's. A Desktop-marked file is not.
    pub fn is_headless(&self) -> bool {
        self.product.is_empty() || self.product == PRODUCT_HEADLESS
    }

    /// The file once the server has seen the token and the admission: the
    /// same without them. The group goes with the token it belongs to.
    pub fn without_secrets(&self) -> Self {
        Self {
            token: String::new(),
            group: String::new(),
            admission: String::new(),
            ..self.clone()
        }
    }

    /// The API address: API, else https:// and the host of SERVER
    /// (MSI-CONTRACT.md). Empty without both.
    pub fn api_or_default(&self) -> String {
        let api = self.api.trim().trim_end_matches('/');
        if !api.is_empty() {
            return api.to_owned();
        }
        let host = host_of(&self.server);
        if host.is_empty() {
            return String::new();
        }
        if host.contains(':') {
            return format!("https://[{host}]");
        }
        format!("https://{host}")
    }

    /// Where a bare support code goes: the console when the file names one,
    /// else the API address.
    pub fn console_or_api(&self) -> String {
        let console = self.console.trim().trim_end_matches('/');
        if !console.is_empty() {
            return console.to_owned();
        }
        self.api_or_default()
    }

    /// The fields the first registration carries besides the device's own:
    /// `token`, `group` (only next to a token, the only place the server
    /// reads it) and `admission`.
    pub fn enrollment_fields(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if !self.token.is_empty() {
            out.push(("token", self.token.clone()));
            if !self.group.is_empty() {
                out.push(("group", self.group.clone()));
            }
        }
        if !self.admission.is_empty() {
            out.push(("admission", self.admission.clone()));
        }
        out
    }

    /// The hosts this computer's server answers on: SERVER's, the API's and
    /// the console's, lower case.
    pub fn hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for host in [
            host_of(&self.server).to_owned(),
            url_host(&self.api_or_default()),
            url_host(&self.console),
        ] {
            let host = host.to_ascii_lowercase();
            if !host.is_empty() && !out.contains(&host) {
                out.push(host);
            }
        }
        out
    }

    /// Whether a support link of the console at `link_host` (host[:port])
    /// belongs to this computer's server, so the installed app runs its
    /// session with its own ID. A link of another server is not taken.
    pub fn takes_link_of(&self, link_host: &str) -> bool {
        let host = host_of(link_host).to_ascii_lowercase();
        !host.is_empty() && self.hosts().contains(&host)
    }
}

/// The install-time file the offer after quick support asks the installer
/// for (`--install-Companion`): the Companion of a server with its key, and
/// at most the session's admission; a token or a group never comes this
/// way. None for anything else.
pub fn offer_request(text: &str) -> Option<InstallFile> {
    let file = InstallFile::parse(text);
    if !file.companion || !file.invited.is_empty() || file.server.is_empty() || file.key.is_empty() {
        return None;
    }
    Some(InstallFile {
        token: String::new(),
        group: String::new(),
        shell_user: String::new(),
        allow_root_shell: false,
        ..file
    })
}

/// The server in the arguments of `--install-service` (`server=...`,
/// `key=...`, `api=...`), which an administrator's script on a Mac lets
/// manage the computer, with `--shell-user <account>` and
/// `--allow-root-shell` for sessions while nobody is signed in. None when
/// there are no arguments; Err when they name no server with its key.
pub fn from_arguments(args: &[String]) -> Option<Result<InstallFile, &'static str>> {
    if args.is_empty() {
        return None;
    }
    const USE: &str = "Use --install-service server=<host> key=<key> api=<https address> [--shell-user <account>] [--allow-root-shell]";
    let known = |arg: &String| {
        arg.split_once('=').map_or(false, |(key, value)| {
            matches!(key, "server" | "key" | "api" | "console") && !value.chars().any(char::is_control)
        })
    };
    let (mut named, mut shell_user, mut allow_root_shell) = (Vec::new(), String::new(), false);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--allow-root-shell" => allow_root_shell = true,
            "--shell-user" => match rest.next().map(|name| name.trim()) {
                Some(name) if is_account_name(name) => shell_user = name.to_owned(),
                _ => return Some(Err("--shell-user needs an account name")),
            },
            _ if known(arg) => named.push(arg.as_str()),
            _ => return Some(Err(USE)),
        }
    }
    Some(
        offer_request(&format!("companion=Y\n{}\n", named.join("\n")))
            .map(|file| InstallFile { shell_user, allow_root_shell, ..file })
            .ok_or("Name the server and its key: server=<host> key=<key>"),
    )
}

/// An account name as `headless::valid_user` takes it; this file uses
/// nothing but std.
fn is_account_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.@$\\-".contains(c))
}

/// What an install of this program finds for its install-time file.
#[derive(Default)]
pub struct Sources {
    /// The server compiled into an embedded build of the console.
    pub built_in: Option<InstallFile>,
    /// The server of a setup file's join invite.
    pub invite: Option<InstallFile>,
    /// The app is installed here already, with this file or none.
    pub installed: Option<Option<InstallFile>>,
    /// What is installed is only a folder that was left over: no service and no
    /// entry in the list of apps go with it.
    pub left_over: bool,
    /// The server in the settings of the account that installs.
    pub own: Option<InstallFile>,
}

/// The install-time file an install of this program writes. A Companion
/// build (the generic one or an embedded build of the console) writes its
/// server and key with companion=Y, so any install of it, `--silent-install`
/// from an embedded build's zip too, is the managed Companion the Companion
/// MSI with SERVER= makes (neodeskapp/neodesk#805). A Companion that is
/// installed already keeps its file, and one without a file the server in its
/// service's settings: only a server that comes with the setup file takes
/// their place, never one of the account that installs, and no invite: that
/// one moves the computer only once somebody joins with it
/// (neodeskapp/neodesk-client#519, onboard/companion_move.rs).
/// On a computer without one, or with no more than its folder, the invite of a setup file counts before the
/// server of the account that installs, as the page before the install names
/// the invite's.
pub fn for_install(companion_build: bool, sources: Sources) -> Option<InstallFile> {
    let Sources { built_in, invite, installed, left_over, own } = sources;
    if !companion_build {
        return invite;
    }
    match installed {
        _ if built_in.is_some() => built_in,
        Some(_) if left_over && invite.is_some() => invite,
        Some(file) => file,
        None => invite.or(own),
    }
}

/// The install-time file an update by `--update` adds to the install
/// folder: a Companion build's own ([`for_install`]) when the folder has
/// none, as an install by `--silent-install` from before
/// neodeskapp/neodesk#805 left it, so the update makes it the managed
/// Companion. A file that is there stays as it is, and an MSI install gets
/// none: its properties decide.
pub fn for_update(
    companion_build: bool,
    msi: bool,
    has_file: bool,
    own: Option<InstallFile>,
) -> Option<InstallFile> {
    if !companion_build || msi || has_file {
        return None;
    }
    own
}

fn yes(value: &str) -> bool {
    value.eq_ignore_ascii_case("y") || value.eq_ignore_ascii_case("yes") || value == "1"
}

/// The host of `host[:port]` or `[v6]:port`, without brackets.
pub fn host_of(server: &str) -> &str {
    let server = server.trim();
    if let Some(rest) = server.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    match server.matches(':').count() {
        0 => server,
        1 => server.split(':').next().unwrap_or(""),
        // A bare IPv6 address has no port
        _ => server,
    }
}

/// The host of an http(s) address, without the port.
pub fn url_host(url: &str) -> String {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    host_of(authority).to_owned()
}

/// Whether the app's folder `dir` is a folder below one of the Program
/// Files folders `program_files` (C:\Program Files, C:\Program Files
/// (x86)): only an administrator writes there. Case does not matter; a path
/// with `..` or one that is the Program Files folder itself is refused.
pub fn in_program_files(dir: &str, program_files: &[String]) -> bool {
    let normal = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let dir = normal(dir);
    if dir.is_empty() || dir.split('\\').any(|part| part == ".." || part == ".") {
        return false;
    }
    let dir = dir.strip_prefix(r"\\?\").unwrap_or(&dir);
    program_files.iter().any(|root| {
        let root = normal(root);
        let root = root.strip_prefix(r"\\?\").unwrap_or(&root).to_owned();
        !root.is_empty()
            && dir.len() > root.len() + 1
            && dir.starts_with(&root)
            && dir.as_bytes()[root.len()] == b'\\'
    })
}

/// One entry of a file's or folder's access list, as the app reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    /// The account or group, as a SID string (S-1-5-32-544).
    pub sid: String,
    /// The access mask.
    pub mask: u32,
    /// An allow entry; a deny entry only takes rights away.
    pub allow: bool,
    /// The entry only passes to new files and folders below; it gives no
    /// right on the object itself.
    pub inherit_only: bool,
}

/// The accounts that may change the install-time file: the system,
/// administrators and TrustedInstaller.
pub const TRUSTED_SIDS: &[&str] = &[
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// The rights that change a file or what a folder holds: write and append
/// data (add a file, a folder), write attributes and extended attributes,
/// delete a child, delete, change the access list or the owner, and the
/// generic rights that include them.
pub const WRITE_RIGHTS: u32 = 0x0000_0002 // FILE_WRITE_DATA, FILE_ADD_FILE
    | 0x0000_0004 // FILE_APPEND_DATA, FILE_ADD_SUBDIRECTORY
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x0200_0000 // MAXIMUM_ALLOWED
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE

/// Whether only the system, administrators and TrustedInstaller can change
/// an object with this owner and access list. No access list (`None`) gives
/// everyone every right; an owner may always change the list.
pub fn only_admins_can_write(owner: Option<&str>, dacl: Option<&[Ace]>) -> bool {
    let trusted = |sid: &str| TRUSTED_SIDS.iter().any(|t| t.eq_ignore_ascii_case(sid));
    let Some(owner) = owner else {
        return false;
    };
    if !trusted(owner) {
        return false;
    }
    let Some(dacl) = dacl else {
        return false;
    };
    !dacl
        .iter()
        .any(|ace| ace.allow && !ace.inherit_only && ace.mask & WRITE_RIGHTS != 0 && !trusted(&ace.sid))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSI_FILE: &str = "\u{feff}receiver=Y\r\nserver=support.example.com:21116\r\nkey=a2V5PQ==\r\napi=https://support.example.com\r\ntoken=tok-123\r\ngroup=12\r\n";

    #[test]
    fn a_service_install_takes_its_server_from_the_arguments() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(from_arguments(&[]), None);
        let file = from_arguments(&args(&["server=desk.lan", "key=a2V5", "api=http://desk.lan:21121"]))
            .unwrap()
            .unwrap();
        assert!(file.companion);
        assert_eq!((file.server.as_str(), file.key.as_str()), ("desk.lan", "a2V5"));
        assert_eq!(file.api, "http://desk.lan:21121");
        for wrong in [
            &["server=desk.lan"][..],
            &["key=a2V5"],
            &["desk.lan"],
            &["server=desk.lan", "key=a2V5", "token=x"],
            &["server=desk.lan\nkey=b3RoZXI=", "key=a2V5"],
        ] {
            assert!(from_arguments(&args(wrong)).unwrap().is_err(), "{wrong:?}");
        }
        // The account of sessions while nobody is signed in, and root
        let shell = |more: &[&str]| from_arguments(&args(&[&["server=desk.lan", "key=a2V5"], more].concat())).unwrap();
        let named = shell(&["--shell-user", "ops", "--allow-root-shell"]).unwrap();
        assert_eq!((named.shell_user.as_str(), named.allow_root_shell), ("ops", true));
        assert_eq!(InstallFile::parse(&named.render()), named);
        let plain = shell(&[]).unwrap();
        assert_eq!((plain.shell_user.as_str(), plain.allow_root_shell), ("", false));
        for wrong in [&["--shell-user"][..], &["--shell-user", "a b"], &["--shell-user", "--allow-root-shell"], &["shell-user=ops"]] {
            assert!(shell(wrong).is_err(), "{wrong:?}");
        }
        // The app writes the file again: what stood there stays, for the same
        // server only
        assert_eq!(plain.clone().with_shell_of(&named), named);
        let other = InstallFile { key: "b3RoZXI=".to_owned(), ..plain };
        assert_eq!(other.clone().with_shell_of(&named), other);
        // An offer after quick support never names one
        assert_eq!(offer_request(&named.render()).unwrap().shell_user, "");
    }

    #[test]
    fn the_file_of_the_msi_reads_with_every_value() {
        let file = InstallFile::parse(MSI_FILE);
        assert!(file.companion);
        assert_eq!(file.server, "support.example.com:21116");
        assert_eq!(file.key, "a2V5PQ==");
        assert_eq!(file.api, "https://support.example.com");
        assert_eq!(file.token, "tok-123");
        assert_eq!(file.group, "12");
        assert_eq!(file.admission, "");
        // What the app writes reads back the same
        assert_eq!(InstallFile::parse(&file.render()), file);
    }

    #[test]
    fn the_file_says_companion_and_one_from_before_the_rename_receiver() {
        // What the MSI writes since the rename, and what the app writes
        let file = InstallFile::parse("companion=Y\nserver=desk.lan\nkey=a2V5");
        assert!(file.companion);
        assert!(file.render().starts_with("companion=Y\n"), "{}", file.render());
        assert!(!file.render().contains("receiver"), "{}", file.render());
        // A file an older MSI or app left in the folder
        assert!(InstallFile::parse("receiver=Y\nserver=desk.lan").companion);
        assert!(InstallFile::parse("Receiver=yes").companion);
        assert!(!InstallFile::parse("companion=N\nserver=desk.lan").companion);
        assert!(offer_request("receiver=Y\nserver=desk.lan\nkey=a2V5").is_some());
    }

    #[test]
    fn odd_lines_are_left_out() {
        let file = InstallFile::parse(
            "# written by the MSI\n\nRECEIVER = yes\nServer= desk.lan \nnonsense\nunknown=1\nchangeable-until=1766700000\nkey=\ntoken=a\u{7}b\n",
        );
        assert!(file.companion);
        assert_eq!(file.server, "desk.lan");
        assert_eq!(file.key, "");
        assert_eq!(file.token, "", "a value with a control character is left out");
        assert!(!InstallFile::parse("receiver=N\nserver=x").companion);
        assert!(!InstallFile::parse("").companion);
        let long = format!("token={}", "x".repeat(VALUE_MAX + 1));
        assert_eq!(InstallFile::parse(&long).token, "");
    }

    #[test]
    fn the_api_defaults_to_https_on_the_servers_host() {
        let mut file = InstallFile::parse("server=support.example.com:21116");
        assert_eq!(file.api_or_default(), "https://support.example.com");
        file.server = "[2001:db8::1]:21116".into();
        assert_eq!(file.api_or_default(), "https://[2001:db8::1]");
        file.api = "https://api.example.com:21121/".into();
        assert_eq!(file.api_or_default(), "https://api.example.com:21121");
        assert_eq!(InstallFile::default().api_or_default(), "");
        // A bare code goes to the console, else to the API
        assert_eq!(file.console_or_api(), "https://api.example.com:21121");
        file.console = "https://desk.example.com".into();
        assert_eq!(file.console_or_api(), "https://desk.example.com");
    }

    #[test]
    fn the_registration_carries_token_group_and_admission() {
        let file = InstallFile::parse(MSI_FILE);
        assert_eq!(
            file.enrollment_fields(),
            vec![("token", "tok-123".to_owned()), ("group", "12".to_owned())]
        );
        let offer = InstallFile::parse("receiver=Y\nserver=x\nadmission=3f9c\ngroup=7");
        assert_eq!(
            offer.enrollment_fields(),
            vec![("admission", "3f9c".to_owned())],
            "a group counts only next to a token"
        );
        assert!(InstallFile::parse("receiver=Y\nserver=x").enrollment_fields().is_empty());
    }

    #[test]
    fn the_token_goes_once_the_server_saw_it() {
        let file = InstallFile::parse(MSI_FILE);
        assert!(file.has_secrets());
        let kept = file.without_secrets();
        assert!(!kept.has_secrets());
        let text = kept.render();
        assert!(!text.contains("token"), "{text}");
        assert!(!text.contains("tok-123"), "{text}");
        assert!(!text.contains("group"), "{text}");
        // Everything else stays: the app is still the Companion of that server
        let again = InstallFile::parse(&text);
        assert!(again.companion);
        assert_eq!(again.server, file.server);
        assert_eq!(again.key, file.key);
        assert_eq!(again.api, file.api);
        let offer = InstallFile::parse("receiver=Y\nadmission=3f9c").without_secrets();
        assert!(!offer.render().contains("admission"));
    }

    #[test]
    fn only_links_of_this_computers_server_are_taken() {
        let file = InstallFile::parse(MSI_FILE);
        assert!(file.takes_link_of("support.example.com"));
        assert!(file.takes_link_of("SUPPORT.example.com:443"));
        assert!(!file.takes_link_of("other.example.com"));
        assert!(!file.takes_link_of(""));
        let mut api_only = InstallFile::parse("server=10.0.0.5\napi=https://desk.example.com:21121");
        assert!(api_only.takes_link_of("desk.example.com:3375"));
        assert!(api_only.takes_link_of("10.0.0.5"));
        api_only.console = "https://console.example.com".into();
        assert!(api_only.takes_link_of("console.example.com"));
    }

    #[test]
    fn the_offer_installs_a_companion_with_its_admission_only() {
        let request = offer_request(
            "receiver=Y
server=desk.example.com
key=a2V5
api=https://desk.example.com:21121
console=https://desk.example.com
admission=3f9c
token=sneaked
group=9
",
        )
        .unwrap();
        assert_eq!(request.admission, "3f9c");
        assert_eq!(request.console, "https://desk.example.com");
        assert_eq!(request.token, "");
        assert_eq!(request.group, "");
        assert!(request.render().contains("admission=3f9c
"));
        assert!(offer_request("server=desk.example.com
key=a2V5").is_none());
        assert!(offer_request("receiver=Y
key=a2V5").is_none());
        assert!(offer_request("receiver=Y
server=desk.example.com").is_none());
    }

    #[test]
    fn hosts_and_urls() {
        assert_eq!(host_of("desk.lan:21116"), "desk.lan");
        assert_eq!(host_of("desk.lan"), "desk.lan");
        assert_eq!(host_of("[::1]:21116"), "::1");
        assert_eq!(host_of("2001:db8::1"), "2001:db8::1");
        assert_eq!(url_host("https://user@desk.lan:8443/x?y"), "desk.lan");
        assert_eq!(url_host("http://[::1]:5000/"), "::1");
        assert_eq!(url_host(""), "");
    }

    #[test]
    fn the_file_counts_only_in_a_folder_below_program_files() {
        let roots = vec![
            r"C:\Program Files".to_owned(),
            r"C:\Program Files (x86)".to_owned(),
        ];
        assert!(in_program_files(r"C:\Program Files\NeoDesk Companion", &roots));
        assert!(in_program_files(r"C:\Program Files\NeoDesk Support Agent", &roots));
        assert!(in_program_files(r"c:\program files\neodesk support agent\", &roots));
        assert!(in_program_files(r"\\?\C:\Program Files (x86)\NeoDesk", &roots));
        assert!(!in_program_files(r"C:\Program Files", &roots));
        assert!(!in_program_files(r"C:\Program Files\", &roots));
        assert!(!in_program_files(r"C:\Program FilesX\NeoDesk", &roots));
        assert!(!in_program_files(r"C:\Users\ana\Downloads", &roots));
        assert!(!in_program_files(r"C:\Program Files\..\Users\ana", &roots));
        assert!(!in_program_files(r"D:\Program Files\NeoDesk", &roots));
        assert!(!in_program_files("", &roots));
        assert!(!in_program_files(r"C:\Program Files\NeoDesk", &[]));
    }

    fn ace(sid: &str, mask: u32) -> Ace {
        Ace {
            sid: sid.to_owned(),
            mask,
            allow: true,
            inherit_only: false,
        }
    }

    const USERS: &str = "S-1-5-32-545";
    const AUTHENTICATED_USERS: &str = "S-1-5-11";
    const READ_EXECUTE: u32 = 0x0012_00a9;
    const FULL: u32 = 0x001f_01ff;

    /// The access list a file in a folder below Program Files inherits.
    fn program_files_acl() -> Vec<Ace> {
        vec![
            ace("S-1-5-18", FULL),
            ace("S-1-5-32-544", FULL),
            ace(USERS, READ_EXECUTE),
            ace("S-1-15-2-1", READ_EXECUTE),
        ]
    }

    #[test]
    fn a_file_only_administrators_can_change_is_taken() {
        assert!(only_admins_can_write(Some("S-1-5-32-544"), Some(&program_files_acl())));
        assert!(only_admins_can_write(Some("S-1-5-18"), Some(&program_files_acl())));
        // CREATOR OWNER's full control only passes to new files below
        let mut acl = program_files_acl();
        acl.push(Ace {
            inherit_only: true,
            ..ace("S-1-3-0", 0x1000_0000)
        });
        assert!(only_admins_can_write(Some("S-1-5-32-544"), Some(&acl)));
        // A deny entry takes rights away
        acl.push(Ace {
            allow: false,
            ..ace(USERS, FULL)
        });
        assert!(only_admins_can_write(Some("S-1-5-32-544"), Some(&acl)));
    }

    #[test]
    fn a_file_users_can_change_is_refused() {
        for (sid, mask) in [
            (USERS, 0x0000_0002),             // write data
            (USERS, 0x0000_0004),             // append, or add a folder
            (AUTHENTICATED_USERS, 0x0001_0000), // delete
            (USERS, 0x0004_0000),             // change the access list
            (USERS, 0x4000_0000),             // generic write
            (USERS, 0x0000_0040),             // delete a child, in a folder
            ("S-1-1-0", FULL),                // everyone
            ("S-1-5-21-1-2-3-1001", 0x0000_0002), // one person
        ] {
            let mut acl = program_files_acl();
            acl.push(ace(sid, mask));
            assert!(
                !only_admins_can_write(Some("S-1-5-32-544"), Some(&acl)),
                "{sid} with {mask:#x} can change it"
            );
        }
        // A file a person owns: the owner can change its access list
        assert!(!only_admins_can_write(Some("S-1-5-21-1-2-3-1001"), Some(&program_files_acl())));
        // No access list: everyone has every right
        assert!(!only_admins_can_write(Some("S-1-5-32-544"), None));
        assert!(!only_admins_can_write(None, Some(&program_files_acl())));
    }

    fn own() -> InstallFile {
        InstallFile {
            companion: true,
            server: "support.example.com".into(),
            key: "c2VydmVyIGtleQ==".into(),
            api: "https://support.example.com".into(),
            ..Default::default()
        }
    }

    fn invite() -> InstallFile {
        InstallFile {
            server: "desk.example.com".into(),
            api: "https://desk.example.com".into(),
            console: "https://desk.example.com".into(),
            ..Default::default()
        }
    }

    /// neodeskapp/neodesk#805: `--silent-install` of an embedded build wrote
    /// no file, so the install never had companion=Y.
    #[test]
    fn an_install_of_a_companion_build_writes_its_own_server_as_the_companion() {
        let of = |own, invite| for_install(true, Sources { own, invite, ..Default::default() });
        let file = of(Some(own()), None).unwrap();
        assert!(file.companion);
        assert_eq!(file.server, "support.example.com");
        // What it writes passes the installed Companion's own check
        assert_eq!(offer_request(&file.render()), Some(own()));
        // The page before the install names the server of the invite
        assert_eq!(of(Some(own()), Some(invite())), Some(invite()));
        assert_eq!(of(None, Some(invite())), Some(invite()));
        assert_eq!(of(None, None), None);
        let desktop = |invite| for_install(false, Sources { own: Some(own()), invite, ..Default::default() });
        assert_eq!(desktop(Some(invite())), Some(invite()));
        assert_eq!(desktop(None), None);
    }

    #[test]
    fn an_install_over_the_companion_keeps_its_server() {
        let installed = InstallFile {
            server: "desk.example.net".into(),
            token: "once".into(),
            group: "12".into(),
            ..own()
        };
        let over = |file: Option<&InstallFile>, own, invite, built_in| {
            for_install(true, Sources { installed: Some(file.cloned()), own, invite, built_in, ..Default::default() })
        };
        // Neither the profile nor an invite takes its place: the invite only
        // moves the computer once somebody said yes to it
        for (profile, invite) in [(None, None), (Some(own()), None), (None, Some(invite())), (Some(own()), Some(invite()))] {
            assert_eq!(over(Some(&installed), profile.clone(), invite.clone(), None), Some(installed.clone()));
            // Its server is in the service's settings alone, and stays there
            assert_eq!(over(None, profile, invite, None), None);
        }
        assert_eq!(InstallFile::parse(&installed.render()), installed);
        assert_eq!(over(Some(&installed), None, Some(invite()), Some(own())), Some(own()));
    }

    /// The mark stays through every install that brings no server of its own,
    /// and an app that doesn't know it reads no companion=Y.
    #[test]
    fn the_companion_of_an_invite_keeps_its_mark() {
        let invited = InstallFile { companion: true, invited: "17".into(), ..Default::default() };
        let text = invited.render();
        assert_eq!(text, "invited=17\n");
        assert_eq!(InstallFile::parse(&text), invited);
        assert_eq!(InstallFile::parse("companion=Y\ninvited=17").invited, "17");
        let over = |own, invite, built_in| {
            for_install(true, Sources { installed: Some(Some(invited.clone())), own, invite, built_in, ..Default::default() })
        };
        let again = InstallFile { invited: "18".into(), ..invited.clone() };
        assert_eq!(over(Some(own()), Some(again), None), Some(invited.clone()));
        assert_eq!(over(None, None, Some(own())), Some(own()), "an embedded build brings its own yes");
        assert_eq!(for_update(true, false, true, Some(own())), None);
        // The folder of an app that is gone is no installed one
        let left = |file: Option<InstallFile>, invite: Option<InstallFile>| {
            for_install(true, Sources { installed: Some(file), left_over: true, own: Some(own()), invite, ..Default::default() })
        };
        for file in [None, Some(own())] {
            assert_eq!(left(file.clone(), Some(invited.clone())), Some(invited.clone()));
            assert_eq!(left(file.clone(), None), file, "without an invite as before");
        }
        // Nobody asks for it as the offer after quick support
        let with_server = InstallFile { invited: "17".into(), ..own() };
        assert_eq!(offer_request(&with_server.render()), None);
    }

    #[test]
    fn an_update_adds_the_file_an_install_of_a_companion_build_left_out() {
        assert_eq!(for_update(true, false, false, Some(own())), Some(own()));
        assert_eq!(for_update(true, false, true, Some(own())), None, "a file that is there stays");
        assert_eq!(for_update(true, true, false, Some(own())), None, "an MSI install");
        assert_eq!(for_update(false, false, false, Some(own())), None, "Desktop");
        assert_eq!(for_update(true, false, false, None), None, "no server and key");
    }

    #[test]
    fn the_product_marker_says_whose_the_file_is() {
        // Desktop and Headless share the path but must not take each other's
        // file, so each reads only its own marker.
        let desktop = InstallFile::parse("product=desktop\nserver=x\nkey=k");
        assert!(desktop.is_desktop());
        assert!(!desktop.is_headless(), "Headless must leave a Desktop file alone");
        let headless = InstallFile::parse("product=headless\nserver=x\nkey=k");
        assert!(headless.is_headless());
        assert!(!headless.is_desktop(), "Desktop must leave a Headless file alone");
        // A legacy file with no marker stays Headless's
        let legacy = InstallFile::parse("server=x\nkey=k");
        assert!(legacy.is_headless());
        assert!(!legacy.is_desktop());
        // The marker is case-insensitive and survives a round trip
        let rendered = InstallFile::parse("product=DESKTOP\nserver=x\nkey=k").render();
        assert!(rendered.contains("product=desktop\n"), "{rendered}");
        assert!(InstallFile::parse(&rendered).is_desktop());
    }
}
