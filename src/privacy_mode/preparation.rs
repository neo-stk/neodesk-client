//! The hand-over of a virtual display that privacy mode's preparation
//! plugged in on a worker thread (Windows, Amyuni).
//!
//! The connection polls the result and may give it up at any moment (turn
//! off, disconnect, a revoked permission). Whoever ends up holding a
//! prepared display gives it back: the worker when nobody takes the result
//! any more, the receiver when it is dropped with a result it never read.
//! Given-back displays wait in [`PendingReleases`] until a drain unplugs
//! them, so a prepared display never stays plugged in unseen.

use hbb_common::{
    tokio::sync::oneshot::{self, error::TryRecvError},
    ResultType,
};
use std::sync::Mutex;

/// A display a preparation plugged in: the index privacy mode records, and
/// what tells this monitor apart from any other Amyuni monitor: its device
/// name and the serial of the preparation that plugged it in (Windows can
/// give a later monitor the same name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedMonitor {
    pub index: u32,
    pub name: String,
    pub serial: u64,
}

/// What the preparation ends with: the display it plugged in, none when no
/// display was needed, or why it failed.
pub type Prepared = ResultType<Option<PreparedMonitor>>;

/// Gives a prepared display back.
pub type Release = fn(PreparedMonitor);

/// The connection's end of a preparation.
pub struct Preparation {
    rx: oneshot::Receiver<Prepared>,
    release: Release,
}

/// The worker's end of a preparation.
pub struct Preparing {
    tx: oneshot::Sender<Prepared>,
    release: Release,
}

pub fn channel(release: Release) -> (Preparing, Preparation) {
    let (tx, rx) = oneshot::channel();
    (Preparing { tx, release }, Preparation { rx, release })
}

impl Preparing {
    /// Whether the connection gave up on this preparation.
    pub fn is_cancelled(&self) -> bool {
        self.tx.is_closed()
    }

    /// Hands the result over, or unplugs the display when nobody takes it.
    /// Returns the result nobody took, for the log.
    pub fn deliver(self, result: Prepared) -> Option<Prepared> {
        match self.tx.send(result) {
            Ok(()) => None,
            Err(Ok(Some(monitor))) => {
                (self.release)(monitor.clone());
                Some(Ok(Some(monitor)))
            }
            Err(other) => Some(other),
        }
    }
}

impl Preparation {
    /// The result once the worker is done.
    pub fn try_recv(&mut self) -> Result<Prepared, TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for Preparation {
    fn drop(&mut self) {
        // After close() the worker's send fails and the worker unplugs; a
        // result sent before is still here to take
        self.rx.close();
        if let Ok(Ok(Some(monitor))) = self.rx.try_recv() {
            (self.release)(monitor);
        }
    }
}

/// What a drain does with one given-back display now.
#[derive(Debug, PartialEq, Eq)]
pub enum Unplug {
    /// Unplugged.
    Done,
    /// Not attached any more (a reset removed it): nothing to do.
    Gone,
    /// Can't be unplugged yet: kept for the next drain.
    Later,
}

/// Whether a given-back display can be unplugged now. `current` is the
/// serial of the preparation whose monitor is still attached, if any: a
/// preparation plugs in only while no Amyuni monitor is attached, so an
/// older serial's monitor is gone, even when a newer one has its name. The
/// driver's unplug request names no monitor, so it is sent only while this
/// display is the one active Amyuni display, and never for the only active
/// output.
pub fn unplug_decision(
    monitor: &PreparedMonitor,
    current: Option<u64>,
    amyuni_active: &[String],
    outputs_active: usize,
) -> Unplug {
    let name = monitor.name.trim_end_matches('\0');
    let attached = amyuni_active
        .iter()
        .any(|active| active.trim_end_matches('\0') == name);
    if current != Some(monitor.serial) || !attached {
        return Unplug::Gone;
    }
    if amyuni_active.len() > 1 || outputs_active <= 1 {
        return Unplug::Later;
    }
    Unplug::Done
}

/// Displays given back and not unplugged yet. One drain runs at a time; it
/// never runs under privacy mode's lock, and keeps what it can't unplug
/// yet for the next one.
pub struct PendingReleases {
    list: Mutex<Vec<PreparedMonitor>>,
    draining: Mutex<()>,
}

impl PendingReleases {
    pub const fn new() -> Self {
        Self {
            list: Mutex::new(Vec::new()),
            draining: Mutex::new(()),
        }
    }

    pub fn give(&self, monitor: PreparedMonitor) {
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        if !list.contains(&monitor) {
            list.push(monitor);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.list.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Unplugs each waiting display with `unplug` and keeps the ones it
    /// can't unplug yet. Returns how many it unplugged.
    pub fn drain(&self, mut unplug: impl FnMut(&PreparedMonitor) -> Unplug) -> usize {
        let _one = self.draining.lock().unwrap_or_else(|e| e.into_inner());
        let waiting = std::mem::take(&mut *self.list.lock().unwrap_or_else(|e| e.into_inner()));
        let mut kept = Vec::new();
        let mut unplugged = 0;
        for monitor in waiting {
            match unplug(&monitor) {
                Unplug::Done => unplugged += 1,
                Unplug::Gone => {}
                Unplug::Later => kept.push(monitor),
            }
        }
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        kept.extend(list.drain(..));
        *list = kept;
        unplugged
    }

    #[cfg(test)]
    fn waiting(&self) -> Vec<PreparedMonitor> {
        self.list.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // One recording per test: the tests run in parallel
    fn released() -> &'static Mutex<Vec<(PreparedMonitor, &'static str)>> {
        static RELEASED: Mutex<Vec<(PreparedMonitor, &'static str)>> = Mutex::new(Vec::new());
        &RELEASED
    }

    fn monitor(serial: u64) -> PreparedMonitor {
        PreparedMonitor {
            index: 0,
            name: r"\\.\DISPLAY2".to_owned(),
            serial,
        }
    }

    fn count(test: &'static str) -> usize {
        released().lock().unwrap().iter().filter(|(_, t)| *t == test).count()
    }

    macro_rules! release_for {
        ($test:literal) => {{
            fn release(monitor: PreparedMonitor) {
                released().lock().unwrap().push((monitor, $test));
            }
            release as Release
        }};
    }

    #[test]
    fn a_dropped_receiver_unplugs_a_display_it_never_read() {
        let (worker, connection) = channel(release_for!("unread"));
        assert!(worker.deliver(Ok(Some(monitor(1)))).is_none());
        drop(connection);
        assert_eq!(count("unread"), 1);
    }

    #[test]
    fn the_worker_unplugs_when_nobody_takes_the_display() {
        let (worker, connection) = channel(release_for!("cancelled"));
        drop(connection);
        assert!(worker.is_cancelled());
        assert!(matches!(worker.deliver(Ok(Some(monitor(1)))), Some(Ok(Some(_)))));
        assert_eq!(count("cancelled"), 1);
    }

    #[test]
    fn a_display_that_was_taken_stays() {
        let (worker, mut connection) = channel(release_for!("taken"));
        assert!(!worker.is_cancelled());
        worker.deliver(Ok(Some(monitor(1))));
        assert!(matches!(connection.try_recv(), Ok(Ok(Some(_)))));
        drop(connection);
        assert_eq!(count("taken"), 0);
    }

    #[test]
    fn nothing_to_unplug_without_a_prepared_display() {
        for result in [Ok(None), Err(hbb_common::anyhow::anyhow!("failed"))] {
            let (worker, connection) = channel(release_for!("none"));
            worker.deliver(result);
            drop(connection);
        }
        let (worker, connection) = channel(release_for!("none"));
        drop(connection);
        worker.deliver(Ok(None));
        assert_eq!(count("none"), 0);
    }

    /// The displays attached in a test, and what the drain unplugged.
    struct World {
        current: Option<u64>,
        amyuni: Vec<String>,
        outputs: usize,
        unplugged: Vec<u64>,
    }

    impl World {
        fn unplug(&mut self, monitor: &PreparedMonitor) -> Unplug {
            let decision = unplug_decision(monitor, self.current, &self.amyuni, self.outputs);
            if decision == Unplug::Done {
                self.unplugged.push(monitor.serial);
                self.amyuni.clear();
                self.outputs -= 1;
                self.current = None;
            }
            decision
        }
    }

    /// A reconnect prepares a new display while the old one waits: the
    /// new one stays and the old one goes, also when the new one got the
    /// old one's name.
    #[test]
    fn a_reconnect_keeps_the_new_display_and_drops_the_old_one() {
        // The old display is still attached when the next preparation
        // drains before it plugs in: it is unplugged, once
        let pending = PendingReleases::new();
        pending.give(monitor(1));
        let mut world = World {
            current: Some(1),
            amyuni: vec![format!("{}\0\0", monitor(1).name)],
            outputs: 2,
            unplugged: Vec::new(),
        };
        assert_eq!(pending.drain(|m| world.unplug(m)), 1);
        assert_eq!(world.unplugged, vec![1]);
        assert!(pending.waiting().is_empty());

        // A reset removed the old one and a new preparation plugged in a
        // monitor of the same name: the old entry unplugs nothing
        let pending = PendingReleases::new();
        pending.give(monitor(1));
        let mut world = World {
            current: Some(2),
            amyuni: vec![monitor(2).name],
            outputs: 2,
            unplugged: Vec::new(),
        };
        assert_eq!(pending.drain(|m| world.unplug(m)), 0);
        assert!(world.unplugged.is_empty(), "the new display was unplugged");
        assert_eq!(world.amyuni, vec![monitor(2).name]);
        assert!(pending.waiting().is_empty());
    }

    /// The only active output is never unplugged: it waits for a drain
    /// with another output.
    #[test]
    fn the_only_active_output_waits_for_the_next_drain() {
        let pending = PendingReleases::new();
        pending.give(monitor(3));
        let mut world = World {
            current: Some(3),
            amyuni: vec![monitor(3).name],
            outputs: 1,
            unplugged: Vec::new(),
        };
        assert_eq!(pending.drain(|m| world.unplug(m)), 0);
        assert_eq!(pending.waiting(), vec![monitor(3)]);
        // Another Amyuni display beside it: the unplug can't pick it
        world.outputs = 3;
        world.amyuni.push(r"\\.\DISPLAY3".to_owned());
        assert_eq!(pending.drain(|m| world.unplug(m)), 0);
        assert_eq!(pending.waiting(), vec![monitor(3)]);
        world.amyuni.pop();
        world.outputs = 2;
        assert_eq!(pending.drain(|m| world.unplug(m)), 1);
        assert_eq!(world.unplugged, vec![3]);
        assert!(pending.waiting().is_empty());
    }

    /// The drain at an orderly exit unplugs what still waits, once, and a
    /// display given back twice is unplugged once.
    #[test]
    fn an_exit_drains_what_waits() {
        let pending = PendingReleases::new();
        pending.give(monitor(4));
        pending.give(monitor(4));
        let mut world = World {
            current: Some(4),
            amyuni: vec![monitor(4).name],
            outputs: 2,
            unplugged: Vec::new(),
        };
        assert_eq!(pending.drain(|m| world.unplug(m)), 1);
        assert_eq!(world.unplugged, vec![4]);
        assert!(pending.is_empty());
        assert_eq!(pending.drain(|m| world.unplug(m)), 0);
    }
}
