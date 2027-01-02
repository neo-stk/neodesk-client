//! How apply() hands the rules of neo-stk/neodesk#708 and #709 to a
//! backend: always, so it can undo, and never one that would lock people
//! out.

use super::*;

/// Records the calls of the new rules and answers as told.
#[derive(Default)]
struct Rules {
    calls: Vec<String>,
    health: Option<Result<Vec<health::Disk>, String>>,
}

impl Backend for Rules {
    fn usb(&mut self, _: &UsbRule) -> Outcome {
        Outcome::new(COMPLIANT, "")
    }
    fn optical(&mut self, _: &OpticalRule) -> Outcome {
        Outcome::new(COMPLIANT, "")
    }
    fn readonly_disks(&mut self, on: bool) -> Outcome {
        self.calls.push(format!("readonly {on}"));
        Outcome::new(COMPLIANT, if on { "read-only" } else { "" })
    }
    fn disk_health(&mut self) -> Option<Result<Vec<health::Disk>, String>> {
        self.calls.push("health".to_owned());
        self.health.clone()
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        self.calls.push(format!("hidden {entries:?}"));
        Outcome::new(COMPLIANT, if entries.is_empty() { "" } else { "hidden" })
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        self.calls.push(format!("bandwidth {bps:?}"));
        Outcome::new(COMPLIANT, if bps.is_some() { "limited" } else { "" })
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        self.calls.push(format!("quota {bytes:?}"));
        Outcome::new(COMPLIANT, if bytes.is_some() { "quota" } else { "" })
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        self.calls.push(format!("programs {allowed:?}"));
        if allowed.is_empty() {
            Outcome::new(COMPLIANT, "")
        } else {
            Outcome::new(PARTIAL, "checked after the start")
        }
    }
}

fn run(rules: Value, elevated: bool, backend: &mut Rules) -> BTreeMap<String, Outcome> {
    let policy = Policy::from_answer(&json!({"policy": rules, "updated_at": "t"})).unwrap();
    apply(&policy, elevated, backend)
}

#[test]
fn without_rules_every_new_rule_is_lifted_and_nothing_is_reported() {
    let mut backend = Rules::default();
    let out = run(Value::Null, true, &mut backend);
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(
        backend.calls,
        vec![
            "readonly false",
            "hidden []",
            "bandwidth None",
            "quota None",
            "programs []"
        ]
    );
}

#[test]
fn the_disk_rule_goes_to_the_backend() {
    let mut backend = Rules {
        health: Some(Ok(vec![health::Disk {
            name: "SSD".into(),
            health: health::Health::Good,
        }])),
        ..Rules::default()
    };
    let out = run(
        json!({"disks": {"readonly": true, "smart_monitoring": true, "hidden_partitions": [" D: ", "", "/mnt/data"]}}),
        true,
        &mut backend,
    );
    assert_eq!(
        backend.calls[..3],
        ["readonly true", "health", "hidden [\"D:\", \"/mnt/data\"]"]
    );
    assert_eq!(out["disks"].state, COMPLIANT, "{:?}", out["disks"]);
    assert_eq!(out["disks"].detail, "read-only. 1 disk healthy. hidden");
}

#[test]
fn a_failing_disk_breaks_the_rule_and_one_without_data_is_unsupported() {
    let disks = |health| {
        let mut backend = Rules {
            health,
            ..Rules::default()
        };
        run(
            json!({"disks": {"smart_monitoring": true}}),
            true,
            &mut backend,
        )["disks"]
            .clone()
    };
    let out = disks(Some(Ok(vec![health::Disk {
        name: "HDD".into(),
        health: health::Health::Failing(String::new()),
    }])));
    assert_eq!(
        (out.state, out.detail.as_str()),
        (NONCOMPLIANT, "A disk is failing: HDD")
    );
    let out = disks(Some(Ok(vec![health::Disk {
        name: "Virtual".into(),
        health: health::Health::Unknown,
    }])));
    assert_eq!(out.state, UNSUPPORTED, "{out:?}");
    let out = disks(None);
    assert_eq!(
        (out.state, out.detail.as_str()),
        (UNSUPPORTED, CANT_CHECK_HEALTH)
    );
    let out = disks(Some(Err("smartctl failed".into())));
    assert_eq!(out.state, NONCOMPLIANT);
    assert!(out.detail.ends_with("smartctl failed"));
}

#[test]
fn the_usage_limits_go_to_the_backend_in_their_units() {
    let mut backend = Rules::default();
    let out = run(
        json!({"quotas": {"bandwidth_limit_bps": 10_000_000, "disk_quota_bytes": 5_000_000_000_u64, "process_whitelist": ["firefox", " "]}}),
        true,
        &mut backend,
    );
    assert_eq!(
        backend.calls[2..],
        [
            "bandwidth Some(10000000)",
            "quota Some(5000000000)",
            "programs [\"firefox\"]"
        ]
    );
    // Allowed programs are only checked after the start: partly followed
    assert_eq!(out["quotas"].state, PARTIAL, "{:?}", out["quotas"]);
    assert_eq!(
        out["quotas"].detail,
        "limited. quota. checked after the start"
    );
}

#[test]
fn a_bandwidth_limit_that_cuts_sessions_off_is_refused_and_lifted() {
    let mut backend = Rules::default();
    let out = run(
        json!({"quotas": {"bandwidth_limit_bps": 999_999}}),
        true,
        &mut backend,
    );
    assert!(
        backend.calls.contains(&"bandwidth None".to_owned()),
        "{:?}",
        backend.calls
    );
    assert_eq!(
        (out["quotas"].state, out["quotas"].detail.as_str()),
        (UNSUPPORTED, BANDWIDTH_TOO_LOW)
    );
    let mut backend = Rules::default();
    run(
        json!({"quotas": {"bandwidth_limit_bps": 1_000_000}}),
        true,
        &mut backend,
    );
    assert!(backend
        .calls
        .contains(&"bandwidth Some(1000000)".to_owned()));
}

#[test]
fn without_full_rights_nothing_changes_and_the_reason_is_said_once() {
    let mut backend = Rules::default();
    let out = run(
        json!({
            "disks": {"encryption_required": true, "readonly": true},
            "quotas": {"cpu_limit_percent": 50, "bandwidth_limit_bps": 5_000_000, "process_whitelist": ["a"]}
        }),
        false,
        &mut backend,
    );
    assert!(backend.calls.is_empty(), "{:?}", backend.calls);
    for kind in ["disks", "quotas"] {
        assert_eq!(
            (out[kind].state, out[kind].detail.as_str()),
            (UNSUPPORTED, NOT_INSTALLED),
            "{kind}"
        );
    }
}

#[test]
fn a_system_without_backends_says_which_part_it_cannot_follow() {
    let policy = Policy::from_answer(&json!({"policy": {
        "disks": {"readonly": true, "hidden_partitions": ["D:"]},
        "quotas": {"bandwidth_limit_bps": 5_000_000, "disk_quota_bytes": 1_000_000_000, "process_whitelist": ["a"]}
    }, "updated_at": "t"}))
    .unwrap();
    let out = apply(&policy, true, &mut NoBackend);
    assert_eq!(out["disks"].state, UNSUPPORTED);
    assert_eq!(out["disks"].detail, format!("{NO_READONLY}. {NO_HIDING}"));
    assert_eq!(
        out["quotas"].detail,
        format!("{NO_BANDWIDTH}. {NO_DISK_QUOTA}. {NO_PROGRAMS}")
    );
    assert!(out["quotas"].detail.chars().count() <= 200);
}
