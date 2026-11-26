//! Where slow work goes.
//!
//! Two tools, because there are two kinds of slow. Bounded work is offloaded
//! ([`run`]): native has a blocking pool, and wasip2 has none, so there it runs
//! inline — `tokio::task::spawn_blocking` panics on that target. Work whose
//! size the user chooses is written as steps instead, with [`breathe`] between
//! them, because a guest has nowhere to put it.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result};

/// Reuse an overlapping operation without keeping it alive for the map.
pub(crate) fn shared_entry<K: Eq + Hash, V: Default>(
    entries: &mut HashMap<K, Weak<V>>, key: K,
) -> Arc<V> {
    if let Some(entry) = entries.get(&key).and_then(Weak::upgrade) {
        return entry;
    }
    entries.retain(|_, entry| entry.strong_count() > 0);
    let entry = Arc::new(V::default());
    entries.insert(key, Arc::downgrade(&entry));
    entry
}

/// Only overlapping reads share a result. Weak entries retain neither a
/// snapshot nor a running task after the last caller leaves. OnceCell lets a
/// surviving caller retry if the initializer fails or is cancelled.
pub(crate) type InFlightReads<K, V> = Mutex<HashMap<K, Weak<tokio::sync::OnceCell<V>>>>;

pub(crate) async fn coalesce<K, V, F, Fut>(
    reads: &InFlightReads<K, V>,
    key: K,
    read: F,
) -> Result<V>
where
    K: Eq + Hash,
    V: Clone,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<V>>,
{
    let cell = {
        let mut reads = reads
            .lock()
            .map_err(|_| anyhow::anyhow!("in-flight reads lock was poisoned"))?;
        shared_entry(&mut reads, key)
    };
    cell.get_or_try_init(read).await.cloned()
}

/// Gives the scheduler its turn between the steps of a long job.
///
/// The guest has no pool to move work to and no second thread to run it on:
/// Wasmtime runs the whole component on one fiber, so a loop that never awaits
/// holds every session the daemon is serving until it ends. Work whose size the
/// user chooses — reading a file, walking a project — therefore has to be
/// written as steps with this between them, and [`run`] is left for the small,
/// bounded work it can still swallow whole.
///
/// Native yields too rather than keeping a second shape of the same code. It
/// costs a scheduler hop and buys the same fairness there.
pub async fn breathe() {
    tokio::task::yield_now().await;
}

/// A soft cooperative budget for loops whose size comes from user data.
/// Reset after resumption: scheduler wait does not consume the next work slice.
/// A single filesystem operation still has to return before we can yield.
pub(crate) struct WorkBudget {
    since: std::time::Instant,
}

impl WorkBudget {
    pub(crate) fn new() -> Self {
        Self {
            since: std::time::Instant::now(),
        }
    }

    pub(crate) async fn checkpoint(&mut self) -> std::time::Duration {
        if self.since.elapsed() < std::time::Duration::from_millis(4) {
            return std::time::Duration::ZERO;
        }
        let yielding = std::time::Instant::now();
        breathe().await;
        let waited = yielding.elapsed();
        self.since = std::time::Instant::now();
        waited
    }
}

/// Short, bounded work: a stat, a small write, a directory listing.
pub async fn run<F, T>(work: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(not(target_family = "wasm"))]
    {
        tokio::task::spawn_blocking(work)
            .await
            .context("joining blocking work")
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(work())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_weak_entry_shares_only_the_current_holders() {
        let mut entries = HashMap::<_, Weak<Mutex<Vec<i32>>>>::new();
        let first = shared_entry(&mut entries, "home");
        first.lock().unwrap().push(7);
        let same = shared_entry(&mut entries, "home");
        assert!(Arc::ptr_eq(&first, &same));
        assert_eq!(*same.lock().unwrap(), vec![7]);
        let first_lifetime = Arc::downgrade(&first);
        drop((first, same));
        assert!(first_lifetime.upgrade().is_none());
        let fresh = shared_entry(&mut entries, "home");
        assert!(fresh.lock().unwrap().is_empty());
    }
}
