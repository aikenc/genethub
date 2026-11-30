use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use genehub_proto::BackgroundProcess;

#[cfg(not(target_family = "wasm"))]
use genet_native::process_exit::ProcessExit;
#[cfg(target_family = "wasm")]
use genet_wasi::process_exit::ProcessExit;

use crate::dataplane::sync::Projection;
use crate::fs_observe::{FileObservation, Observations};
use crate::processes::Processes;

/// One watcher per observed OS lifetime. The projection, including ownership,
/// is still built by the existing process census.
#[derive(Default)]
pub(crate) struct ObservedProcesses(Observations<(), Observation>);

impl ObservedProcesses {
    pub(crate) fn published(&self, rows: &[BackgroundProcess]) {
        if let Some(observation) = self.0.get(&()) {
            observation.published(rows);
        }
    }

    pub(crate) fn open(
        &self,
        owner: &Processes,
        registry_dir: &std::path::Path,
    ) -> Arc<Observation> {
        // Native exit observations are precise; external agents can fork without an event.
        self.0
            .open(
                (),
                1,
                (Duration::from_millis(250), Duration::from_secs(30)),
                || {
                    let mut registry = FileObservation::unbound(registry_dir, false);
                    registry.poll(false, true);
                    Observation {
                        source: owner.projection.clone(),
                        watch: Mutex::new(WatchState {
                            pids: BTreeMap::new(),
                            pending: false,
                            registry,
                        }),
                    }
                },
                Observation::poll,
            )
            .expect("one lease for the process observation")
    }
}

pub(crate) struct Observation {
    source: Projection,
    watch: Mutex<WatchState>,
}

struct WatchState {
    pids: BTreeMap<u32, Option<ProcessExit>>,
    pending: bool,
    registry: FileObservation,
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
        let WatchState { pids, pending, .. } = &mut *self.watch.lock().unwrap();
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

    fn poll(&self, recheck: bool) {
        let mut watch = self.watch.lock().unwrap();
        let WatchState {
            pids,
            pending,
            registry,
        } = &mut *watch;
        let mut dirty = std::mem::take(pending);
        dirty |= registry.poll(true, recheck);
        for watch in pids.values_mut() {
            if watch.as_ref().is_some_and(ProcessExit::exited) {
                *watch = None;
                dirty = true;
            }
        }
        drop(watch);
        if dirty {
            self.source.invalidate();
        }
    }
}
