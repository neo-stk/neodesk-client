//! Moving the installed Companion to another server, on Windows alone: only
//! there a setup file opens the app that is installed already, and only there
//! the service writes the install-time file, which fixes the server
//! (install_file.rs).
//!
//! The setup file of another server changes nothing at first. It starts the
//! installed app with [`OFFER`] before its invite, and the service remembers
//! that invite for [`LASTS`]. The window asks about it and about no other: a
//! link from a page or a mail comes without the switch. After a yes the window
//! has the join done by a process with administrator rights ([`JOIN`]), and
//! the service writes the file anew when that process sets the server
//! ([`move_server`]).
//!
//! Only an administrator moves the Companion. The server in the install-time
//! file may use the service's full rights (server_rights.rs), so the unlock
//! PIN and an unlocked window don't count, as those run as the person. Any
//! program of the person can start that process too, and Windows' prompt names
//! no server. So the process asks in a window of its own, which nobody without
//! rights can answer, and joins the server it named there and no other
//! ([`join_shown`]).

// The tests of what decides run on every system
#![cfg_attr(not(windows), allow(dead_code))]

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{config::keys, log};

use super::{
    companion,
    http::{Http, OnboardError},
    install_file::InstallFile,
    join::{self, Joined},
    join_rights::server_host,
    link::{self, Console, Kind},
    Accept, JoinEnd, OPTION_CONSOLE,
};
use crate::server_rights::{real_host, with_port, Shown};

/// The switch before the link of a setup file's invite. It counts only as the
/// first argument with nothing but the link after it: what a page or a mail
/// opens starts with the link.
pub const OFFER: &str = "--offer-move";

/// The switch before the link the window joins with administrator rights.
pub const JOIN: &str = "--join-for-window";

/// Under this name the service keeps the invite: the process a setup file
/// starts sets it, and the window ends it with "" after a No.
pub const IPC_INVITE: &str = "nd-move-invite";
/// Under this one how the join ended, from the process with administrator
/// rights for the window.
const IPC_END: &str = "nd-move-end";

/// The invite of the last setup file, as its link, and since when. Only the
/// service's process has it. It gives no rights.
static INVITE: Mutex<Option<(String, Instant)>> = Mutex::new(None);
const LASTS: Duration = Duration::from_secs(60 * 60);

/// How long the question to the administrator waits. Without an answer it is a
/// no.
const ANSWER_WITHIN: Duration = Duration::from_secs(5 * 60);

/// How the join for the window ended, a [`JoinEnd`] as JSON, until the window
/// asks. Only the service's process has it.
static END: Mutex<String> = Mutex::new(String::new());

/// The link of the invite to join that `text` is, always written the same way.
fn join_link(text: &str) -> Option<String> {
    let invite = link::parse(text).ok()?;
    invite.deep_link().filter(|_| invite.kind == Some(Kind::Join))
}

/// The invite after `switch` in `arguments`, all a process was started with.
fn invite_after(switch: &str, arguments: &[String]) -> Option<String> {
    match arguments {
        [first, link] if first == switch => join_link(link),
        _ => None,
    }
}

/// Remembers the invite `text`; anything else ends the one that is there.
pub fn set_invite(text: &str) {
    *INVITE.lock().unwrap() = join_link(text).map(|link| (link, Instant::now()));
}

/// The link of the invite that is remembered, "" for none.
pub fn invite() -> String {
    lasting(&INVITE.lock().unwrap(), Instant::now())
}

fn lasting(invite: &Option<(String, Instant)>, now: Instant) -> String {
    invite
        .as_ref()
        .filter(|(_, since)| now.saturating_duration_since(*since) < LASTS)
        .map_or_else(String::new, |(link, _)| link.clone())
}

/// Whether `name` is one of the two above.
pub fn is_ipc(name: &str) -> bool {
    [IPC_INVITE, IPC_END].contains(&name)
}

/// What the service answers when a process asks for `name`. How a join ended
/// it says once.
pub fn told(name: &str) -> String {
    match name {
        IPC_INVITE => invite(),
        _ => std::mem::take(&mut *END.lock().unwrap()),
    }
}

/// The service takes `value` for `name` from another process.
pub fn take(name: &str, value: String, by_administrator: bool) {
    match name {
        IPC_INVITE => set_invite(&value),
        _ if by_administrator => *END.lock().unwrap() = value,
        _ => log::warn!("Left the end of a join: only an administrator joins for the window"),
    }
}

/// `file` for the server in `options`, None when that isn't the Companion's
/// file or the server is on the same host.
fn moved_file(file: &InstallFile, options: &HashMap<String, String>) -> Option<InstallFile> {
    let option = |key: &str| options.get(key).cloned().unwrap_or_default();
    let server = option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER);
    let host = server_host(&server);
    // The old one is still there when the new server names none
    let console = Some(option(OPTION_CONSOLE)).filter(|console| *console != file.console_or_api());
    (file.companion && !host.is_empty() && host != server_host(&file.server)).then(|| InstallFile {
        companion: true,
        server,
        key: option(keys::OPTION_KEY),
        api: option(keys::OPTION_API_SERVER),
        console: console.unwrap_or_default(),
        ..Default::default()
    })
}

/// The file the service writes for `options`: while it remembers an `invite`,
/// and when `by_administrator` (server_rights.rs, `allow_set`) set the server
/// in them.
fn move_to(
    file: Option<InstallFile>,
    invite: &str,
    by_administrator: bool,
    options: &HashMap<String, String>,
) -> Option<InstallFile> {
    file.filter(|_| by_administrator && !invite.is_empty())
        .and_then(|file| moved_file(&file, options))
}

/// Before the service takes `options` of another process: the install-time
/// file fixes the server, so for another one it is written anew.
pub fn move_server(options: &HashMap<String, String>, by_administrator: bool) {
    let Some(moved) = move_to(companion::install_file(), &invite(), by_administrator, options) else {
        return;
    };
    #[cfg(windows)]
    if let Err(err) = crate::platform::windows::write_companion_install_file(&moved.render()) {
        log::error!("The Companion keeps its server, its install-time file can't be written: {err}");
        return;
    }
    log::info!("An administrator moved the Companion to {}", moved.server);
    set_invite("");
    companion::adopt(moved);
}

/// Tells the service which invite a setup file or an administrator brings, and
/// waits until it knows.
pub(super) fn offer(link: &str) {
    let told = crate::ipc::command::wait_for_server()
        && crate::ipc::set_config(IPC_INVITE, link.to_owned()).is_ok()
        && (0..20).any(|_| offered(link) == link || pause());
    if !told {
        log::warn!("The service doesn't know the invite of the setup file");
    }
}

/// Between two questions to the service.
fn pause() -> bool {
    std::thread::sleep(Duration::from_millis(100));
    false
}

/// The invite of `link` as the service remembers it, "" when it remembers none
/// or another one.
pub fn offered(link: &str) -> String {
    let invite = crate::ipc::get_config(IPC_INVITE);
    join_link(link)
        .filter(|link| invite.is_ok_and(|invite| invite.as_ref() == Some(link)))
        .unwrap_or_default()
}

/// Somebody said no to the invite of `link`: the service forgets it, unless it
/// has another one by now.
pub fn decline(link: &str) {
    if !offered(link).is_empty() {
        crate::ipc::set_config(IPC_INVITE, String::new()).ok();
    }
}

/// Runs what a setup file or the window started this process for with
/// `arguments`. False when it was started for something else.
#[cfg(windows)]
pub(super) fn run(arguments: &[String]) -> bool {
    if let Some(link) = invite_after(OFFER, arguments) {
        offer(&link);
        // With the link alone it also reaches a window that is open already
        let opened = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg(&link).spawn());
        if let Err(err) = opened {
            log::error!("The app didn't open with the invite: {err}");
        }
        return true;
    }
    if let Some(link) = invite_after(JOIN, arguments) {
        let end = join_for_window(&link);
        let told = crate::ipc::set_config(IPC_END, serde_json::to_string(&end).unwrap_or_default());
        if let Err(err) = told {
            log::warn!("The service doesn't know how the join ended: {err}");
        }
        std::process::exit(if end.is_ok() { 0 } else { 1 });
    }
    false
}

/// The join in the process with administrator rights.
#[cfg(windows)]
fn join_for_window(link: &str) -> JoinEnd {
    if !crate::core_main::by_administrator() {
        return Err(OnboardError::NoRights);
    }
    let invite = link::parse(link).map_err(|_| OnboardError::NotALink)?;
    let console = invite.console.ok_or(OnboardError::NeedsServer)?;
    // Before anybody is asked, as the join would fail
    if !crate::ipc::command::wait_for_server() {
        return Err(OnboardError::NoService);
    }
    let leaves = crate::ipc::get_options()
        .get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
        .and_then(|server| plain_address(server));
    let (shown, https) = (server_at(&console)?, console.https);
    join_shown(&shown, &|server| ask(server, https, leaves.as_deref()), |accept| {
        offer(link);
        super::join_end(&super::join_if(Some(console), &invite.code, accept))
    })
}

/// The server behind `console`, with the key it says it has. Uses up no
/// invite.
fn server_at(console: &Console) -> Result<Shown, OnboardError> {
    let answer = super::block_on(async { Http::new(console.clone()).await?.get("/api/server-key", None).await })
        .unwrap_or(Err(OnboardError::Server(0)))?;
    Shown::named(&console.host_port(), &console.base(), &answer.text("key"))
        .filter(|shown| shown.hosts().is_some())
        .ok_or(OnboardError::Server(answer.status))
}

/// Joins the server `shown` after a yes of `ask`. `join` takes over nothing
/// before it asked whether the server that answered is that one.
fn join_shown(shown: &Shown, ask: &dyn Fn(&Shown) -> bool, join: impl FnOnce(&Accept) -> JoinEnd) -> JoinEnd {
    if !ask(shown) {
        return Err(OnboardError::NotAllowed);
    }
    join(&|joined, _| accept(shown, joined, ask).map(|_| true))
}

/// Whether `joined` is the server `shown`. The key says which server it is.
/// One with this key at another address, as where the console has a name of its
/// own, is asked about again with that address.
fn accept(shown: &Shown, joined: &Joined, ask: &dyn Fn(&Shown) -> bool) -> Result<(), OnboardError> {
    let answered = Shown::of(&options_of(joined))
        .filter(|answered| answered.key == shown.key && answered.hosts().is_some())
        .ok_or(OnboardError::OtherServer)?;
    if answered.on_the_host_of(shown) || ask(&answered) {
        Ok(())
    } else {
        Err(OnboardError::NotAllowed)
    }
}

/// The options that the server in `joined` sets.
fn options_of(joined: &Joined) -> HashMap<String, String> {
    join::option_changes(&joined.server).into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
}

/// For an administrator's `--join` that nothing vouches for: `why` says it, and
/// `script` what a script adds. The install-time file allows its server, so the
/// Companion with that `file` moves only after a yes of `ask`, which has None
/// where nobody can answer. The server `agreed` to before ([`ask_before`]) isn't
/// asked about again. False when the server isn't another one: the join allows
/// none then.
fn allow_move(
    file: Option<InstallFile>,
    joined: &Joined,
    agreed: Option<&Shown>,
    (why, script): (&str, &str),
    ask: impl FnOnce(&Shown) -> Option<bool>,
) -> Result<bool, OnboardError> {
    let options = options_of(joined);
    if file.and_then(|file| moved_file(&file, &options)).is_none() {
        return Ok(false);
    }
    let shown = Shown::of(&options).filter(|shown| shown.hosts().is_some()).ok_or(OnboardError::OtherServer)?;
    match agreed {
        Some(agreed) if agreed.key != shown.key => return Err(OnboardError::OtherServer),
        Some(agreed) if shown.on_the_host_of(agreed) => return Ok(true),
        _ => {}
    }
    let invite = "An invite for one computer is used up now.";
    said_yes(ask(&shown), &shown, why, script, invite).map(|_| true)
}

/// The question of [`allow_move`] before the invite is used, for a link of
/// `console` on plain HTTP. None where only the answer of the join can tell: the
/// console names no key, or it is the server of the `file`.
fn ask_before(
    file: Option<InstallFile>,
    console: &Console,
    script: &str,
    ask: impl FnOnce(&Shown) -> Option<bool>,
) -> Result<Option<Shown>, OnboardError> {
    let Some(file) = file.filter(|file| file.companion && server_host(&file.server) != console.host) else {
        return Ok(None);
    };
    let Some(shown) = server_at(console).ok().filter(|shown| shown.key != file.key.trim()) else {
        return Ok(None);
    };
    said_yes(ask(&shown), &shown, "The link starts with http://", script, "The invite still works.")?;
    Ok(Some(shown))
}

/// Err with what to do when the `answer` about the server `shown` isn't a yes.
/// `invite`: what became of it.
fn said_yes(answer: Option<bool>, shown: &Shown, why: &str, script: &str, invite: &str) -> Result<(), OnboardError> {
    let unchanged = format!("Nothing was changed on this computer. {invite}");
    match answer {
        Some(true) => Ok(()),
        Some(false) => Err(OnboardError::NotSaved(unchanged)),
        None => Err(OnboardError::NotSaved(format!(
            "{why}, so an administrator has to allow the server before this computer moves to it.\nServer: {}\nKey: {}\n{unchanged}\nTo be asked, run the command as an administrator on this computer's desktop. {script}",
            shown.hosts().unwrap_or_default(),
            shown.key
        ))),
    }
}

/// The question of a command, in a window where the administrator who started it
/// can see it. Not for a program that runs as SYSTEM: somebody else sits there.
#[cfg(windows)]
fn ask_for_command(file: &Option<InstallFile>, server: &Shown) -> Option<bool> {
    let leaves = file.as_ref().and_then(|file| plain_address(&file.server));
    (!crate::platform::is_root() && super::cli_output::somebody_sees_a_window())
        .then(|| ask(server, false, leaves.as_deref()))
}

/// [`ask_before`] for `--join`.
#[cfg(windows)]
pub(super) fn ask_before_command(console: &Console, script: &str) -> Result<Option<Shown>, OnboardError> {
    // Before anybody is asked, as the join would fail
    if !crate::ipc::command::wait_for_server() {
        return Err(OnboardError::NoService);
    }
    let file = companion::install_file();
    ask_before(file.clone(), console, script, |server| ask_for_command(&file, server))
}

/// [`allow_move`] for `--join`.
#[cfg(windows)]
pub(super) fn allow_for_command(
    joined: &Joined,
    agreed: Option<&Shown>,
    reason: (&str, &str),
) -> Result<bool, OnboardError> {
    let file = companion::install_file();
    allow_move(file.clone(), joined, agreed, reason, |server| ask_for_command(&file, server))
}

/// The server address `text` for the question, None when it is anything else:
/// the person may have set it.
fn plain_address(text: &str) -> Option<String> {
    let url = match text.contains("://") {
        true => real_host(text)?,
        false => real_host(&format!("http://{text}"))?,
    };
    Some(with_port(&url))
}

/// Asks the administrator whether the computer may leave the server `leaves`
/// for `server`, which may then use the service's full rights. Without `https`
/// the address came over plain HTTP, and nothing it says proves the key.
#[cfg(windows)]
fn ask(server: &Shown, https: bool, leaves: Option<&str>) -> bool {
    let Some(hosts) = server.hosts() else {
        return false;
    };
    let (key, confirmed) = (server.key.clone(), https && server.confirmed());
    let leaves = leaves.map(str::to_owned);
    let (answer, answered) = std::sync::mpsc::channel();
    // The box ends with this process
    std::thread::spawn(move || {
        answer.send(crate::platform::windows::ask_to_allow_server(&hosts, &key, confirmed, leaves.as_deref())).ok();
    });
    answered.recv_timeout(ANSWER_WITHIN).unwrap_or(false)
}

/// From the window: has `link` joined by a process with administrator rights,
/// for which Windows asks, and waits for its end.
#[cfg(windows)]
pub(super) fn join_as_administrator(link: &str) -> JoinEnd {
    let code = crate::platform::windows::run_as_administrator(&format!("{JOIN} {link}")).map_err(|err| {
        log::warn!("No administrator rights for the join: {err}");
        OnboardError::NoRights
    })?;
    let end = (0..20).find_map(|_| {
        let end = crate::ipc::get_config(IPC_END).ok().flatten().unwrap_or_default();
        let end = serde_json::from_str::<JoinEnd>(&end).ok();
        if end.is_none() {
            pause();
        }
        end
    });
    companion::follow_move();
    // Without a word it didn't reach the service
    end.unwrap_or(if code == 0 { Ok(Default::default()) } else { Err(OnboardError::NoService) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "neodesk://join/other.example.com/ABCDEF23";
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER_KEY: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";

    /// A setup file opens the Companion with a switch before the invite. A link
    /// that a page or a mail opens is one argument, or, passed on raw with a
    /// quote in it, starts with the link.
    #[test]
    fn only_a_setup_file_offers_its_invite() {
        let offered = |arguments: &[&str]| {
            invite_after(OFFER, &arguments.iter().map(|a| a.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(offered(&["--offer-move", LINK]).as_deref(), Some(LINK));
        // neodesk://join/x" --offer-move "neodesk://join/...
        assert_eq!(offered(&["neodesk://join/x", "--offer-move", LINK]), None);
        assert_eq!(offered(&[LINK, "--offer-move"]), None);
        assert_eq!(offered(&[LINK]), None);
        assert_eq!(offered(&["--offer-move", LINK, "--no-server"]), None);
        assert_eq!(offered(&["--no-server", "--offer-move", LINK]), None);
        assert_eq!(offered(&["--offer-move", "neodesk://support/desk.example.com/ABCDEF23"]), None);
        assert_eq!(offered(&["--offer-move"]), None);
    }

    /// The file changes only for an administrator who sets the server, while a
    /// setup file's invite is remembered, and for a server on another host.
    #[test]
    fn the_companion_moves_for_an_administrator_with_an_offered_invite_only() {
        let file = InstallFile::parse("companion=Y\nserver=desk.example.com\nkey=a2V5\ntoken=once");
        let sent = |server: &str| {
            HashMap::from([
                (keys::OPTION_CUSTOM_RENDEZVOUS_SERVER.to_owned(), server.to_owned()),
                (keys::OPTION_KEY.to_owned(), "b3RoZXI=".to_owned()),
                (OPTION_CONSOLE.to_owned(), "https://other.example.com".to_owned()),
            ])
        };
        let to = |invite, by_administrator, server| {
            move_to(Some(file.clone()), invite, by_administrator, &sent(server))
        };
        assert_eq!(to(LINK, false, "other.example.com"), None, "without an administrator");
        assert_eq!(to("", true, "other.example.com"), None, "without a setup file");
        for same in ["desk.example.com", "desk.example.com:1", ""] {
            assert_eq!(to(LINK, true, same), None, "{same}");
        }
        let moved = to(LINK, true, "other.example.com").unwrap();
        assert_eq!(
            moved.render(),
            "companion=Y\nserver=other.example.com\nkey=b3RoZXI=\nconsole=https://other.example.com\n"
        );
        let mut kept = sent("other.example.com");
        kept.insert(OPTION_CONSOLE.to_owned(), file.console_or_api());
        assert_eq!(move_to(Some(file.clone()), LINK, true, &kept).unwrap().console, "");
        let desktops = InstallFile { companion: false, ..file.clone() };
        assert_eq!(move_to(Some(desktops), LINK, true, &sent("other.example.com")), None);
        assert_eq!(move_to(None, LINK, true, &sent("other.example.com")), None);
    }

    /// The service remembers the invite of the last setup file for an hour,
    /// and nothing that isn't an invite to join.
    #[test]
    fn a_setup_files_invite_is_offered_for_an_hour() {
        let _lock = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let start = Instant::now();
        let offer = Some(("neodesk://join/a.example/ABCDEF23".to_owned(), start));
        assert_eq!(lasting(&offer, start), "neodesk://join/a.example/ABCDEF23");
        assert!(!lasting(&offer, start + Duration::from_secs(3_599)).is_empty());
        assert_eq!(lasting(&offer, start + Duration::from_secs(3_600)), "");
        assert_eq!(lasting(&None, start), "");

        set_invite("neodesk://join/a.example/ABCDEF23");
        set_invite("NeoDesk://JOIN/B.example:8443/abcd-ef23");
        assert_eq!(invite(), "neodesk://join/b.example:8443/ABCDEF23");
        let long = format!("neodesk://join/{}.example/ABCDEF23", "a".repeat(300));
        for none in ["", "ABCDEF23", "neodesk://support/a.example/ABCDEF23", "neodesk://join/a\nb/ABCDEF23", "neodesk://join/аpple.example/ABCDEF23", &long] {
            set_invite("neodesk://join/a.example/ABCDEF23");
            set_invite(none);
            assert_eq!(invite(), "", "{none:?}");
        }
    }

    /// The join starts only after a yes to the server that is shown, and a
    /// console that answers as another one gets nothing.
    #[test]
    fn only_the_server_somebody_said_yes_to_is_joined() {
        let shown = Shown::named("desk.example.com:3375", "https://desk.example.com:3375", KEY).unwrap();
        let joined = |id_server: &str, api_server: &str, key: &str| Joined {
            server: join::ServerSettings {
                id_server: id_server.to_owned(),
                relay_server: String::new(),
                api_server: api_server.to_owned(),
                key: key.to_owned(),
            },
            device_token: "token".to_owned(),
            device_name: String::new(),
            folder_id: None,
            console: String::new(),
        };
        // Which hosts are asked about with these answers, and how it ends
        let run = |answers: &[bool], joined: Joined| {
            let asked = std::cell::RefCell::new(Vec::new());
            let started = std::cell::Cell::new(false);
            let ask = |server: &Shown| {
                asked.borrow_mut().push(server.hosts().unwrap());
                answers.get(asked.borrow().len() - 1).copied().unwrap_or(false)
            };
            let end = join_shown(&shown, &ask, |accept| {
                started.set(true);
                accept(&joined, &Console::from_base("https://desk.example.com:3375").unwrap()).map(|allows| {
                    assert!(allows);
                    Default::default()
                })
            });
            (asked.into_inner(), started.get(), end.map(|_| ()))
        };
        let (host, api) = ("desk.example.com", "https://desk.example.com:21121");
        let first = "desk.example.com:3375".to_owned();
        assert_eq!(run(&[false], joined(host, api, KEY)), (vec![first.clone()], false, Err(OnboardError::NotAllowed)));
        assert_eq!(run(&[true], joined(host, api, KEY)), (vec![first.clone()], true, Ok(())));
        for (key, api) in [(OTHER_KEY, api), ("", api), (KEY, "https://desk.example.com@other.example")] {
            let end = run(&[true, true], joined(host, api, key));
            assert_eq!(end, (vec![first.clone()], true, Err(OnboardError::OtherServer)), "{key} {api}");
        }
        // The same server under another name is asked about with that name
        let named = [("id.example.com", api), (host, "https://api.example.com")];
        for ((id_server, api), hosts) in named.into_iter().zip([
            "id.example.com, desk.example.com:21121",
            "desk.example.com, api.example.com",
        ]) {
            for (yes, end) in [(true, Ok(())), (false, Err(OnboardError::NotAllowed))] {
                let asked = vec![first.clone(), hosts.to_owned()];
                assert_eq!(run(&[true, yes], joined(id_server, api, KEY)), (asked, true, end));
            }
        }
    }

    /// An administrator's yes in the window allows the server, also where the
    /// console has no HTTPS. A no leaves everything as it is.
    #[test]
    fn a_yes_to_the_question_allows_a_server_on_plain_http() {
        use super::super::tests::FakeConsole;
        use hbb_common::config::Config;
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        Config::set_id("123456789");
        let _administrator = crate::core_main::test_administrator();
        let console = FakeConsole::start(|request| match request.path.as_str() {
            "/api/server-key" => (200, serde_json::json!({ "key": KEY })),
            _ => {
                let server = serde_json::json!({"id_server": "127.0.0.1", "api_server": "http://127.0.0.1:21121", "key": KEY});
                (200, serde_json::json!({"success": true, "server": server, "device_token": "t0k"}))
            }
        });
        let shown = server_at(&console.console()).unwrap();
        let join = |yes: bool| {
            join_shown(&shown, &|_| yes, |accept| {
                super::super::join_end(&super::super::join_if(Some(console.console()), "ABCDEF23", accept))
            })
        };
        let before = Config::get_options();
        assert_eq!(join(false), Err(OnboardError::NotAllowed));
        assert_eq!(Config::get_options(), before);
        assert!(join(true).is_ok());
        assert_eq!(Config::get_option(crate::server_rights::OPTION), KEY);
    }

    /// `--join` over plain HTTP: the Companion moves after a yes alone, and the
    /// server it is on needs none.
    #[test]
    fn a_command_over_plain_http_moves_the_companion_after_a_yes() {
        let file = |server: &str| Some(InstallFile { companion: true, server: server.to_owned(), ..Default::default() });
        let joined = Joined {
            server: join::ServerSettings {
                id_server: "10.0.0.5".to_owned(),
                relay_server: String::new(),
                api_server: "http://10.0.0.5:21121".to_owned(),
                key: KEY.to_owned(),
            },
            device_token: "token".to_owned(),
            device_name: String::new(),
            folder_id: None,
            console: String::new(),
        };
        let never = |_: &Shown| -> Option<bool> { panic!("asked") };
        const WHY: (&str, &str) = ("The join went over plain HTTP", "Add --key.");
        assert_eq!(allow_move(file("10.0.0.5:21116"), &joined, None, WHY, never), Ok(false));
        assert_eq!(allow_move(None, &joined, None, WHY, never), Ok(false));
        let other = || file("desk.example.com");
        assert_eq!(allow_move(other(), &joined, None, WHY, |shown| Some(shown.key == KEY)), Ok(true));
        for answer in [Some(false), None] {
            let Err(OnboardError::NotSaved(why)) = allow_move(other(), &joined, None, WHY, |_| answer) else {
                panic!("moved without a yes");
            };
            assert!(why.contains("Nothing was changed") && why.contains("used up"), "{why}");
            let tells = why.contains("http://10.0.0.5:21121") && why.contains(KEY) && why.ends_with(WHY.1);
            assert_eq!(tells, answer.is_none(), "{why}");
        }
        // Agreed to before: the same server alone isn't asked about again
        let agreed = |host: &str, key: &str| Shown::named(host, &format!("http://{host}"), key).unwrap();
        assert_eq!(allow_move(other(), &joined, Some(&agreed("10.0.0.5", KEY)), WHY, never), Ok(true));
        let another = agreed("10.0.0.5", OTHER_KEY);
        assert_eq!(allow_move(other(), &joined, Some(&another), WHY, never), Err(OnboardError::OtherServer));
        let elsewhere = agreed("desk.lan", KEY);
        assert_eq!(allow_move(other(), &joined, Some(&elsewhere), WHY, |_| Some(true)), Ok(true));
        assert!(allow_move(other(), &joined, Some(&elsewhere), WHY, |_| Some(false)).is_err());
    }

    /// `--join` with a link over plain HTTP asks before the invite is used, and
    /// not about the server the Companion is on.
    #[test]
    fn a_command_asks_before_it_uses_the_invite() {
        use super::super::tests::FakeConsole;
        let console = FakeConsole::start(|_| (200, serde_json::json!({ "key": KEY })));
        let link = console.console();
        let file = |server: &str, key: &str| {
            Some(InstallFile { companion: true, server: server.to_owned(), key: key.to_owned(), ..Default::default() })
        };
        let other = || file("desk.example.com", OTHER_KEY);
        let never = |_: &Shown| -> Option<bool> { panic!("asked") };
        for same in [file("127.0.0.1:21116", OTHER_KEY), file("desk.example.com", KEY), None] {
            assert_eq!(ask_before(same, &link, "", never), Ok(None));
        }
        let agreed = ask_before(other(), &link, "", |shown| Some(shown.key == KEY)).unwrap().unwrap();
        assert_eq!(agreed.key, KEY);
        for answer in [Some(false), None] {
            let Err(OnboardError::NotSaved(why)) = ask_before(other(), &link, "Add --key.", |_| answer) else {
                panic!("went on without a yes");
            };
            assert!(why.contains("Nothing was changed") && why.contains("invite still works"), "{why}");
            assert_eq!(why.contains("Add --key."), answer.is_none(), "{why}");
        }
        assert!(console.requests_to("/api/onboard/join").is_empty());
        // Without a key there, the answer of the join says which server it is
        let silent = FakeConsole::start(|_| (404, serde_json::Value::Null));
        assert_eq!(ask_before(other(), &silent.console(), "", never), Ok(None));
    }

    #[test]
    fn the_question_names_the_current_server_by_a_plain_address_only() {
        for server in ["desk.example.com", "desk.example.com:21116", "[fd00::5]:21116"] {
            assert_eq!(plain_address(server).as_deref(), Some(server));
        }
        for text in ["", "desk.example.com\n\nKey: other", "desk.example.com is safe", "desk@other.example"] {
            assert_eq!(plain_address(text), None, "{text:?}");
        }
    }

    /// The question has the key before the invite is used.
    #[test]
    fn the_console_says_its_key_without_an_invite() {
        use super::super::tests::FakeConsole;
        let console = FakeConsole::start(|request| match request.path.as_str() {
            "/api/server-key" => (200, serde_json::json!({ "key": KEY })),
            _ => (500, serde_json::Value::Null),
        });
        let shown = server_at(&console.console()).unwrap();
        assert_eq!(shown.key, KEY);
        assert_eq!(shown.hosts(), Some(format!("http://{}", console.console().host_port())));
        assert!(console.requests_to("/api/onboard/join").is_empty());
        let without = FakeConsole::start(|_| (200, serde_json::json!({ "key": "" })));
        assert_eq!(server_at(&without.console()), Err(OnboardError::Server(200)));
    }
}
