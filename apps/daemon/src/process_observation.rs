use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use genehub_proto::BackgroundProcess;

#[cfg(not(target_family = "wasm"))]
use genet_native::process_exit::ProcessExit;
#[cfg(target_family = "wasm")]
use genet_wasi::process_exit::ProcessExit;

use crate::fs_observe::{watch_while, FileObservation};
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
        let mut registry = FileObservation::open(registry_dir, false).ok();
        // Native exit observations are precise; external agents can fork without an event.
        tokio::spawn(watch_while(Duration::from_millis(250), Duration::from_secs(30), move |recheck| {
            let (Some(source), Some(owner)) = (source.upgrade(), owner.upgrade()) else {
                return false;
            };
            let mut changed = source.changed() || recheck;
            if let Some(result) = registry.as_mut().map(FileObservation::take) {
                changed |= result.unwrap_or_else(|_| {
                    registry = None;
                    true
                });
            }
            if changed {
                owner.projection.invalidate();
            }
            true
        }));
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
