//! Native change notifications. Consumers read the authoritative state after a hint.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use notify::{
    event::ModifyKind, Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _,
};

const CHANGED: u8 = 1;
const RECHECK: u8 = 2;
static SHALLOW_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn shallow_generation() -> u64 {
    SHALLOW_GENERATION.load(Ordering::Acquire)
}

type Signal = AtomicU8;

#[derive(Default)]
struct WatchedPath {
    detached: bool,
    readers: Vec<Weak<Signal>>,
}

impl WatchedPath {
    fn signal(&mut self, change: u8) {
        self.detached |= change == RECHECK;
        self.readers.retain(|reader| {
            if let Some(reader) = reader.upgrade() {
                reader.fetch_max(change, Ordering::Release);
                true
            } else {
                false
            }
        });
    }
}

struct ShallowWatches {
    backend: Mutex<RecommendedWatcher>,
    paths: Arc<Mutex<HashMap<PathBuf, WatchedPath>>>,
}

fn loss_or_change(event: &Event, watched: &Path) -> u8 {
    if matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    ) && event.paths.iter().any(|path| path == watched)
    {
        RECHECK
    } else {
        CHANGED
    }
}

impl ShallowWatches {
    fn new() -> notify::Result<Self> {
        let paths = Arc::new(Mutex::new(HashMap::<PathBuf, WatchedPath>::new()));
        let watched = paths.clone();
        let backend = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                let mut paths = watched.lock().unwrap();
                let mut changed = false;
                match event {
                    Ok(ref event) if !event.need_rescan() => {
                        if event.kind.is_access() {
                            return;
                        }
                        for path in &event.paths {
                            if let Some(current) = paths.get_mut(path) {
                                current.signal(loss_or_change(event, path));
                                changed = true;
                            }
                            if let Some(parent) = path.parent().and_then(|path| paths.get_mut(path))
                            {
                                parent.signal(CHANGED);
                                changed = true;
                            }
                        }
                    }
                    _ => {
                        changed = !paths.is_empty();
                        paths.values_mut().for_each(|path| path.signal(RECHECK));
                    }
                }
                if changed {
                    SHALLOW_GENERATION.fetch_add(1, Ordering::Release);
                }
            },
            Config::default().with_follow_symlinks(false),
        )?;
        Ok(Self {
            backend: Mutex::new(backend),
            paths,
        })
    }

    fn watch(&'static self, path: PathBuf, signal: &Arc<Signal>) -> anyhow::Result<Registration> {
        // The backend control call can wait for its notification thread.
        let mut backend = self.backend.lock().unwrap();
        let detached = self
            .paths
            .lock()
            .unwrap()
            .get(&path)
            .map(|entry| entry.detached);
        if detached != Some(false) {
            if detached == Some(true) {
                let _ = backend.unwatch(&path);
            }
            backend.watch(&path, RecursiveMode::NonRecursive)?;
        }
        let mut paths = self.paths.lock().unwrap();
        let watched = paths.entry(path.clone()).or_default();
        watched.detached = false;
        watched.readers.push(Arc::downgrade(signal));
        Ok(Registration::Shallow {
            owner: self,
            path,
            signal: Arc::downgrade(signal),
        })
    }
}

enum Registration {
    Shallow {
        owner: &'static ShallowWatches,
        path: PathBuf,
        signal: Weak<Signal>,
    },
    // A recursive unwatch can remove registered descendants in some backends.
    // Its lifetime is separate from shallow watches and other Git scopes.
    Tree {
        _watcher: RecommendedWatcher,
    },
}

impl Drop for Registration {
    fn drop(&mut self) {
        let Self::Shallow {
            owner,
            path,
            signal,
        } = self
        else {
            return;
        };
        let mut backend = owner.backend.lock().unwrap();
        let mut paths = owner.paths.lock().unwrap();
        if let Some(watched) = paths.get_mut(path) {
            watched
                .readers
                .retain(|reader| !reader.ptr_eq(signal) && reader.strong_count() > 0);
            if watched.readers.is_empty() {
                paths.remove(path);
                drop(paths);
                let _ = backend.unwatch(path);
            }
        }
    }
}

/// Coalesces native changes with bounded storage. Dropping it releases observation.
pub struct Watch {
    signal: Arc<Signal>,
    _registration: Registration,
}

impl Watch {
    pub fn open(path: &Path, recursive: bool) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let signal = Arc::new(Signal::default());
        let registration = if recursive {
            let root = path.clone();
            let mark = signal.clone();
            let mut watcher = RecommendedWatcher::new(
                move |event: notify::Result<Event>| match event {
                    Ok(event) if !event.need_rescan() => {
                        if !event.kind.is_access() {
                            mark.fetch_max(loss_or_change(&event, &root), Ordering::Release);
                        }
                    }
                    _ => {
                        mark.fetch_max(RECHECK, Ordering::Release);
                    }
                },
                Config::default().with_follow_symlinks(false),
            )?;
            watcher.watch(&path, RecursiveMode::Recursive)?;
            Registration::Tree { _watcher: watcher }
        } else {
            static OWNER: OnceLock<Result<ShallowWatches, String>> = OnceLock::new();
            let owner = OWNER
                .get_or_init(|| ShallowWatches::new().map_err(|error| error.to_string()))
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            owner.watch(path, &signal)?
        };
        Ok(Watch {
            signal,
            _registration: registration,
        })
    }

    /// Zero for no change, one for a dirty path, two to recheck the watch itself.
    pub fn take(&self) -> u8 {
        self.signal.swap(0, Ordering::AcqRel)
    }
}
