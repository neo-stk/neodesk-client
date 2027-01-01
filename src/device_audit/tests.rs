use super::*;
use hbb_common::audit::{PasswordChange, Peer, Route, SessionKind, Start, Via};

fn s() -> Settings {
    Settings {
        key: key_id(b"k"),
        password: hex::encode(&hmac_sha256(b"k", b"stored")),
        approve_mode: Some(ApproveMode::Password),
        verification_method: Some(VerificationMethod::PermanentPassword),
        rendezvous: parsed_server("desk.example.com"),
        relay: String::new(),
        api: String::new(),
        audit_file_names: false,
    }
}

fn session(id: &str) -> Session {
    Session {
        id: id.into(),
        reference: String::new(),
        kind: Some(SessionKind::Remote),
        peer: Peer::default(),
        via: Via {
            route: Route::Direct,
            rendezvous: String::new(),
            relay: String::new(),
        },
    }
}

#[test]
fn each_process_writes_or_forwards_where_it_may() {
    assert_eq!(mode_for("windows", true, true), Mode::Write);
    // A client that isn't installed has nobody to write for it
    assert_eq!(mode_for("windows", false, false), Mode::Off);
    assert_eq!(mode_for("windows", false, true), Mode::Off);
    assert_eq!(mode_for("linux", true, true), Mode::Write);
    assert_eq!(mode_for("linux", false, true), Mode::Forward);
    assert_eq!(mode_for("macos", false, true), Mode::Forward);
    assert_eq!(mode_for("linux", false, false), Mode::Off);
    // An uninstalled client writes nothing, also as root or elevated
    assert_eq!(mode_for("windows", true, false), Mode::Off);
    assert_eq!(mode_for("linux", true, false), Mode::Off);
    assert_eq!(mode_for("macos", true, false), Mode::Off);
}

#[test]
fn the_settings_watcher_runs_where_the_settings_change() {
    assert!(watcher_here("linux", false, true, true));
    assert!(watcher_here("macos", false, true, true));
    assert!(!watcher_here("linux", false, false, true));
    assert!(watcher_here("linux", true, false, true));
    assert!(!watcher_here("linux", true, true, true));
    assert!(watcher_here("windows", false, false, true));
    assert!(!watcher_here("windows", false, true, true));
    assert!(!watcher_here("windows", false, false, false));
}

#[test]
fn the_service_reads_the_switch_from_disk_where_its_copy_is_stale() {
    assert!(reads_settings_from_disk(true, false, true));
    assert!(reads_settings_from_disk(false, true, true));
    assert!(!reads_settings_from_disk(false, false, true), "the root service is synced");
    assert!(!reads_settings_from_disk(true, false, false), "the server process is live");
}

#[test]
fn the_product_follows_headless_companion_and_incoming_only() {
    assert_eq!(product_of(true, false, false), Product::Headless);
    assert_eq!(product_of(false, true, true), Product::Companion);
    assert_eq!(product_of(false, true, false), Product::Support);
    assert_eq!(product_of(false, false, false), Product::Desktop);
}

#[test]
fn the_watcher_nudges_the_writer_and_leaves_the_state_alone_while_off() {
    // First look at an already enabled process: nudge and compare with
    // the folder's state (changes made while the service was stopped)
    assert_eq!(watch_step(None, true), (true, Some(true)));
    // First look while off: nudge (the writer may owe an "off" line), no
    // state touched
    assert_eq!(watch_step(None, false), (true, None));
    // Switched on: nudge, and a new baseline, so nothing changed while off
    // is written
    assert_eq!(watch_step(Some(false), true), (true, Some(false)));
    assert_eq!(watch_step(Some(true), true), (false, Some(true)));
    assert_eq!(watch_step(Some(true), false), (true, None));
    assert_eq!(watch_step(Some(false), false), (false, None));
}

#[test]
fn the_password_digest_is_keyed_and_tells_changes_apart() {
    // RFC 4231, test case 2
    assert_eq!(
        hex::encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    let a = hex::encode(&hmac_sha256(b"key one", b"stored"));
    assert_ne!(a, hex::encode(&hmac_sha256(b"key two", b"stored")), "another key, another digest");
    assert!(!a.contains("stored"));
    let mut new = s();
    new.password = hex::encode(&hmac_sha256(b"k", b"other"));
    assert_eq!(
        diff(&s(), &new),
        vec![DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Changed))]
    );
    new.password = String::new();
    assert_eq!(
        diff(&s(), &new),
        vec![DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Removed))]
    );
}

#[test]
fn a_new_digest_key_is_a_new_baseline_not_a_change() {
    let mut new = s();
    new.key = key_id(b"another key");
    new.password = hex::encode(&hmac_sha256(b"another key", b"stored"));
    assert!(diff(&s(), &new).is_empty(), "the same password under another key");
    assert_ne!(key_id(b"k"), key_id(b"another key"));
}

#[test]
fn settings_are_kept_and_written_as_parsed_values() {
    assert_eq!(parsed_server("https://bob:pw@desk.example.com/x?token=t"), "(unparsed)");
    assert_eq!(parsed_server("https://desk.example.com/"), "https://desk.example.com");
    assert_eq!(parsed_server("desk.example.com:21116"), "desk.example.com:21116");
    assert_eq!(parsed_server("bob:pw@desk.example.com"), "(unparsed)");
    assert_eq!(parsed_server(""), "");
    let mut new = s();
    new.api = parsed_server("https://other.example.net");
    new.approve_mode = ApproveMode::parse("something new");
    let events = diff(&s(), &new);
    assert_eq!(
        events,
        vec![
            DeviceEvent::UnattendedChanged(AccessChange::ApproveMode {
                old: Some(ApproveMode::Password),
                new: None
            }),
            DeviceEvent::ServerChanged {
                setting: ServerSetting::ApiServer,
                old: String::new(),
                new: "https://other.example.net".into()
            },
        ]
    );
    // The state holds no raw configuration
    let text = hbb_common::serde_json::to_string(&new).unwrap();
    assert!(!text.contains("pw") && !text.contains("stored"));
}

#[test]
fn the_audit_switch_is_the_writers_and_not_in_the_diff() {
    let mut new = s();
    new.audit_file_names = true;
    assert_eq!(
        diff(&s(), &new),
        vec![DeviceEvent::AuditChanged {
            setting: AuditSetting::AuditFileNames,
            on: true
        }]
    );
    assert!(diff(&s(), &s()).is_empty());
}

#[test]
fn the_root_service_takes_only_session_events() {
    let refused = Record::now(DeviceEvent::SessionRefused {
        session: session("1"),
        reason: Refusal::WrongPassword,
    });
    assert!(may_take(&refused));
    for forged in [
        DeviceEvent::AuditChanged {
            setting: AuditSetting::AuditFile,
            on: false,
        },
        DeviceEvent::ServiceStopped,
        DeviceEvent::ServerChanged {
            setting: ServerSetting::RendezvousServer,
            old: String::new(),
            new: "evil.example".into(),
        },
        DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Removed)),
    ] {
        assert!(!may_take(&Record::now(forged)));
    }
}

#[test]
fn the_service_ends_a_hosts_sessions_when_its_connection_closes_once() {
    let mut h = HostSessions::default();
    let mut ended = EndedByService::default();
    let t0 = Instant::now();
    let start = |id: &str| {
        DeviceEvent::SessionStarted(Start {
            session: session(id),
            control: Some(true),
            let_in: hbb_common::audit::LetIn::Click,
            second_factor: None,
            operator: String::new(),
            target: String::new(),
        })
    };
    let end = |id: &str| DeviceEvent::SessionEnded {
        session: session(id),
        duration_s: 3,
        reason: EndReason::PeerLeft,
        connections: None,
    };
    h.note(&start("a"), true, t0);
    h.note(&start("b"), true, t0);
    // A start the writer didn't take isn't known
    h.note(&start("c"), false, t0);
    h.note(&end("b"), true, t0);
    let closed = h.close(&mut ended, t0 + Duration::from_secs(42));
    assert_eq!(
        closed,
        vec![DeviceEvent::SessionEnded {
            session: session("a"),
            duration_s: 42,
            reason: EndReason::SessionHostStopped,
            connections: None,
        }]
    );
    assert!(h.close(&mut ended, t0).is_empty(), "ended once");
    // The host's own end of "a" arrives late: nothing more is written
    assert!(ended.is_late_end(&end("a")));
    assert!(!ended.is_late_end(&end("b")));
}

#[test]
fn a_transfer_is_written_from_this_sides_own_result() {
    let mut t = Transfers::default();
    let files = vec![("a.txt".to_owned(), 10), ("big.iso".to_owned(), 4000)];
    t.begin(Direction::Upload, 7, "C:\\in", files.clone());
    // The connection manager's result: what it wrote
    let done = t.end(Direction::Upload, 7, write_result(0), Some(2), Some(4010)).unwrap();
    assert_eq!(
        done,
        Ended {
            direction: Direction::Upload,
            result: TransferResult::Done,
            count: 2,
            bytes: 4010,
            path: "C:\\in".into(),
            largest: "big.iso".into(),
        }
    );
    assert!(t.end(Direction::Upload, 7, TransferResult::Done, None, None).is_none(), "written once");
    // A message about the other direction can't end this job
    t.begin(Direction::Download, 8, "/home/ana", files.clone());
    assert!(t.end(Direction::Upload, 8, TransferResult::Done, None, None).is_none());
    // Counted here from blocks this side read: a file number outside the
    // job counts nothing
    t.moved(Direction::Download, 8, 1, 1500);
    t.moved(Direction::Download, 8, 99, 1_000_000);
    t.moved(Direction::Download, 8, -1, 1_000_000);
    let c = t.end(Direction::Download, 8, TransferResult::Cancelled, None, None).unwrap();
    assert_eq!((c.result, c.count, c.bytes), (TransferResult::Cancelled, 1, 1500));
    // A count above the job's files is capped at them
    t.begin(Direction::Upload, 9, "/x", files.clone());
    assert_eq!(t.end(Direction::Upload, 9, TransferResult::Done, Some(50), Some(1)).unwrap().count, 2);
    t.begin(Direction::Upload, 10, "/y", files);
    let rest = t.end_all();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].result, TransferResult::Failed);
    assert_eq!(write_result(1), TransferResult::Failed);
    assert_eq!(write_result(2), TransferResult::Cancelled);
}

#[test]
fn a_transfer_cuts_what_the_peer_sent_before_keeping_it() {
    let mut t = Transfers::default();
    let long = "x\"".repeat(10_000);
    t.begin(Direction::Upload, 1, &long, vec![(long.clone(), 1)]);
    let e = t.end(Direction::Upload, 1, TransferResult::Done, None, None).unwrap();
    assert!(e.path.len() <= audit::MAX_VALUE && e.largest.len() <= audit::MAX_VALUE);
    for id in 0..300 {
        t.begin(Direction::Upload, id, "/", vec![]);
    }
    assert_eq!(t.jobs.len(), MAX_JOBS);
}

#[test]
fn login_errors_name_their_refusal_and_prompts_none() {
    use crate::client::*;
    assert_eq!(refusal_of(LOGIN_MSG_PASSWORD_WRONG), Some(Refusal::WrongPassword));
    assert_eq!(refusal_of(LOGIN_MSG_2FA_WRONG), Some(Refusal::SecondFactorFailed));
    assert_eq!(refusal_of("Too many wrong attempts for IPv6 prefix /64"), Some(Refusal::TooManyTries));
    assert_eq!(refusal_of("Please try 1 minute later"), Some(Refusal::TooManyTries));
    assert_eq!(refusal_of("Your ip is blocked by the peer"), Some(Refusal::IpNotAllowed));
    assert_eq!(refusal_of("Your ID is blocked by the peer"), Some(Refusal::IdNotAllowed));
    assert_eq!(refusal_of(crate::onboard::POLICY_PASSWORD_REFUSED), Some(Refusal::BlockedByPolicy));
    assert_eq!(refusal_of("No permission of terminal"), Some(Refusal::FeatureDisabled));
    assert_eq!(refusal_of(LOGIN_MSG_OFFLINE), Some(Refusal::WrongId));
    assert_eq!(refusal_of("something new"), Some(Refusal::Other));
    assert_eq!(refusal_of(REQUIRE_2FA), None);
    assert_eq!(refusal_of(LOGIN_MSG_NO_PASSWORD_ACCESS), None);
    assert_eq!(refusal_of(LOGIN_MSG_PASSWORD_EMPTY), None);
}

#[test]
fn close_reasons_map_to_end_and_refusal_reasons() {
    assert_eq!(end_reason_of("Peer close"), EndReason::PeerLeft);
    assert_eq!(end_reason_of("connection manager"), EndReason::LocalUser);
    assert_eq!(end_reason_of("web console"), EndReason::ServerDisconnect);
    assert_eq!(end_reason_of("Timeout"), EndReason::Timeout);
    assert_eq!(end_reason_of("auto disconnect"), EndReason::Idle);
    assert_eq!(end_reason_of("recording stopped"), EndReason::Policy);
    // The server switched unattended access off and the permanent password
    // had let the session in (#1040)
    assert_eq!(end_reason_of(crate::onboard::unattended_off::CLOSE_REASON), EndReason::Policy);
    assert_eq!(end_reason_of("stop service"), EndReason::ServiceStopped);
    assert_eq!(end_reason_of("switch sides"), EndReason::SwitchSides);
    assert_eq!(end_reason_of("Connection reset by peer (os error 104)"), EndReason::Error);
    assert_eq!(refusal_at_close("connection manager"), Refusal::UserDenied);
    assert_eq!(refusal_at_close("Timeout"), Refusal::Timeout);
    assert_eq!(refusal_at_close("Reset by the peer"), Refusal::PeerLeft);
}

#[test]
fn elevation_answers() {
    assert_eq!(elevation_of(""), Elevation::Started);
    assert_eq!(elevation_of("No need to elevate"), Elevation::NotNeeded);
    assert_eq!(elevation_of("No permission"), Elevation::NoPermission);
    assert_eq!(elevation_of("Access is denied. (os error 5)"), Elevation::Failed);
}

/// The update check of Headless takes a service that ended by SIGTERM for one
/// that was stopped, and one that exited for a version that doesn't work.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_stopped_service_ends_by_the_signal_also_when_it_was_handled() {
    use hbb_common::libc;
    extern "C" fn handled(_: libc::c_int) {}
    let mut status = 0;
    unsafe {
        let child = libc::fork();
        if child == 0 {
            libc::signal(libc::SIGTERM, handled as extern "C" fn(libc::c_int) as libc::sighandler_t);
            end_by_sigterm();
            libc::_exit(0);
        }
        assert!(child > 0);
        assert_eq!(libc::waitpid(child, &mut status, 0), child);
    }
    assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM, "{status:#x}");
}
