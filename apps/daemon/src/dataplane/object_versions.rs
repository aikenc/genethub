use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, Weak};

use super::sync::{take_page, Projection};
use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};

const REMOVALS_KEPT: usize = 4096;

pub(crate) fn object_version(value: &impl serde::Serialize) -> Result<String> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &serde_json::to_value(value)?)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Published objects with a revision index and bounded deletion history.
/// Repeated writes replace the current object instead of retaining events.
pub(crate) struct ObjectRows<K, S, V> {
    epoch: String,
    revision: u64,
    latest: HashMap<K, (u64, S, V)>,
    order: BTreeMap<u64, K>,
    sorted: BTreeMap<S, K>,
    removals: VecDeque<(u64, K)>,
    watchers: HashMap<K, Weak<super::sync::ProjectionState>>,
    floor: u64,
}

/// A typed handle to one row set owned by the shared dataplane. Locking and
/// row operations stay in the framework; domain adapters compose owned results
/// with their physical-source and authorization facts.
#[derive(Clone)]
pub(crate) struct ObjectView<K, S, V> {
    rows: std::sync::Arc<std::sync::Mutex<ObjectRows<K, S, V>>>,
}

impl<K, S, V> ObjectView<K, S, V> {
    pub(crate) fn new(rows: std::sync::Arc<std::sync::Mutex<ObjectRows<K, S, V>>>) -> Self {
        Self { rows }
    }
}

impl<K: Clone + Eq + Hash, S: Clone + Ord, V: Clone> ObjectView<K, S, V> {
    pub(crate) fn read<R>(&self, read: impl FnOnce(&ObjectRows<K, S, V>) -> R) -> R {
        read(&self.rows.lock().expect("object view rows"))
    }

    pub(crate) fn revision(&self) -> u64 {
        self.read(|rows| rows.revision)
    }

    fn write<R>(&self, write: impl FnOnce(&mut ObjectRows<K, S, V>) -> R) -> R {
        write(&mut self.rows.lock().expect("object view rows"))
    }

    pub(crate) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.read(|rows| rows.get(key).cloned())
    }

    /// Select an ordered set of rows from one view revision.
    pub(crate) fn select(&self, keys: &[K], accepts: impl Fn(&V) -> bool) -> Vec<V> {
        self.read(|rows| {
            keys.iter()
                .filter_map(|key| rows.get(key))
                .filter(|row| accepts(row))
                .cloned()
                .collect()
        })
    }

    pub(crate) fn source(&self, key: K) -> Projection {
        self.write(|rows| rows.source(key))
    }

    /// A commit publishes the sources it already holds after all installs.
    pub(crate) fn put_in_commit(&self, key: K, sort: S, value: V, sources: &[&Projection]) {
        self.write(|rows| rows.put_in_commit(key, sort, value, sources));
    }

    pub(crate) fn remove(&self, key: K) -> Option<V> {
        self.write(|rows| rows.remove(key))
    }

    pub(crate) fn edit<R>(&self, key: &K, edit: impl FnOnce(&mut V) -> R) -> Option<R> {
        self.write(|rows| rows.edit(key).map(edit))
    }

    pub(crate) fn ordered(&self) -> std::vec::IntoIter<V> {
        self.read(|rows| rows.ordered().cloned().collect::<Vec<_>>().into_iter())
    }

    pub(crate) fn evict(&self, key: &K) {
        self.write(|rows| rows.evict(key));
    }
}

impl<K: Clone + Eq + Hash, V: Clone> ObjectView<K, u64, V> {
    pub(crate) fn append(&self, key: K, value: V) {
        self.write(|rows| rows.append(key, value));
    }

    /// Replace a source's in-memory rows as one view operation during initial
    /// hydration. Existing query cursors are invalidated with a fresh epoch.
    pub(crate) fn replace_all(&self, values: impl IntoIterator<Item = (K, V)>) {
        self.write(|rows| rows.replace_all(values));
    }
}

impl<K, S, V> Default for ObjectRows<K, S, V> {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().simple().to_string(),
            revision: 0,
            latest: HashMap::new(),
            order: BTreeMap::new(),
            sorted: BTreeMap::new(),
            removals: VecDeque::new(),
            watchers: HashMap::new(),
            floor: 0,
        }
    }
}

pub(crate) struct ObjectWindow<V> {
    pub(crate) revision: u64,
    pub(crate) rows: Vec<V>,
    pub(crate) retained: Vec<String>,
}

pub(crate) struct ChangePage<K, V> {
    pub(crate) changed: Vec<V>,
    pub(crate) removed: Vec<K>,
    pub(crate) cursor: String,
    pub(crate) complete: bool,
    pub(crate) reset: bool,
}

pub(crate) fn continuation(raw: &str) -> Result<(&str, u64)> {
    raw.split_once(':')
        .and_then(|(epoch, revision)| Some((epoch, revision.parse().ok()?)))
        .ok_or_else(|| anyhow!("invalid session changes cursor"))
}

impl<K: Clone + Eq + Hash, S: Clone + Ord, V: Clone> ObjectRows<K, S, V> {
    pub(crate) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.latest.get(key).map(|(_, _, value)| value)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.latest.len()
    }

    pub(crate) fn sort_key<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&S>
    where
        K: Borrow<Q>,
    {
        self.latest.get(key).map(|(_, sort, _)| sort)
    }

    pub(crate) fn source(&mut self, key: K) -> Projection {
        Projection(crate::blocking::shared_entry(&mut self.watchers, key))
    }

    fn publish(&self, key: &K, sources: &[&Projection]) {
        if let Some(state) = self.watchers.get(key).and_then(Weak::upgrade) {
            if !sources.iter().any(|source| Arc::ptr_eq(&source.0, &state)) {
                Projection(state).advance(true);
            }
        }
    }

    /// The source supplies a unique sort key, including the object's stable identity.
    pub(crate) fn put(&mut self, key: K, sort: S, value: V) {
        self.put_in_commit(key, sort, value, &[]);
    }

    fn put_in_commit(&mut self, key: K, sort: S, value: V, sources: &[&Projection]) {
        self.revision += 1;
        if let Some((previous, old_sort, _)) = self
            .latest
            .insert(key.clone(), (self.revision, sort.clone(), value))
        {
            self.order.remove(&previous);
            self.sorted.remove(&old_sort);
        }
        self.sorted.insert(sort, key.clone());
        self.order.insert(self.revision, key.clone());
        self.publish(&key, sources);
    }

    pub(crate) fn edit(&mut self, key: &K) -> Option<&mut V> {
        let (revision, _, value) = self.latest.get_mut(key)?;
        self.revision += 1;
        self.order.remove(revision);
        self.order.insert(self.revision, key.clone());
        *revision = self.revision;
        Some(value)
    }

    pub(crate) fn ordered(&self) -> impl DoubleEndedIterator<Item = &V> + Clone {
        self.window(None).rev()
    }

    pub(crate) fn window(&self, before: Option<S>) -> impl DoubleEndedIterator<Item = &V> + Clone {
        let end = before.map(Excluded).unwrap_or(Unbounded);
        self.sorted
            .range((Unbounded, end))
            .rev()
            .map(|(_, key)| &self.latest[key].2)
    }

    pub(crate) fn newest_subset(&self, keys: &HashSet<K>) -> Vec<V> {
        let mut rows: Vec<_> = keys.iter().filter_map(|key| self.latest.get(key)).collect();
        rows.sort_unstable_by(|(_, left, _), (_, right, _)| right.cmp(left));
        rows.into_iter()
            .map(|(_, _, value)| value.clone())
            .collect()
    }

    pub(crate) fn remove(&mut self, key: K) -> Option<V> {
        self.revision += 1;
        let previous = self.evict(&key);
        self.publish(&key, &[]);
        self.removals.push_back((self.revision, key));
        if self.removals.len() > REMOVALS_KEPT {
            self.floor = self.removals.pop_front().expect("retained removal").0;
        }
        previous
    }

    /// Drops a transient value that never entered a persistent change stream.
    pub(crate) fn evict(&mut self, key: &K) -> Option<V> {
        let (previous, sort, value) = self.latest.remove(key)?;
        self.order.remove(&previous);
        self.sorted.remove(&sort);
        Some(value)
    }

    fn updated(&self, after: u64) -> impl Iterator<Item = (&u64, &K)> {
        self.order.range((Excluded(after), Unbounded))
    }

    fn deleted(&self, after: u64, through: u64) -> impl Iterator<Item = &K> {
        self.removals
            .iter()
            .rev()
            .skip_while(move |(revision, _)| *revision > through)
            .take_while(move |(revision, _)| *revision > after)
            .map(|(_, key)| key)
    }

    /// Select required and changed objects at one confirmed index revision.
    pub(crate) fn observe_window(
        &self,
        after: Option<u64>,
        known: Vec<(&str, K, bool)>,
        mut wanted: HashSet<K>,
        uncertain: impl Fn(&K) -> bool,
    ) -> ObjectWindow<V> {
        let after = after.filter(|n| (self.floor..=self.revision).contains(n));
        if let Some(after) = after {
            wanted.extend(
                self.updated(after)
                    .map(|(_, key)| key)
                    .chain(self.deleted(after, self.revision))
                    .cloned(),
            );
        }
        let mut retained = Vec::new();
        for (raw, key, active) in known {
            if active || after.is_none() {
                wanted.insert(key.clone());
            }
            if !wanted.contains(&key) || uncertain(&key) {
                retained.push(raw.to_owned());
            }
        }
        let rows = wanted
            .iter()
            .filter_map(|key| self.get(key).cloned())
            .collect();
        ObjectWindow {
            revision: self.revision,
            rows,
            retained,
        }
    }

    pub(crate) fn page(
        &self,
        since: Option<(&str, u64)>,
        limit: usize,
        contains: impl Fn(&K) -> bool,
    ) -> ChangePage<K, V> {
        let continued = since.filter(|(epoch, revision)| {
            *epoch == self.epoch
                && *revision <= self.revision
                && (*revision == 0 || *revision >= self.floor)
        });
        let after = continued.map_or(0, |(_, revision)| revision);
        let mut through = self.revision;
        let (changed, more) = take_page(
            self.updated(after).filter(|(_, key)| contains(key)),
            limit,
            |_| false,
            |(&revision, key)| {
                through = revision;
                self.latest[key].2.clone()
            },
        );
        if !more {
            through = self.revision;
        }
        let removed = if after == 0 {
            Vec::new()
        } else {
            self.deleted(after, through)
                .filter(|key| {
                    contains(key)
                        && self
                            .latest
                            .get(*key)
                            .is_none_or(|(rev, _, _)| *rev > through)
                })
                .cloned()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        ChangePage {
            changed,
            removed,
            cursor: format!("{}:{through}", self.epoch),
            complete: !more,
            reset: since.is_some_and(|(_, revision)| revision != 0) && continued.is_none(),
        }
    }
}

impl<K: Clone + Eq + Hash, V: Clone> ObjectRows<K, u64, V> {
    /// Updates an existing object in place in the original insertion order.
    pub(crate) fn append(&mut self, key: K, value: V) {
        let position = self.sort_key(&key).copied().unwrap_or(self.revision);
        self.put(key, position, value);
    }

    fn replace_all(&mut self, values: impl IntoIterator<Item = (K, V)>) {
        self.epoch = uuid::Uuid::new_v4().simple().to_string();
        self.revision = 0;
        self.latest.clear();
        self.order.clear();
        self.sorted.clear();
        self.removals.clear();
        self.floor = 0;
        for (key, value) in values {
            self.append(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmation_window_retains_unreadable_and_unrequested_keys() {
        let mut rows = ObjectRows::default();
        rows.put("unchanged", 1, "same");
        rows.put("changed", 2, "old");
        rows.put("removed", 3, "gone");
        rows.put("unreadable", 4, "hidden");
        let after = rows.revision;
        rows.put("changed", 2, "new");
        rows.remove("removed");
        rows.remove("unreadable");
        let known = ["unchanged", "changed", "removed", "unreadable"]
            .map(|key| (key, key, false))
            .to_vec();
        let window = rows.observe_window(Some(after), known, HashSet::new(), |key| {
            *key == "unreadable"
        });
        assert_eq!(window.revision, rows.revision);
        assert_eq!(window.rows, ["new"]);
        assert_eq!(window.retained, ["unchanged", "unreadable"]);
    }

    #[test]
    fn failed_persistence_leaves_both_confirmed_projections_unchanged() {
        let mut rows = ObjectRows::default();
        let source = rows.source("session");
        let remaining = source.clone();
        drop(source);
        let source = rows.source("session");
        let unrelated = rows.source("another-session");
        let directory = Projection::default();
        let workspace = Projection::with_dependent(&directory);
        workspace
            .commit_confirmed(
                || Ok::<_, anyhow::Error>("old"),
                |title| rows.put("session", 1, title),
            )
            .unwrap();
        assert_eq!((source.revision(), directory.revision()), (1, 1));
        assert_eq!(remaining.revision(), 1);
        assert_eq!(unrelated.revision(), 0);

        workspace.confirm_observation(|| false);
        let failed = workspace.commit_confirmed(
            || Err(anyhow!("disk full")),
            |title| rows.put("session", 2, title),
        );
        assert!(failed.is_err());
        assert_eq!(rows.get("session"), Some(&"old"));
        assert_eq!(workspace.revision(), 1);
        assert_eq!((source.revision(), directory.revision()), (1, 1));

        Projection::commit_confirmed_many(
            &[&workspace, &directory],
            || Ok::<_, anyhow::Error>("new"),
            |title| rows.put("session", 2, title),
        )
        .unwrap();
        assert_eq!(rows.get("session"), Some(&"new"));
        assert_eq!(workspace.revision(), 2);
        assert_eq!((source.revision(), directory.revision()), (2, 2));
    }

    #[test]
    fn a_stale_snapshot_cannot_overwrite_a_newer_confirmed_object() {
        let source = Projection::default();
        let durable = std::sync::Mutex::new(None);
        source
            .commit_confirmed(
                || Ok::<_, anyhow::Error>("new"),
                |value| *durable.lock().unwrap() = Some(value),
            )
            .unwrap();
        let mut watch = source.subscribe();
        let mut wrote = false;
        let committed = source
            .commit_if_current(
                0,
                || {
                    wrote = true;
                    Ok("stale")
                },
                |value| *durable.lock().unwrap() = Some(value),
            )
            .unwrap();
        assert_eq!(committed, None);
        assert!(!wrote, "stale persistence must not run");
        assert_eq!(source.revision(), 1);
        assert_eq!(*durable.lock().unwrap(), Some("new"));
        assert!(!watch.has_changed().unwrap());

        let failed = source.commit_if_current(
            1,
            || Err(anyhow!("disk full")),
            |value| *durable.lock().unwrap() = Some(value),
        );
        assert!(failed.is_err());
        assert!(!watch.has_changed().unwrap());
        assert_eq!(*durable.lock().unwrap(), Some("new"));

        let committed = source
            .commit_if_current(
                1,
                || Ok("confirmed"),
                |value| *durable.lock().unwrap() = Some(value),
            )
            .unwrap();
        assert_eq!(committed, Some(2));
        assert!(watch.has_changed().unwrap());
        assert_eq!(*watch.borrow_and_update(), 2);
        source.invalidate();
        assert_eq!(
            source
                .commit_if_current(
                    committed.unwrap(),
                    || -> Result<()> { panic!("stale write") },
                    |_| {}
                )
                .unwrap(),
            None
        );

        Projection::commit_confirmed_many(
            &[&source],
            || {
                Projection::confirm_write(
                    || Err(anyhow!("write outcome uncertain")),
                    |_| Ok(Some("recovered")),
                )
            },
            |value| *durable.lock().unwrap() = Some(value),
        )
        .unwrap();
        assert_eq!(*watch.borrow_and_update(), 4);
        assert_eq!(*durable.lock().unwrap(), Some("recovered"));
    }

    #[test]
    fn ordered_window_replaces_old_sort_keys_and_deletes_current_rows() {
        let mut rows = ObjectRows::default();
        rows.put("first", 10, "old");
        rows.put("second", 20, "second");
        rows.put("first", 30, "new");
        rows.edit(&"second");
        assert_eq!(
            rows.window(None).copied().collect::<Vec<_>>(),
            ["new", "second"]
        );
        assert_eq!(
            rows.window(Some(30)).copied().collect::<Vec<_>>(),
            ["second"]
        );
        rows.remove("second");
        assert_eq!(rows.window(None).copied().collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn updates_keep_the_insert_position_and_transient_rows_leave_no_removal() {
        let mut rows = ObjectRows::default();
        rows.append("prompt", "original");
        rows.append("assistant", "partial");
        rows.append("prompt", "updated");
        *rows.edit(&"assistant").unwrap() = "complete";

        assert_eq!(
            rows.ordered().copied().collect::<Vec<_>>(),
            ["updated", "complete"]
        );
        let current = rows.page(None, 10, |_| true);
        rows.append("tool", "transient");
        rows.evict(&"tool");
        let resumed = rows.page(Some(continuation(&current.cursor).unwrap()), 10, |_| true);
        assert!(resumed.changed.is_empty() && resumed.removed.is_empty());
    }

    #[test]
    fn change_page_cursor_stops_before_the_next_matching_row() {
        let mut rows = ObjectRows::default();
        rows.put(1, 10, "first");
        rows.put(2, 20, "hidden");
        rows.put(3, 30, "next");
        let first = rows.page(None, 1, |key| *key != 2);
        assert_eq!(first.changed, ["first"]);
        assert!(!first.complete);
        let next = rows.page(Some(continuation(&first.cursor).unwrap()), 1, |key| {
            *key != 2
        });
        assert_eq!(next.changed, ["next"]);
        assert!(next.complete && !next.reset);
    }

    #[test]
    fn changes_coalesce_and_a_cursor_behind_the_removal_budget_resets() {
        let mut changes = ObjectRows::default();
        changes.put(1, 10, 1);
        let begin = changes.page(None, 1, |_| true);
        changes.put(2, 20, 2);
        changes.edit(&1);
        changes.edit(&2);
        changes.remove(1);
        let page = changes.page(Some(continuation(&begin.cursor).unwrap()), 1, |_| true);
        assert_eq!(page.changed, [2]);
        assert_eq!(page.removed, [1]);
        assert!(page.complete && !page.reset);
        let window =
            changes.observe_window(Some(1), vec![("1", 1, false)], HashSet::new(), |_| false);
        assert_eq!(window.rows, [2]);
        assert!(window.retained.is_empty());

        for key in 3..=REMOVALS_KEPT + 3 {
            changes.remove(key);
        }
        let window =
            changes.observe_window(Some(1), vec![("2", 2, false)], HashSet::new(), |_| false);
        assert_eq!(window.rows, [2]);
        assert!(window.retained.is_empty());
        let reset = changes.page(Some(continuation(&begin.cursor).unwrap()), 1, |_| true);
        assert!(reset.reset && reset.complete && reset.removed.is_empty());
        assert_eq!(reset.changed, [2]);
    }
}
