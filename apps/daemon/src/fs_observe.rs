use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(not(target_family = "wasm"))]
pub(crate) use genet_native::fs_watch::shallow_generation;
#[cfg(not(target_family = "wasm"))]
use genet_native::fs_watch::Watch;
#[cfg(target_family = "wasm")]
pub(crate) use genet_wasi::fs_watch::shallow_generation;
#[cfg(target_family = "wasm")]
use genet_wasi::fs_watch::Watch;

/// Coalesce observations for equal keys, and run one signal pump only while
/// the current set has readers. The reader's lease owns the physical watches.
pub(crate) struct Observations<K, V>(Arc<Mutex<Active<K, V>>>);

struct Active<K, V> {
    values: HashMap<K, Weak<V>>,
    polling: bool,
}

impl<K, V> Default for Observations<K, V> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Active {
            values: HashMap::new(),
            polling: false,
        })))
    }
}

impl<K: Eq + Hash + Send + 'static, V: Send + Sync + 'static> Observations<K, V> {
    pub(crate) fn get(&self, key: &K) -> Option<Arc<V>> {
        self.0.lock().unwrap().values.get(key)?.upgrade()
    }

    pub(crate) fn open(
        &self,
        key: K,
        capacity: usize,
        (signals, reconciliation): (Duration, Duration),
        create: impl FnOnce() -> V,
        inspect: fn(&V, bool),
    ) -> Option<Arc<V>> {
        let mut active = self.0.lock().unwrap();
        if let Some(value) = active.values.get(&key).and_then(Weak::upgrade) {
            return Some(value);
        }
        active.values.retain(|_, value| value.strong_count() != 0);
        if active.values.len() >= capacity {
            return None;
        }
        let value = Arc::new(create());
        active.values.insert(key, Arc::downgrade(&value));
        if !active.polling {
            active.polling = true;
            let owner = Arc::downgrade(&self.0);
            tokio::spawn(async move {
                let mut reconcile = tokio::time::Instant::now() + reconciliation;
                loop {
                    tokio::time::sleep(signals).await;
                    let values = {
                        let Some(owner) = owner.upgrade() else { return };
                        let mut active = owner.lock().unwrap();
                        let values: Vec<_> =
                            active.values.values().filter_map(Weak::upgrade).collect();
                        if values.is_empty() {
                            active.values.clear();
                            active.polling = false;
                            return;
                        }
                        values
                    };
                    let now = tokio::time::Instant::now();
                    let recheck = now >= reconcile;
                    if recheck {
                        reconcile = now + reconciliation;
                    }
                    for value in values {
                        inspect(&value, recheck);
                    }
                }
            });
        }
        Some(value)
    }

    pub(crate) fn visit(&self, mut visit: impl FnMut(&K, Arc<V>)) {
        for (key, value) in &self.0.lock().unwrap().values {
            if let Some(value) = value.upgrade() {
                visit(key, value);
            }
        }
    }
}

/// A bounded invalidation hint from the closest existing directory.
///
/// When a subtree is removed, the parent keeps watching for recreation.
/// Ordinary file edits do not reopen native watches or probe the filesystem.
pub(crate) struct FileObservation {
    requested: PathBuf,
    recursive: bool,
    binding: Option<(PathBuf, Watch)>,
}

impl FileObservation {
    pub(crate) fn open(path: &Path, recursive: bool) -> Result<Self> {
        let mut observation = Self::unbound(path, recursive);
        observation.rebind()?;
        Ok(observation)
    }

    pub(crate) fn unbound(path: &Path, recursive: bool) -> Self {
        Self {
            requested: path.into(),
            recursive,
            binding: None,
        }
    }

    /// A lost watch invalidates the source immediately. If rebinding fails,
    /// reconciliation retries at the control cadence without a busy loop.
    pub(crate) fn poll(&mut self, notifications: bool, due: bool) -> bool {
        let signal = if notifications {
            self.take()
        } else {
            Ok(false)
        };
        let dirty = match signal {
            Ok(changed) => due || changed,
            Err(error) => {
                tracing::warn!(%error, "renewing filesystem observation failed");
                self.binding = None;
                true
            }
        };
        if dirty && self.binding.is_none() {
            if let Err(error) = self.rebind() {
                tracing::warn!(%error, "opening filesystem observation failed");
            }
        }
        dirty
    }

    fn rebind(&mut self) -> Result<()> {
        let anchor = Self::anchor(&self.requested)?;
        self.bind_at(anchor)
    }

    fn bind_at(&mut self, anchor: PathBuf) -> Result<()> {
        let watch = Watch::open(&anchor, self.recursive && self.requested == anchor)?;
        self.binding = Some((anchor, watch));
        Ok(())
    }

    fn anchor(path: &Path) -> Result<PathBuf> {
        path.ancestors()
            .find(|ancestor| !ancestor.as_os_str().is_empty() && ancestor.is_dir())
            .map(Path::to_path_buf)
            .context("no readable ancestor for filesystem observation")
    }

    fn take(&mut self) -> Result<bool> {
        let Some((anchor, watch)) = &self.binding else {
            return Ok(false);
        };
        let change = watch.take();
        if change == 0 {
            return Ok(false);
        }
        anyhow::ensure!(change < 3, "native filesystem watch registration failed");
        if change == 2 || *anchor != self.requested {
            let next = Self::anchor(&self.requested)?;
            if change == 2 || next != *anchor {
                self.bind_at(next)?;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn due_reconciliation_restores_a_missing_watch() {
        let root = tempfile::tempdir().unwrap();
        for recursive in [false, true] {
            let mut watch = FileObservation::unbound(root.path(), recursive);
            assert!(!watch.poll(true, false));
            assert!(watch.binding.is_none());
            assert!(watch.poll(true, true));
            assert!(watch.binding.is_some());
        }
    }

    #[tokio::test]
    async fn observation_budget_applies_to_active_keys_and_reuses_leases() {
        let observations = Observations::default();
        let cadence = (Duration::from_secs(1), Duration::from_secs(30));
        let open = |key, value| observations.open(key, 1, cadence, || value, |_, _| {});
        let first = open("first", 1).unwrap();
        let second = open("first", 2).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert!(open("replacement", 3).is_none());
        drop(second);
        assert_eq!(*open("replacement", 3).unwrap(), 3);
        assert!(observations.get(&"first").is_none());
    }
}
