use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::time::Duration;

use genehub_proto::BackgroundProcess;

#[cfg(not(target_family = "wasm"))]
use genet_native::process_exit::ProcessExit;
#[cfg(target_family = "wasm")]
use genet_wasi::process_exit::ProcessExit;

use crate::fs_observe::FileObservation;
use crate::processes::Processes;

/// One watcher per observed OS lifetime. The projection, including ownership,
/// is still built by the existing process census.
#[derive(Default)]
pub(crate) struct ObservedProcesses(Mutex<[Weak<Observation>; 2]>);

impl ObservedProcesses {
    pub(crate) fn published(&self, full: bool, rows: &[BackgroundProcess]) {
        let observation = self.0.lock().unwrap()[usize::from(full)].upgrade();
        if let Some(observation) = observation {
            observation.published(rows);
        }
    }

    pub(crate) fn open(
        &self,
        owner: &Arc<Processes>,
        full: bool,
        registry_dir: &std::path::Path,
    ) -> Arc<Observation> {
        let mut slots = self.0.lock().unwrap();
        let slot = &mut slots[usize::from(full)];
        if let Some(observation) = slot.upgrade() {
            return observation;
        }
        let current = Arc::new(Observation::default());
        *slot = Arc::downgrade(&current);
        let source = Weak::clone(slot);
        let owner = Arc::downgrade(owner);
        let registry = full
            .then(|| FileObservation::open(registry_dir, false).ok())
            .flatten();
        tokio::spawn(observe(source, owner, registry));
        current
    }
}

#[derive(Default)]
pub(crate) struct Observation {
    pids: Mutex<BTreeMap<u32, Option<ProcessExit>>>,
    pending: AtomicBool,
}

impl Observation {
    pub(crate) fn published(&self, rows: &[BackgroundProcess]) {
        let pids: BTreeSet<u32> = rows
            .iter()
            .map(|row| row.pid)
            .filter(|pid| *pid != 0)
            .collect();
        let wanted: BTreeSet<_> = pids.into_iter().take(512).collect();
        let mut current = self.pids.lock().unwrap();
        current.retain(|pid, _| wanted.contains(pid));
        for pid in wanted {
            current
                .entry(pid)
                .or_insert_with(|| match ProcessExit::open(pid) {
                    Ok(watch) => Some(watch),
                    Err(_) => {
                        // The process could have exited between census and
                        // registration. Reconcile once without polling this PID.
                        self.pending.store(true, Ordering::Release);
                        None
                    }
                });
        }
    }

    fn changed(&self) -> bool {
        let mut pids = self.pids.lock().unwrap();
        let mut dirty = self.pending.swap(false, Ordering::AcqRel);
        for watch in pids.values_mut() {
            if watch.as_ref().is_some_and(ProcessExit::exited) {
                *watch = None;
                dirty = true;
            }
        }
        dirty
    }
}

async fn observe(
    source: Weak<Observation>,
    owner: Weak<Processes>,
    mut registry: Option<FileObservation>,
) {
    let mut reconcile = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let (Some(source), Some(owner)) = (source.upgrade(), owner.upgrade()) else {
            return;
        };
        let mut changed = source.changed();
        if let Some(watch) = registry.as_mut() {
            match watch.take() {
                Ok(dirty) => changed |= dirty,
                Err(_) => {
                    registry = None;
                    changed = true;
                }
            }
        }
        // Native exit observations are precise; newly forked descendants
        // can appear without any event from a third-party Agent adapter.
        if tokio::time::Instant::now() >= reconcile {
            reconcile = tokio::time::Instant::now() + Duration::from_secs(30);
            changed = true;
        }
        if changed {
            owner.projection.invalidate();
        }
    }
}
