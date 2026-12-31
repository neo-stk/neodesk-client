//! How a settings command of an administrator (`--option`, `--config`,
//! `--password`, `--set-id`, `--set-unlock-pin`, `--deploy`,
//! `--clear-unattended-access`, `--allow-server`) reaches what runs, so it reports success only
//! for a change the running service has (neodeskapp/neodesk#1251).
//!
//! On Linux and macOS the root service keeps the settings, and the server
//! process of the signed-in person works with a copy it got from there. The
//! service reads the file only at its start, so a change goes to the service
//! first and then to the server process. A server process that starts
//! meanwhile takes its copy from the service, with the change in it. NeoDesk
//! Headless has one root server process, which keeps the settings itself. On
//! Windows the server process of the service does.
//!
//! The file is written only when nothing runs that keeps the settings.
//! What runs but doesn't answer yet, as in the first seconds after a
//! restart, is asked again for [`PATIENCE`].

use super::*;
use hbb_common::tokio::time::{sleep, Duration, Instant};

/// How long a command waits for a service or server process that starts.
const PATIENCE: Duration = Duration::from_secs(15);
const PAUSE: Duration = Duration::from_millis(200);

/// A change a command makes.
pub enum Change {
    /// Options by name; an empty value clears one.
    Options(Vec<(String, String)>),
    /// The options of a join ([`has_server`]), and whether it allows the
    /// server: its answer came over HTTPS, or the administrator was asked.
    Join(Vec<(String, String)>, bool),
    Password(String),
    Id(String),
    UnlockPin(String),
    /// The server's unattended access decision (onboard/unattended_off.rs).
    ClearUnattended,
    /// The server an administrator was shown may use full rights
    /// (server_rights::Shown).
    AllowServer(String),
    /// Take an administrator's word for the server back, so it no longer uses
    /// the service's full rights (server_rights::withdraw, --leave-server).
    WithdrawServer,
}

/// Who has the change now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// Everything that runs.
    Running,
    /// Only the file: nothing runs.
    File,
}

/// Where a change goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Way {
    service: bool,
    server: bool,
    file: bool,
}

/// The choice, by what runs. `service_keeps`: a root service with a socket of
/// its own keeps the settings (Linux and macOS, not NeoDesk Headless).
fn way(service_keeps: bool, service_runs: bool, server_runs: bool) -> Way {
    let service = service_keeps && service_runs;
    Way {
        service,
        server: server_runs,
        file: !service && !server_runs,
    }
}

/// Hands `change` to what runs, or writes it to the file. Err says why the
/// running service or server process doesn't have it.
#[tokio::main(flavor = "current_thread")]
pub async fn hand_over(change: Change) -> ResultType<Taken> {
    // A test changes its own settings, not those of a NeoDesk that runs here
    #[cfg(test)]
    return write(&change).map(|_| Taken::File);
    #[cfg(not(test))]
    hand_over_async(&change).await
}

pub(crate) async fn hand_over_async(change: &Change) -> ResultType<Taken> {
    let until = Instant::now() + PATIENCE;
    if service_keeps() && service_runs() {
        give(change, Receiver::Service, until).await?;
    }
    // Asked only now: a server process from before has the old copy
    let way = way(service_keeps(), service_runs(), server_runs());
    if way.server {
        give(change, Receiver::Server, until).await?;
    }
    if !way.file {
        return Ok(Taken::Running);
    }
    #[cfg(windows)]
    if !crate::platform::is_root() {
        // The service keeps its settings in a folder of its own, and this
        // process would write them to the administrator's profile
        bail!("The NeoDesk service doesn't run. Start it and try again.");
    }
    write(change)?;
    // A service that started while the file was written may have read it before
    if service_runs() {
        give(
            change,
            if service_keeps() { Receiver::Service } else { Receiver::Server },
            until,
        )
        .await?;
        return Ok(Taken::Running);
    }
    Ok(Taken::File)
}

/// The options as what keeps them has them, None when nothing runs. After a
/// join the service may just start again.
#[tokio::main(flavor = "current_thread")]
pub async fn options() -> Option<HashMap<String, String>> {
    let until = Instant::now() + PATIENCE;
    while service_runs() || server_runs() {
        let conn = if service_keeps() && service_runs() {
            connect_service(1000).await
        } else {
            connect(1000, "").await
        };
        if let Ok(mut conn) = conn {
            if let Ok(options) = ask_options(&mut conn).await {
                return Some(options);
            }
        }
        if Instant::now() >= until {
            break;
        }
        sleep(PAUSE).await;
    }
    None
}

/// Asks the root service whether the server is still allowed, by its own
/// `nd-allowed-server` note — not this process's, which `--leave-server`
/// must not read (onboard/mod.rs). `None` when the service cannot be reached
/// within [`PATIENCE`], so silence is never taken for "no longer allowed".
/// The root service answers with nobody signed in too, unlike the person's
/// server process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub async fn server_still_allowed() -> Option<bool> {
    let until = Instant::now() + PATIENCE;
    loop {
        if let Ok(mut conn) = connect_service(1000).await {
            if let Ok(options) = ask_options(&mut conn).await {
                return Some(crate::server_rights::allowed_by_options(&options));
            }
        }
        if Instant::now() >= until {
            return None;
        }
        sleep(PAUSE).await;
    }
}

/// Whether the server process answers. On Windows it waits for the one of a
/// running service. There only it can say the service's ID and settings: a
/// command that asks before it listens would take the administrator's own
/// profile for them.
#[tokio::main(flavor = "current_thread")]
pub async fn wait_for_server() -> bool {
    let until = Instant::now() + PATIENCE;
    loop {
        if connect(1000, "").await.is_ok() {
            return true;
        }
        if !cfg!(windows) || !service_runs() || Instant::now() >= until {
            return false;
        }
        sleep(PAUSE).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Receiver {
    Service,
    Server,
}

/// A receiver that answered and doesn't take the change: asking again
/// doesn't help.
#[derive(Debug)]
struct Kept(String);

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Kept {}

/// Gives `change` to `receiver`, again until it answers. A server process
/// that ended meanwhile needs nothing more: the next one starts with the
/// change, from the service or the file.
async fn give(change: &Change, receiver: Receiver, until: Instant) -> ResultType<()> {
    loop {
        let tried = async {
            let mut conn = match receiver {
                Receiver::Service => connect_service(1000).await?,
                Receiver::Server => connect(1000, "").await?,
            };
            tell(&mut conn, change).await
        }
        .await;
        let err = match tried {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        if err.is::<Kept>() {
            return Err(err);
        }
        let gone = match receiver {
            Receiver::Service => !service_runs(),
            Receiver::Server => !server_runs(),
        };
        if gone && receiver == Receiver::Server && service_keeps() && service_runs() {
            return Ok(());
        }
        if Instant::now() >= until {
            log::error!("A settings command did not reach the {receiver:?}: {err}");
            match receiver {
                Receiver::Service => bail!("The NeoDesk service didn't take the change. Restart it and try again."),
                Receiver::Server => bail!("The running NeoDesk didn't take the change. Restart the NeoDesk service and try again."),
            }
        }
        sleep(PAUSE).await;
    }
}

/// Sends `change` and makes sure the other side has it.
async fn tell<T>(conn: &mut ConnectionTmpl<T>, change: &Change) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    match change {
        Change::Options(changes) | Change::Join(changes, _) => {
            let current = ask_options(conn).await?;
            let options = with(change, changes, &current);
            conn.send(&Data::Options(Some(options))).await?;
            match conn.next_timeout(3000).await? {
                Some(Data::Options(None)) => {}
                _ => bail!("no answer to the options"),
            }
            has_change(&ask_options(conn).await?, change, changes)
        }
        Change::Password(password) => {
            conn.send_config("permanent-password", password.clone()).await?;
            match conn.next_timeout(3000).await? {
                Some(Data::Config((_, Some(taken)))) if taken == "Y" => Ok(()),
                Some(Data::Config(_)) => Err(Kept("The service didn't take the new password.".to_owned()).into()),
                _ => bail!("no answer to the password"),
            }
        }
        Change::Id(id) => {
            conn.send_config("id", id.clone()).await?;
            if ask_id(conn).await? == *id {
                Ok(())
            } else {
                Err(Kept("The service didn't take the new ID.".to_owned()).into())
            }
        }
        Change::UnlockPin(pin) => {
            conn.send_config("unlock-pin", pin.clone()).await?;
            // The PIN has no answer; one to the next question means it was read
            ask_id(conn).await.map(|_| ())
        }
        Change::AllowServer(shown) => {
            conn.send_config(crate::server_rights::OPTION, shown.clone()).await?;
            match conn.next_timeout(3000).await? {
                Some(Data::Config((_, Some(taken)))) if taken == "Y" => Ok(()),
                Some(Data::Config(_)) => Err(Kept("The service has another server by now. Run the command again.".to_owned()).into()),
                _ => bail!("no answer to the allowed server"),
            }
        }
        Change::WithdrawServer => {
            // The OPEN value tells the service to withdraw the word, not allow
            // a server (ipc.rs handler); no real server's key is "none".
            conn.send_config(crate::server_rights::OPTION, crate::server_rights::OPEN.to_owned()).await?;
            match conn.next_timeout(3000).await? {
                Some(Data::Config((_, Some(taken)))) if taken == "Y" => Ok(()),
                Some(Data::Config(_)) => Err(Kept("The service did not take the server's rights back.".to_owned()).into()),
                _ => bail!("no answer to the withdrawn server"),
            }
        }
        Change::ClearUnattended => {
            conn.send(&Data::NdUnattendedClear(None)).await?;
            match conn.next_timeout(15_000).await? {
                Some(Data::NdUnattendedClear(Some(answer))) if answer != "refused" => Ok(()),
                Some(Data::NdUnattendedClear(_)) => Err(Kept("The service refused it.".to_owned()).into()),
                _ => bail!("no answer to the clear"),
            }
        }
    }
}

async fn ask_options<T>(conn: &mut ConnectionTmpl<T>) -> ResultType<HashMap<String, String>>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    conn.send(&Data::Options(None)).await?;
    match conn.next_timeout(3000).await? {
        Some(Data::Options(Some(options))) => Ok(options),
        _ => bail!("no answer to the options"),
    }
}

async fn ask_id<T>(conn: &mut ConnectionTmpl<T>) -> ResultType<String>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    conn.send(&Data::Config(("id".to_owned(), None))).await?;
    match conn.next_timeout(3000).await? {
        Some(Data::Config((_, Some(id)))) => Ok(id),
        _ => bail!("no answer to the ID"),
    }
}

fn put(options: &mut HashMap<String, String>, changes: &[(String, String)]) {
    for (name, value) in changes {
        if value.is_empty() {
            options.remove(name);
        } else {
            options.insert(name.clone(), value.clone());
        }
    }
}

/// `current` with the `changes` of `change`, and the administrator's word for
/// the server when they set one (server_rights::say_set).
fn with(
    change: &Change,
    changes: &[(String, String)],
    current: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut options = current.clone();
    // Only what this command says about the server counts
    crate::server_rights::take_set_key(&mut options);
    put(&mut options, changes);
    if changes.iter().any(|(name, _)| name == config::keys::OPTION_KEY) {
        let vouched = !matches!(change, Change::Join(_, false));
        crate::server_rights::say_set(&mut options, current, vouched);
        let by = crate::server_rights_audit::By::this_command().to_text();
        options.insert(crate::server_rights::SET_BY.to_owned(), by);
    }
    options
}

/// Whether `options` have `changes`: the service keeps what the server or
/// this build sets. A cleared option may show its default.
fn has(options: &HashMap<String, String>, changes: &[(String, String)]) -> ResultType<()> {
    for (name, value) in changes {
        let now = options.get(name).map_or("", String::as_str);
        let default = config::DEFAULT_SETTINGS.read().unwrap().get(name).cloned().unwrap_or_default();
        if now != value && !(value.is_empty() && now == default) {
            let why = crate::onboard::companion::fixed_by_joining(name)
                .unwrap_or_else(|| format!("NeoDesk doesn't let {name} be changed here. It stays \"{now}\"."));
            return Err(Kept(why).into());
        }
    }
    Ok(())
}

/// Whether `options` have the server of a join, by its ID server and key. A
/// fixed API or console address of the same server may be written differently.
pub(crate) fn has_server(options: &HashMap<String, String>, changes: &[(String, String)]) -> ResultType<()> {
    use crate::onboard::join_rights::server_host;
    let others: Vec<_> = changes
        .iter()
        .filter(|(name, value)| {
            let now = options.get(name).map_or("", String::as_str);
            match name.as_str() {
                config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER => server_host(now) != server_host(value),
                config::keys::OPTION_KEY => now.trim() != value.trim(),
                _ => false,
            }
        })
        .cloned()
        .collect();
    has(options, &others)
}

fn has_change(options: &HashMap<String, String>, change: &Change, changes: &[(String, String)]) -> ResultType<()> {
    match change {
        Change::Join(..) => has_server(options, changes),
        _ => has(options, changes),
    }
}

/// Writes `change` to the settings file the service reads at its start. Only
/// root and LocalSystem have that one as their own.
pub(crate) fn write(change: &Change) -> ResultType<()> {
    super::note_held_secrets();
    let taken = match change {
        Change::Options(changes) | Change::Join(changes, _) => {
            // As the service does at its start, while the server is still the one from before
            crate::server_rights::settle_before_join();
            take_options(with(change, changes, &Config::get_options()));
            return has_change(&Config::get_options(), change, changes);
        }
        Change::Password(password) => Config::set_permanent_password(password),
        Change::Id(id) => {
            Config::set_key_confirmed(false);
            Config::set_id(id);
            true
        }
        Change::UnlockPin(pin) => {
            Config::set_unlock_pin(pin);
            true
        }
        Change::ClearUnattended => {
            crate::onboard::clear_unattended_access();
            true
        }
        Change::AllowServer(shown) => crate::server_rights::allow(shown),
        Change::WithdrawServer => {
            crate::server_rights::withdraw();
            true
        }
    };
    if !taken {
        bail!("The settings file didn't take the change.");
    }
    Ok(())
}

/// Takes options another process sent, without what only the server's
/// strategy or the service itself sets.
fn take_options(mut options: HashMap<String, String>) {
    let current = Config::get_options();
    crate::hbbs_http::sync::keep_server_managed(&mut options, &current);
    let set_key = crate::server_rights::take_set_key(&mut options);
    keep_service_owned(&mut options, &current);
    // Only root and administrators get here
    let allowed = crate::server_rights::allow_set(&mut options, set_key);
    Config::set_options_from_other_process(options);
    if allowed {
        crate::server_rights::note_allowed();
    }
}

/// Whether `data` is part of a settings command. The root service answers
/// these to root alone; the server process it started and everyone else have
/// only the config sync there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn is_command(data: &Data, peer_uid: Option<u32>) -> bool {
    peer_uid == Some(0)
        && match data {
            Data::Options(_) | Data::NdUnattendedClear(None) => true,
            Data::Config((name, None)) => name == "id",
            Data::Config((name, Some(_))) => {
                matches!(name.as_str(), "id" | "permanent-password" | "unlock-pin")
                    || name == crate::server_rights::OPTION
            }
            _ => false,
        }
}

/// The root service's side of [`tell`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) async fn serve(data: Data, stream: &mut Connection, peer: &Peer) {
    if let Data::Options(Some(options)) = data {
        let _chk = CheckIfRestart::new();
        take_options(options);
        allow_err!(stream.send(&Data::Options(None)).await);
    } else {
        // The root service's command channel, not the main IPC channel.
        handle(data, stream, peer, false).await;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn service_keeps() -> bool {
    !crate::headless::ENABLED
}

#[cfg(windows)]
fn service_keeps() -> bool {
    false
}

#[cfg(windows)]
fn service_runs() -> bool {
    crate::platform::windows::is_self_service_running()
}

/// The service starts its server process, so one is there or comes.
#[cfg(windows)]
pub(crate) fn server_runs() -> bool {
    service_runs()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn service_runs() -> bool {
    runs(|exe, arg, own| {
        // The daemon of the macOS app is a program of its own next to it
        let daemon = cfg!(target_os = "macos")
            && super::is_same_installed_program(exe, &own.with_file_name("service"));
        daemon || (exe == own && arg == Some("--service"))
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn server_runs() -> bool {
    runs(|exe, arg, own| {
        // Asked by the daemon of the macOS app, which is a program of its own next to it
        let app = || own.with_file_name(crate::get_app_name());
        arg == Some("--server")
            && (super::is_same_installed_program(exe, own)
                || cfg!(target_os = "macos") && super::is_same_installed_program(exe, &app()))
    })
}

/// Whether a process other than this one is what `is_it` looks for, by its
/// program, its first argument and this process's program.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn runs(is_it: impl Fn(&std::path::Path, Option<&str>, &std::path::Path) -> bool) -> bool {
    let Some(own) = std::env::current_exe().ok().and_then(|exe| std::fs::canonicalize(exe).ok()) else {
        return false;
    };
    let mut sys = hbb_common::sysinfo::System::new();
    sys.refresh_processes();
    let me = hbb_common::sysinfo::Pid::from_u32(std::process::id());
    let found = sys.processes().values().any(|process| {
        process.pid() != me
            && is_it(
                &std::fs::canonicalize(process.exe()).unwrap_or_default(),
                process.cmd().get(1).map(String::as_str),
                &own,
            )
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        server_rights::{OPEN, OPTION, SET_BY, SET_KEY},
        server_rights_audit::take_test_asked,
    };

    #[test]
    fn a_command_writes_the_file_only_when_nothing_runs_that_keeps_the_settings() {
        let to = |service, server, file| Way { service, server, file };
        // Linux and macOS: the service first, also with nobody signed in
        assert_eq!(way(true, true, false), to(true, false, false));
        assert_eq!(way(true, true, true), to(true, true, false));
        assert_eq!(way(true, false, false), to(false, false, true));
        assert_eq!(way(true, false, true), to(false, true, false));
        // NeoDesk Headless and Windows: the server process keeps them
        assert_eq!(way(false, true, true), to(false, true, false));
        assert_eq!(way(false, true, false), to(false, false, true));

        // An option the service keeps as it is counts as not taken
        let now: HashMap<String, String> = [("a".to_owned(), "server's".to_owned())].into();
        let change = |value: &str| vec![("a".to_owned(), value.to_owned())];
        assert!(has(&now, &change("mine")).unwrap_err().is::<Kept>());
        assert!(has(&now, &change("server's")).is_ok());
        assert!(has(&HashMap::new(), &change("")).is_ok());
    }

    /// An installed Companion has its server fixed, with an API address that
    /// can differ from the one a join of the same server brings.
    #[test]
    fn a_join_is_saved_when_the_computer_has_its_server() {
        let options = |id: &str, key: &str, api: &str| {
            [("custom-rendezvous-server", id), ("key", key), ("api-server", api)]
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
        };
        let now: HashMap<String, String> =
            options("desk.example.com", "KEY", "https://desk.example.com").into();
        let saved = |id: &str, key: &str| {
            has_server(&now, &options(id, key, "https://desk.example.com:21121")).is_ok()
        };
        assert!(saved("desk.example.com:21116", "KEY"));
        assert!(!saved("other.example.com", "KEY"));
        assert!(!saved("desk.example.com", "OTHER"));
    }

    /// The way into the root service stays closed to everyone but root,
    /// the person's server process included.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_root_service_takes_a_command_from_root_alone() {
        let options = Data::Options(Some(HashMap::new()));
        assert!(is_command(&options, Some(0)));
        assert!(!is_command(&options, Some(1000)));
        assert!(!is_command(&options, None));
        // Nothing else of the main socket opens there, not even to root
        assert!(!is_command(&Data::Close, Some(0)));
        assert!(!is_command(&Data::Config(("temporary-password".to_owned(), None)), Some(0)));
    }

    /// Only an administrator's word for the server counts and is reported, and
    /// what carries it ([`SET_KEY`], [`SET_BY`]) is never stored: not from a
    /// process without rights, whether the settings are locked or it knows the
    /// unlock PIN, and not when the key is missing or another one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn only_an_administrator_allows_the_server_and_nothing_of_it_is_stored() {
        use crate::ipc::device_key_tests::{ask, lock, start_test_listener, ConfigFilesGuard};
        const KEY: &str = "the server of 1512";
        const ADMINISTRATOR: &str = "_set_by_main";
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let request = |data: &Data| serde_json::to_vec(data).unwrap();
        let set = |name: &str, value: &str| Config::set_option(name.to_owned(), value.to_owned());
        set(OPTION, OPEN);
        start_test_listener(ipc_lock::TEST_LOCKED_POSTFIX);
        start_test_listener(ADMINISTRATOR);
        Config::set_unlock_pin("2468");
        for (postfix, pin, set_key, allows) in [
            (ipc_lock::TEST_LOCKED_POSTFIX, false, Some(KEY), false),
            (ipc_lock::TEST_LOCKED_POSTFIX, true, Some(KEY), false),
            (ADMINISTRATOR, false, None, false),
            (ADMINISTRATOR, false, Some("another"), false),
            (ADMINISTRATOR, false, Some(KEY), true),
        ] {
            let case = format!("{postfix}, PIN {pin}, {set_key:?}");
            ipc_lock::forget_unlocked();
            set("key", "");
            set(OPTION, OPEN);
            take_test_asked(KEY);
            let mut options = Config::get_options();
            options.extend(
                [("custom-rendezvous-server", "desk.example"), ("key", KEY), (SET_BY, r#"{"way":"command_line"}"#)]
                    .into_iter()
                    .chain(set_key.map(|key| (SET_KEY, key)))
                    .map(|(name, value)| (name.to_owned(), value.to_owned())),
            );
            let mut config2 = Config2::get();
            config2.options.extend(options.clone());
            let mut requests = vec![
                request(&Data::Options(Some(options))),
                request(&Data::SyncConfig(Some(Box::new((Config::get(), config2))))),
            ];
            if pin {
                requests.insert(0, request(&Data::SettingsLock(SettingsLock::Pin("2468".to_owned()))));
            }
            ask(postfix, &requests).expect("the test IPC server answers");
            // Who sets the first server needs no rights
            assert_eq!(Config::get_option("key"), KEY, "{case}");
            assert_eq!(Config::get_option(OPTION), if allows { KEY } else { OPEN }, "{case}");
            assert_eq!(take_test_asked(KEY), if allows { vec![13] } else { vec![] }, "{case}");
            for name in [SET_KEY, SET_BY] {
                assert_eq!(Config::get_option_from_disk(name), "", "{case}: {name}");
            }
        }
        ipc_lock::forget_unlocked();
        Config::set_unlock_pin("");
    }

    /// Settings that come as a whole file, such as a profile's, can have them.
    /// They are gone before the service takes anything, and another command of
    /// an administrator says nothing about the server.
    #[test]
    fn a_word_for_the_server_in_the_settings_counts_for_nothing() {
        const KEY: &str = "the server of a profile";
        let _lock = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let set = |name: &str, value: &str| Config::set_option(name.to_owned(), value.to_owned());
        let left = || {
            for (name, value) in [("key", KEY), (OPTION, OPEN), (SET_KEY, KEY), (SET_BY, "{}")] {
                set(name, value);
            }
        };
        let gone = || [SET_KEY, SET_BY].map(Config::get_option_from_disk).iter().all(String::is_empty);
        left();
        take_test_asked(KEY);
        write(&Change::Options(vec![("enable-audio".to_owned(), "N".to_owned())])).unwrap();
        assert_eq!(Config::get_option(OPTION), OPEN);
        assert!(take_test_asked(KEY).is_empty());
        assert!(gone());
        left();
        crate::server_rights::settle_before_ipc(crate::POSTFIX_SERVICE);
        assert!(gone(), "after the start of the service");
        left();
        crate::server_rights::note_import(false, true);
        assert!(gone(), "after an import");
    }
}
