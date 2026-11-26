use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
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
pub(crate) struct ObservedProcesses(Mutex<Weak<Observation>>);

impl ObservedProcesses {
    pub(crate) fn published(&self, rows: &[BackgroundProcess]) {
        let observation = self.0.lock().unwrap().upgrade();
        if let Some(observation) = observation {
            observation.published(rows);
        }
    }

    pub(crate) fn open(
        &self,
        owner: &Arc<Processes>,
        registry_dir: &std::path::Path,
    ) -> Arc<Observation> {
        let mut slot = self.0.lock().unwrap();
        if let Some(observation) = slot.upgrade() {
            return observation;
        }
        let current = Arc::new(Observation::default());
        *slot = Arc::downgrade(&current);
        let source = slot.clone();
        let owner = Arc::downgrade(owner);
        let registry = FileObservation::open(registry_dir, false).ok();
        tokio::spawn(observe(source, owner, registry));
        current
    }
}

#[derive(Default)]
pub(crate) struct Observation(Mutex<WatchState>);

#[derive(Default)]
struct WatchState {
    pids: BTreeMap<u32, Option<ProcessExit>>,
    pending: bool,
}

impl Observation {
    fn published(&self, rows: &[BackgroundProcess]) {
        let mut wanted: Vec<_> = rows
            .iter()
            .map(|row| row.pid)
            .filter(|pid| *pid != 0)
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        wanted.truncate(512);
        let WatchState { pids, pending } = &mut *self.0.lock().unwrap();
        pids.retain(|pid, _| wanted.binary_search(pid).is_ok());
        for pid in wanted {
            pids.entry(pid)
                .or_insert_with(|| match ProcessExit::open(pid) {
                    Ok(watch) => Some(watch),
                    Err(_) => {
                        // The process could have exited between census and
                        // registration. Reconcile once without polling this PID.
                        *pending = true;
                        None
                    }
                });
        }
    }

    fn changed(&self) -> bool {
        let WatchState { pids, pending } = &mut *self.0.lock().unwrap();
        let mut dirty = std::mem::take(pending);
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
