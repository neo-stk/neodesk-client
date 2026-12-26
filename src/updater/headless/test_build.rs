//! What a build with `--features update-test` takes from a file: where the
//! releases come from, how long things take, and where to stop so a test can
//! cut the power there. No released build has this, and there is no switch
//! for the release key.
//!
//! Without the file such a build finds no release at all. It never asks
//! GitHub, whose real release would replace it.

use super::judge::Limits;
use hbb_common::log;
use serde_derive::Deserialize;
use std::time::Duration;

#[cfg(target_os = "linux")]
const FILE: &str = "/etc/neodesk/update-test.json";
#[cfg(target_os = "linux")]
const STEP: &str = "/run/neodesk-update-test-step";
#[cfg(windows)]
const FILE: &str = r"C:\ProgramData\neodesk-update-test.json";
#[cfg(windows)]
const STEP: &str = r"C:\ProgramData\neodesk-update-test-step";
/// build-packages.sh and neodesk-headless.yml look for it, so no package of a test build gets out.
#[used]
static MARK: [u8; 30] = *b"NEODESK-UPDATE-TEST-ONLY-BUILD";

#[derive(Default, Deserialize)]
#[serde(default)]
struct Settings {
    /// Stands for https://github.com/<repo>/releases
    releases: String,
    first: Option<u64>,
    every: Option<u64>,
    settle: Option<u64>,
    down: Option<u64>,
    unregistered: Option<u64>,
    probe: Option<u64>,
    total: Option<u64>,
    /// The step to stop at (test_step)
    stop_at: String,
}

fn settings() -> Settings {
    std::fs::read(FILE)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn releases_base() -> String {
    settings().releases
}

fn or(value: Option<u64>, default: Duration) -> Duration {
    value.map_or(default, Duration::from_secs)
}

pub(super) fn limits() -> Limits {
    let (set, real) = (settings(), Limits::default());
    Limits {
        settle: or(set.settle, real.settle),
        down: or(set.down, real.down),
        unregistered: or(set.unregistered, real.unregistered),
        probe: or(set.probe, real.probe),
        total: or(set.total, real.total),
    }
}

pub(super) fn pace() -> (Duration, Duration) {
    let set = settings();
    let hour = Duration::from_secs(60 * 60);
    (or(set.first, hour), or(set.every, 6 * hour))
}

/// Says that it is at a step, and stays there while the file names it.
pub(super) fn test_step(name: &str) {
    let named = || settings().stop_at == name;
    if named() {
        log::info!("update-test: stopped at {name}");
        let _ = std::fs::write(STEP, name);
        while named() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
