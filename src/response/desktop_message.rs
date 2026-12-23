//! The message window of the response action `response.message` on a
//! Linux desktop (neodeskapp/neodesk#977): the desktop's own dialog tool
//! shows it in the session of the person at the screen, zenity (GNOME and
//! most others) or else kdialog (KDE). Windows uses the system's message
//! box from the service (actions.rs).
//!
//! - Someone is at the screen when logind reports an active graphical
//!   user session (class user, state active, type x11 or wayland, not
//!   remote), the seat0 one when there are several. A greeter, a text
//!   console or nobody signed in is no session for the window.
//! - Where the window goes comes from that account's own systemd user
//!   manager (`systemctl --user show-environment`): its WAYLAND_DISPLAY,
//!   DISPLAY, XAUTHORITY, DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR,
//!   which the desktop exported there when it started. With no display
//!   there, logind's X11 Display of the session; with neither, no window.
//!   With another graphical session of the same account (an xrdp login, a
//!   VNC server) those values can be either's, so only what is the chosen
//!   session's for certain counts ([`own_display`]): the X11 display logind
//!   names for it, or the manager's WAYLAND_DISPLAY when every other one
//!   draws with X11. Otherwise, and when logind didn't describe a session,
//!   no window opens.
//! - The tool's environment holds those values, the account's names and
//!   the session's own UTF-8 locale from the manager (C.UTF-8 when it
//!   names none: zenity reads its text in the locale's encoding), nothing
//!   of the service's and nothing read from the person's processes.
//! - The tool is one executable file from the system's program folders,
//!   never found through PATH; the same file decides the capability and
//!   runs.
//! - The text is shown as it came: zenity gets `--no-markup`, kdialog the
//!   text with its HTML characters and backslashes written as entities.
//!   Title and text go as `--option=value`, so a title starting with "-"
//!   is never read as one of the tool's own options.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/response/desktop_message.rs`.

use std::path::{Path, PathBuf};

/// The folders the dialog tool is taken from, in this order.
pub const TOOL_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin"];

/// Where loginctl is taken from, the first that exists.
pub const LOGINCTL: &[&str] = &["/usr/bin/loginctl", "/bin/loginctl"];

/// Where systemctl is taken from, the first that exists.
pub const SYSTEMCTL: &[&str] = &["/usr/bin/systemctl", "/bin/systemctl"];

/// The PATH the tool runs with.
pub const TOOL_PATH: &str = "/usr/bin:/bin";

/// A dialog tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Zenity,
    Kdialog,
}

impl Tool {
    pub fn program(self) -> &'static str {
        match self {
            Tool::Zenity => "zenity",
            Tool::Kdialog => "kdialog",
        }
    }
}

/// The tool to use and its file: zenity from the first folder of `dirs`
/// that has an executable one, else kdialog the same way, else none (the
/// device then lists no message capability). `executable` says whether a
/// path is an executable file.
pub fn find_tool(dirs: &[&Path], executable: impl Fn(&Path) -> bool) -> Option<(Tool, PathBuf)> {
    find_tools(dirs, executable).into_iter().next()
}

/// Every tool found, in the order they are tried: zenity's file, then
/// kdialog's, each from the first folder of `dirs` that has one. A tool
/// that can't start after all gives way to the next.
pub fn find_tools(dirs: &[&Path], executable: impl Fn(&Path) -> bool) -> Vec<(Tool, PathBuf)> {
    [Tool::Zenity, Tool::Kdialog]
        .into_iter()
        .filter_map(|tool| dirs.iter().map(|dir| dir.join(tool.program())).find(|p| executable(p)).map(|p| (tool, p)))
        .collect()
}

/// The arguments after the program that show `body` under `title` until
/// OK or `wait_seconds`.
pub fn args(tool: Tool, title: &str, body: &str, wait_seconds: u64) -> Vec<String> {
    match tool {
        Tool::Zenity => vec![
            "--info".to_owned(),
            "--no-markup".to_owned(),
            "--width=420".to_owned(),
            format!("--title={title}"),
            format!("--text={body}"),
            format!("--timeout={wait_seconds}"),
        ],
        // kdialog has no time limit: the caller ends it after wait_seconds
        Tool::Kdialog => vec![
            format!("--title={title}"),
            format!("--msgbox=<qt>{}</qt>", entities(body).replace('\n', "<br>")),
        ],
    }
}

/// `text` with `& < > " ' \` as HTML entities.
fn entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\\' => out.push_str("&#92;"),
            c => out.push(c),
        }
    }
    out
}

/// How a window ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Closed {
    Ok,
    TimedOut,
    Failed(String),
}

/// How the window ended, by the tool's exit code (None: it ended by a
/// signal) and whether the caller ended it at the time limit.
pub fn closed(tool: Tool, code: Option<i32>, ended_at_limit: bool) -> Closed {
    if ended_at_limit {
        return Closed::TimedOut;
    }
    match (tool, code) {
        (_, Some(0)) => Closed::Ok,
        (Tool::Zenity, Some(5)) => Closed::TimedOut,
        (_, Some(1)) => Closed::Failed("The window closed without OK.".to_owned()),
        (_, Some(code)) => Closed::Failed(format!("The window could not be shown ({} exited with {code}).", tool.program())),
        (_, None) => Closed::Failed(format!("{} was stopped.", tool.program())),
    }
}

/// A logind session as `loginctl show-session <id>` describes it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub uid: u32,
    pub user: String,
    pub class: String,
    pub state: String,
    pub kind: String,
    pub remote: bool,
    pub seat: String,
    /// The X11 display logind knows ("" for Wayland)
    pub display: String,
}

/// The session IDs of `loginctl list-sessions --no-legend`.
pub fn session_ids(list: &str) -> Vec<String> {
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned)
        .collect()
}

/// The session `id` from the `key=value` lines of `loginctl show-session`.
pub fn parse_session(id: &str, text: &str) -> Session {
    let mut s = Session { id: id.to_owned(), ..Default::default() };
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "User" => s.uid = value.parse().unwrap_or(0),
            "Name" => s.user = value.to_owned(),
            "Class" => s.class = value.to_owned(),
            "State" => s.state = value.to_owned(),
            "Type" => s.kind = value.to_owned(),
            "Remote" => s.remote = value == "yes",
            "Seat" => s.seat = value.to_owned(),
            "Display" => s.display = value.to_owned(),
            _ => {}
        }
    }
    s
}

/// The session the window opens in: the active graphical session of a
/// signed-in person on this computer's screen; the seat0 one when there
/// are several, none when that doesn't decide. Root's session and a
/// greeter's never count.
pub fn choose_session(sessions: &[Session]) -> Option<&Session> {
    let fit: Vec<&Session> = sessions
        .iter()
        .filter(|s| {
            s.class == "user"
                && s.state == "active"
                && matches!(s.kind.as_str(), "x11" | "wayland")
                && !s.remote
                && s.uid != 0
                && !s.user.is_empty()
        })
        .collect();
    match fit.as_slice() {
        [one] => Some(one),
        _ => {
            let seat0: Vec<&Session> = fit.iter().copied().filter(|s| s.seat == "seat0").collect();
            if seat0.len() == 1 { Some(seat0[0]) } else { None }
        }
    }
}

/// Why no window opens in the chosen session.
#[derive(Debug, PartialEq, Eq)]
pub enum NoDisplay {
    /// Another graphical session of the same account whose display the user
    /// manager's may be, or a session logind didn't describe.
    Ambiguous,
    /// Neither the user manager nor logind names a display.
    NoDisplay,
    /// The user manager names a runtime folder that isn't the account's.
    OtherRuntime,
}

/// The arguments of the systemctl call that prints the environment of the
/// user manager of `uid`: as root through the manager of that account
/// (`--machine=<uid>@.host`), as the account itself through its own (the
/// caller sets XDG_RUNTIME_DIR then, see [`manager_runtime_env`]).
pub fn manager_args(uid: u32, as_root: bool) -> Vec<String> {
    let mut args = vec!["--user".to_owned()];
    if as_root {
        args.push(format!("--machine={uid}@.host"));
    }
    args.push("--no-pager".to_owned());
    args.push("show-environment".to_owned());
    args
}

/// The one variable the systemctl call of the account itself gets: where
/// its manager's bus is.
pub fn manager_runtime_env(uid: u32) -> (&'static str, String) {
    ("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
}

/// What the user manager says about where the desktop is.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ManagerEnv {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub xauthority: Option<String>,
    pub dbus: Option<String>,
    pub runtime: Option<String>,
    /// LANG and LC_* values that name a UTF-8 locale
    pub locale: Vec<(&'static str, String)>,
}

/// The locale variables the tool takes from the user manager.
const LOCALE_KEYS: &[&str] = &[
    "LANG", "LANGUAGE", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LC_NUMERIC", "LC_TIME", "LC_COLLATE",
    "LC_MONETARY", "LC_PAPER", "LC_NAME", "LC_ADDRESS", "LC_TELEPHONE", "LC_MEASUREMENT", "LC_IDENTIFICATION",
];

/// The locale the tool gets when the session names no UTF-8 one: zenity
/// reads its title and text in the locale's encoding, and in the C locale
/// a non-ASCII character ends it before the window shows.
pub const FALLBACK_LOCALE: &str = "C.UTF-8";

/// Whether the locale `value` (de_DE.UTF-8, C.utf8) has UTF-8 encoding.
pub fn is_utf8_locale(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains(".utf-8") || lower.contains(".utf8")
}

/// The values of `systemctl --user show-environment`. A value systemd
/// printed quoted (`$'...'`, it has characters a shell would read) or one
/// with a control character is left out.
pub fn parse_manager_env(text: &str) -> ManagerEnv {
    let mut env = ManagerEnv::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        if value.is_empty() || value.starts_with("$'") || value.chars().any(char::is_control) {
            continue;
        }
        if let Some(key) = LOCALE_KEYS.iter().find(|k| **k == key) {
            // LANGUAGE is a list of languages, no encoding
            if *key == "LANGUAGE" || is_utf8_locale(value) {
                env.locale.push((key, value.to_owned()));
            }
            continue;
        }
        let slot = match key {
            "WAYLAND_DISPLAY" => &mut env.wayland_display,
            "DISPLAY" => &mut env.display,
            "XAUTHORITY" => &mut env.xauthority,
            "DBUS_SESSION_BUS_ADDRESS" => &mut env.dbus,
            "XDG_RUNTIME_DIR" => &mut env.runtime,
            _ => continue,
        };
        *slot = Some(value.to_owned());
    }
    env
}

/// What the user manager's values mean for `session` while the account has
/// the other graphical sessions `others`, which share the manager: the ones
/// that are this session's for certain. None when that leaves no display.
///
/// - X11: logind names each session's display. The manager's X authority
///   file counts when it names the same display.
/// - Wayland: logind names no socket. An X11 session has none, so with only
///   such others the manager's WAYLAND_DISPLAY is this session's; DISPLAY
///   and XAUTHORITY can be theirs.
/// - The bus is the account's own one, not one a session started for itself.
fn own_display(session: &Session, others: &[&Session], manager: &ManagerEnv) -> Option<ManagerEnv> {
    let mut own = ManagerEnv {
        runtime: manager.runtime.clone(),
        locale: manager.locale.clone(),
        ..Default::default()
    };
    match session.kind.as_str() {
        "x11" if !session.display.is_empty() => {
            own.display = Some(session.display.clone());
            if manager.display.as_deref() == Some(&session.display) {
                own.xauthority = manager.xauthority.clone();
            }
        }
        "wayland" if others.iter().all(|s| s.kind == "x11") => {
            own.wayland_display = Some(manager.wayland_display.clone()?);
        }
        _ => return None,
    }
    Some(own)
}

/// The tool's whole environment for `session` from what its user manager
/// says (`manager`): nothing of the service and nothing read from other
/// processes. `all` are the sessions logind described, `unresolved` says
/// whether it failed to describe one it listed; `home` is the account's
/// home folder and `runtime` its runtime folder (checked to be the
/// account's own). `gdm_xauth` is asked for GDM's X authority file only
/// when there is an X11 display and the manager names none.
pub fn session_env(
    session: &Session,
    all: &[Session],
    unresolved: bool,
    manager: &ManagerEnv,
    home: &str,
    runtime: &str,
    gdm_xauth: impl FnOnce() -> Option<String>,
) -> Result<Vec<(&'static str, String)>, NoDisplay> {
    let others: Vec<&Session> = all
        .iter()
        .filter(|s| s.id != session.id && s.uid == session.uid && matches!(s.kind.as_str(), "x11" | "wayland"))
        .collect();
    if unresolved {
        return Err(NoDisplay::Ambiguous);
    }
    let own;
    let manager = if others.is_empty() {
        manager
    } else {
        own = own_display(session, &others, manager).ok_or(NoDisplay::Ambiguous)?;
        &own
    };
    if manager.runtime.as_deref().is_some_and(|r| r.trim_end_matches('/') != runtime) {
        return Err(NoDisplay::OtherRuntime);
    }
    let wayland = manager.wayland_display.clone();
    let display = manager.display.clone().or_else(|| {
        (session.kind == "x11" && !session.display.is_empty()).then(|| session.display.clone())
    });
    if wayland.is_none() && display.is_none() {
        return Err(NoDisplay::NoDisplay);
    }
    let mut env = vec![
        ("PATH", TOOL_PATH.to_owned()),
        ("HOME", home.to_owned()),
        ("USER", session.user.clone()),
        ("LOGNAME", session.user.clone()),
        ("XDG_RUNTIME_DIR", runtime.to_owned()),
        ("DBUS_SESSION_BUS_ADDRESS", manager.dbus.clone().unwrap_or_else(|| format!("unix:path={runtime}/bus"))),
        ("XDG_SESSION_TYPE", session.kind.clone()),
    ];
    // The session's own UTF-8 locale, else C.UTF-8
    if !manager.locale.iter().any(|(k, _)| *k == "LANG") {
        env.push(("LANG", FALLBACK_LOCALE.to_owned()));
    }
    env.extend(manager.locale.iter().cloned());
    if let Some(wayland) = wayland {
        env.push(("WAYLAND_DISPLAY", wayland));
    }
    if let Some(display) = display {
        env.push(("DISPLAY", display));
        // Without one Xlib reads ~/.Xauthority itself
        if let Some(xauth) = manager.xauthority.clone().or_else(gdm_xauth) {
            env.push(("XAUTHORITY", xauth));
        }
    }
    env.retain(|(_, v)| !v.is_empty());
    Ok(env)
}

/// GDM's X authority file of `uid`, in its runtime folder.
pub fn gdm_xauthority(uid: u32) -> String {
    format!("/run/user/{uid}/gdm/Xauthority")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenity_first_then_kdialog_from_the_system_folders_only() {
        let dirs = [Path::new("/usr/bin"), Path::new("/bin")];
        let has = |files: &'static [&'static str]| move |p: &Path| files.iter().any(|f| Path::new(f) == p);
        assert_eq!(find_tool(&dirs, has(&["/usr/bin/zenity", "/usr/bin/kdialog"])), Some((Tool::Zenity, "/usr/bin/zenity".into())));
        assert_eq!(find_tool(&dirs, has(&["/bin/zenity"])), Some((Tool::Zenity, "/bin/zenity".into())));
        // A zenity that isn't executable doesn't hide kdialog
        assert_eq!(find_tool(&dirs, has(&["/usr/bin/kdialog"])), Some((Tool::Kdialog, "/usr/bin/kdialog".into())));
        assert_eq!(find_tool(&dirs, has(&["/home/me/bin/zenity"])), None);
        assert_eq!(find_tool(&dirs, |_| false), None);
        assert_eq!(
            find_tools(&dirs, has(&["/bin/zenity", "/usr/bin/kdialog"])),
            vec![(Tool::Zenity, "/bin/zenity".into()), (Tool::Kdialog, "/usr/bin/kdialog".into())]
        );
    }

    /// The text is never markup: a link or a tag in it shows as typed; a
    /// title starting with "-" stays the title.
    #[test]
    fn the_text_shows_as_it_came() {
        let body = "From your IT\n\nSee <b>this</b> & <a href='x'>that</a> in C:\\new";
        let z = args(Tool::Zenity, "-platform", body, 60);
        assert!(z.contains(&"--no-markup".to_owned()));
        assert!(z.contains(&format!("--text={body}")));
        assert!(z.contains(&"--timeout=60".to_owned()));
        assert!(z.contains(&"--title=-platform".to_owned()));
        let k = args(Tool::Kdialog, "-platform", body, 60);
        assert_eq!(
            k,
            vec![
                "--title=-platform".to_owned(),
                "--msgbox=<qt>From your IT<br><br>See &lt;b&gt;this&lt;/b&gt; &amp; &lt;a href=&#39;x&#39;&gt;that&lt;/a&gt; in C:&#92;new</qt>".to_owned()
            ]
        );
        for a in z.iter().chain(k.iter()) {
            assert!(a.starts_with("--"), "{a}");
        }
    }

    #[test]
    fn the_end_of_the_window_reads_as_ok_time_or_failure() {
        assert_eq!(closed(Tool::Zenity, Some(0), false), Closed::Ok);
        assert_eq!(closed(Tool::Zenity, Some(5), false), Closed::TimedOut);
        assert_eq!(closed(Tool::Kdialog, Some(5), false), Closed::Failed("The window could not be shown (kdialog exited with 5).".to_owned()));
        assert_eq!(closed(Tool::Kdialog, None, true), Closed::TimedOut);
        assert!(matches!(closed(Tool::Zenity, Some(1), false), Closed::Failed(_)));
        assert!(matches!(closed(Tool::Zenity, None, false), Closed::Failed(_)));
    }

    fn sample(id: &str, text: &str) -> Session {
        parse_session(id, text)
    }

    /// From logind's own answers: a greeter, a text console, two sessions
    /// of one person, nobody signed in.
    #[test]
    fn the_window_goes_to_the_active_graphical_session_of_a_person() {
        let list = "     2   1000 anna seat0 tty2\n    c1    127 sddm seat0 tty1\n     5   1000 anna      pts/0\n\n";
        assert_eq!(session_ids(list), vec!["2", "c1", "5"]);
        let greeter = sample("c1", "Id=c1\nUser=127\nName=sddm\nSeat=seat0\nType=x11\nClass=greeter\nState=active\nRemote=no\nDisplay=:0\n");
        let anna_x11 = sample("2", "Id=2\nUser=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\nRemote=no\nDisplay=:1\n");
        let anna_ssh = sample("5", "Id=5\nUser=1000\nName=anna\nType=tty\nClass=user\nState=active\nRemote=yes\nRemoteHost=10.0.0.5\n");
        let anna_away = sample("3", "Id=3\nUser=1000\nName=anna\nSeat=seat0\nType=wayland\nClass=user\nState=online\nRemote=no\n");
        assert_eq!(anna_x11.uid, 1000);
        assert_eq!(anna_x11.display, ":1");
        // Only the greeter: nobody is signed in
        assert_eq!(choose_session(&[greeter.clone()]), None);
        assert_eq!(choose_session(&[]), None);
        // The person's active desktop, not the greeter, the ssh login or the
        // session that isn't in front
        let all = [greeter.clone(), anna_ssh.clone(), anna_away.clone(), anna_x11.clone()];
        assert_eq!(choose_session(&all).map(|s| s.id.as_str()), Some("2"));
        // Two active graphical sessions: the seat0 one
        let mut other_seat = anna_x11.clone();
        other_seat.id = "7".into();
        other_seat.seat = "seat1".into();
        other_seat.display = ":2".into();
        assert_eq!(choose_session(&[other_seat.clone(), anna_x11.clone()]).map(|s| s.id.as_str()), Some("2"));
        let mut no_seat0 = anna_x11.clone();
        no_seat0.seat = "seat2".into();
        assert_eq!(choose_session(&[other_seat, no_seat0]), None, "two sessions and no seat0 decides nothing");
        // Root's session doesn't count
        let mut root = anna_x11.clone();
        root.uid = 0;
        root.user = "root".into();
        assert_eq!(choose_session(&[root]), None);
    }

    fn manager(text: &str) -> ManagerEnv {
        parse_manager_env(text)
    }

    /// What systemd prints for the user manager: the desktop's values
    /// only, never one it had to quote.
    #[test]
    fn the_user_managers_values_are_read_as_printed() {
        // From ndlab-linux (XFCE on X11 under lightdm, Ubuntu 24.04)
        let xfce = manager("HOME=/home/tester\nLANG=en_US.UTF-8\nXDG_RUNTIME_DIR=/run/user/1001\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1001/bus\nDISPLAY=:0\nXAUTHORITY=/home/tester/.Xauthority\nXDG_SESSION_TYPE=x11\nXDG_CURRENT_DESKTOP=XFCE\n");
        assert_eq!(
            xfce,
            ManagerEnv {
                wayland_display: None,
                display: Some(":0".into()),
                xauthority: Some("/home/tester/.Xauthority".into()),
                dbus: Some("unix:path=/run/user/1001/bus".into()),
                runtime: Some("/run/user/1001".into()),
                locale: vec![("LANG", "en_US.UTF-8".into())],
            }
        );
        let quoted = manager("DISPLAY=$':0\\nX'\nWAYLAND_DISPLAY=wayland-0\nXAUTHORITY=\n");
        assert_eq!(quoted.display, None);
        assert_eq!(quoted.xauthority, None);
        assert_eq!(quoted.wayland_display.as_deref(), Some("wayland-0"));
        assert_eq!(manager_args(1001, true), vec!["--user", "--machine=1001@.host", "--no-pager", "show-environment"]);
        assert_eq!(manager_args(1001, false), vec!["--user", "--no-pager", "show-environment"]);
        assert_eq!(manager_runtime_env(1001), ("XDG_RUNTIME_DIR", "/run/user/1001".to_owned()));
    }

    /// The window goes where the account's user manager says, X11 or
    /// Wayland; logind's X11 display only when the manager names none.
    #[test]
    fn the_environment_comes_from_the_user_manager() {
        let x11 = sample("2", "User=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\nDisplay=:1\n");
        let no_gdm = || -> Option<String> { None };
        let env = session_env(
            &x11,
            &[x11.clone()],
            false,
            &manager("DISPLAY=:0\nXAUTHORITY=/home/anna/.Xauthority\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nXDG_RUNTIME_DIR=/run/user/1000\n"),
            "/home/anna",
            "/run/user/1000",
            no_gdm,
        );
        assert_eq!(
            env,
            Ok(vec![
                ("PATH", TOOL_PATH.to_owned()),
                ("HOME", "/home/anna".to_owned()),
                ("USER", "anna".to_owned()),
                ("LOGNAME", "anna".to_owned()),
                ("XDG_RUNTIME_DIR", "/run/user/1000".to_owned()),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus".to_owned()),
                ("XDG_SESSION_TYPE", "x11".to_owned()),
                ("LANG", "C.UTF-8".to_owned()),
                ("DISPLAY", ":0".to_owned()),
                ("XAUTHORITY", "/home/anna/.Xauthority".to_owned()),
            ])
        );
        // The manager names no display: logind's of the X11 session, with
        // GDM's authority file when the manager names none
        let env = session_env(&x11, &[x11.clone()], false, &manager(""), "/home/anna", "/run/user/1000", || Some(gdm_xauthority(1000))).unwrap();
        assert!(env.contains(&("DISPLAY", ":1".to_owned())), "{env:?}");
        assert!(env.contains(&("XAUTHORITY", "/run/user/1000/gdm/Xauthority".to_owned())), "{env:?}");
        assert!(env.contains(&("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus".to_owned())), "{env:?}");
        // Wayland: the manager's socket, and no X authority looked for
        // without a display
        let wayland = sample("3", "User=1000\nName=anna\nSeat=seat0\nType=wayland\nClass=user\nState=active\n");
        let env = session_env(&wayland, &[wayland.clone()], false, &manager("WAYLAND_DISPLAY=wayland-1\n"), "/home/anna", "/run/user/1000", || -> Option<String> { panic!("looked for an X authority") }).unwrap();
        assert!(env.contains(&("WAYLAND_DISPLAY", "wayland-1".to_owned())), "{env:?}");
        assert!(!env.iter().any(|(k, _)| *k == "DISPLAY" || *k == "XAUTHORITY"), "{env:?}");
        // GNOME on Wayland exports both: both go to the tool
        let env = session_env(&wayland, &[wayland.clone()], false, &manager("WAYLAND_DISPLAY=wayland-0\nDISPLAY=:0\n"), "/home/anna", "/run/user/1000", no_gdm).unwrap();
        assert!(env.contains(&("WAYLAND_DISPLAY", "wayland-0".to_owned())) && env.contains(&("DISPLAY", ":0".to_owned())), "{env:?}");
    }

    /// No display named, or no telling whose it is: no window (#977).
    #[test]
    fn without_a_display_of_the_session_no_window_opens() {
        let wayland = sample("2", "User=1000\nName=anna\nSeat=seat0\nType=wayland\nClass=user\nState=active\n");
        let seat1 = sample("7", "User=1000\nName=anna\nSeat=seat1\nType=wayland\nClass=user\nState=active\n");
        let x11_no_display = sample("4", "User=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\n");
        let with_socket = manager("WAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\n");
        let env = |s: &Session, all: &[Session], unresolved: bool, m: &ManagerEnv| {
            session_env(s, all, unresolved, m, "/home/anna", "/run/user/1000", || None).map(|_| ())
        };
        // The manager names no display: Wayland has no fallback
        assert_eq!(env(&wayland, &[wayland.clone()], false, &manager("XDG_RUNTIME_DIR=/run/user/1000\n")), Err(NoDisplay::NoDisplay));
        assert_eq!(env(&x11_no_display, &[x11_no_display.clone()], false, &manager("")), Err(NoDisplay::NoDisplay));
        // Two graphical sessions of the account share one manager
        assert_eq!(env(&wayland, &[wayland.clone(), seat1.clone()], false, &with_socket), Err(NoDisplay::Ambiguous));
        let mut closing = seat1.clone();
        closing.state = "closing".into();
        assert_eq!(env(&wayland, &[wayland.clone(), closing], false, &with_socket), Err(NoDisplay::Ambiguous));
        // A session logind didn't describe may be one
        assert_eq!(env(&wayland, &[wayland.clone()], true, &with_socket), Err(NoDisplay::Ambiguous));
        // A runtime folder that isn't the account's
        assert_eq!(env(&wayland, &[wayland.clone()], false, &manager("WAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/tmp/x\n")), Err(NoDisplay::OtherRuntime));
        // Another person's session, or the same person's ssh login, doesn't
        // make it ambiguous
        let mut ben = seat1.clone();
        ben.uid = 1001;
        ben.user = "ben".into();
        let ssh = sample("9", "User=1000\nName=anna\nType=tty\nClass=user\nState=active\nRemote=yes\n");
        assert_eq!(env(&wayland, &[wayland.clone(), ben, ssh], false, &with_socket), Ok(()));
    }

    /// An xrdp login or a VNC server of the same account beside the screen's
    /// session shares its user manager (#1160): the window still opens at
    /// the screen, with the display that is certainly that session's.
    #[test]
    fn a_second_session_of_the_account_leaves_the_screens_window() {
        let screen = sample("2", "User=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\nDisplay=:0\n");
        let wayland = sample("3", "User=1000\nName=anna\nSeat=seat0\nType=wayland\nClass=user\nState=active\n");
        let xrdp = sample("c5", "User=1000\nName=anna\nType=x11\nClass=user\nState=active\nDisplay=:10\n");
        // The xrdp login came last and wrote its own display over the first
        let theirs = manager("DISPLAY=:10\nXAUTHORITY=/home/anna/.xrdp-auth\nDBUS_SESSION_BUS_ADDRESS=unix:path=/tmp/xrdp-bus\nWAYLAND_DISPLAY=wayland-0\n");
        let env = |s: &Session, others: &[Session], m: &ManagerEnv, gdm: Option<&str>| {
            let all: Vec<Session> = others.iter().cloned().chain([s.clone()]).collect();
            session_env(s, &all, false, m, "/home/anna", "/run/user/1000", || gdm.map(str::to_owned))
        };
        let get = |env: &[(&'static str, String)], key: &str| env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());

        let x11 = env(&screen, &[xrdp.clone()], &theirs, Some("/run/user/1000/gdm/Xauthority")).unwrap();
        assert_eq!(get(&x11, "DISPLAY").as_deref(), Some(":0"));
        assert_eq!(get(&x11, "XAUTHORITY").as_deref(), Some("/run/user/1000/gdm/Xauthority"));
        assert_eq!(get(&x11, "DBUS_SESSION_BUS_ADDRESS").as_deref(), Some("unix:path=/run/user/1000/bus"));
        assert_eq!(get(&x11, "WAYLAND_DISPLAY"), None);
        // The manager still names the screen's display: its authority file is that one's
        let ours = manager("DISPLAY=:0\nXAUTHORITY=/home/anna/.Xauthority-0\n");
        assert_eq!(get(&env(&screen, &[xrdp.clone()], &ours, None).unwrap(), "XAUTHORITY").as_deref(), Some("/home/anna/.Xauthority-0"));

        let wl = env(&wayland, &[xrdp.clone()], &theirs, None).unwrap();
        assert_eq!(get(&wl, "WAYLAND_DISPLAY").as_deref(), Some("wayland-0"));
        assert_eq!((get(&wl, "DISPLAY"), get(&wl, "XAUTHORITY")), (None, None));

        // No telling: two Wayland sessions, no socket named, no display of an X11 session
        let headless = sample("c6", "User=1000\nName=anna\nType=wayland\nClass=user\nState=active\n");
        let mut unnamed = screen.clone();
        unnamed.display.clear();
        for (session, other, manager) in [(&wayland, &headless, &theirs), (&wayland, &xrdp, &ours), (&unnamed, &xrdp, &theirs)] {
            assert_eq!(env(session, &[other.clone()], manager, None), Err(NoDisplay::Ambiguous), "{session:?}");
        }
    }

    /// The tool reads its text in the session's own UTF-8 locale, else in
    /// C.UTF-8, never in the C locale, where zenity ends at the first
    /// non-ASCII character before the window shows.
    #[test]
    fn the_tool_gets_a_utf8_locale() {
        let x11 = sample("2", "User=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\n");
        let env = |text: &str| session_env(&x11, &[x11.clone()], false, &manager(text), "/home/anna", "/run/user/1000", || None).unwrap();
        let get = |env: &[(&'static str, String)], key: &str| env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
        // The session's German locale, with its own LC_TIME and language list
        let de = env("DISPLAY=:0\nLANG=de_DE.UTF-8\nLC_TIME=de_DE.utf8\nLANGUAGE=de:en\n");
        assert_eq!(get(&de, "LANG").as_deref(), Some("de_DE.UTF-8"));
        assert_eq!(get(&de, "LC_TIME").as_deref(), Some("de_DE.utf8"));
        assert_eq!(get(&de, "LANGUAGE").as_deref(), Some("de:en"));
        assert_eq!(de.iter().filter(|(k, _)| *k == "LANG").count(), 1);
        // None named, or one without UTF-8: C.UTF-8, and no LC_* that
        // would override it with another encoding
        for text in ["DISPLAY=:0\n", "DISPLAY=:0\nLANG=C\n", "DISPLAY=:0\nLANG=de_DE.ISO-8859-1\nLC_CTYPE=POSIX\nLC_ALL=C\n"] {
            let env = env(text);
            assert_eq!(get(&env, "LANG").as_deref(), Some(FALLBACK_LOCALE), "{text}");
            assert!(!env.iter().any(|(k, _)| k.starts_with("LC_")), "{text}: {env:?}");
        }
        // LC_ALL naming UTF-8 goes through as it is
        assert_eq!(get(&env("DISPLAY=:0\nLC_ALL=en_GB.UTF-8\n"), "LC_ALL").as_deref(), Some("en_GB.UTF-8"));
        assert!(is_utf8_locale("C.UTF-8") && is_utf8_locale("ja_JP.utf8") && !is_utf8_locale("POSIX") && !is_utf8_locale("en_US"));
    }
}
