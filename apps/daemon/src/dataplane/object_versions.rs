use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::ops::Bound::{Excluded, Unbounded};

use anyhow::{anyhow, Result};

const REMOVALS_KEPT: usize = 4096;

/// Latest revision of each object and recently removed keys. Queries see
/// current objects, so repeated writes to one key never need replay.
pub(crate) struct ObjectVersions<K> {
    epoch: String,
    revision: u64,
    latest: HashMap<K, u64>,
    order: BTreeMap<u64, K>,
    removals: VecDeque<(u64, K)>,
    floor: u64,
}

impl<K> Default for ObjectVersions<K> {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().simple().to_string(),
            revision: 0,
            latest: HashMap::new(),
            order: BTreeMap::new(),
            removals: VecDeque::new(),
            floor: 0,
        }
    }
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

impl<K: Clone + Eq + Hash> ObjectVersions<K> {
    pub(crate) fn touch(&mut self, key: K) {
        self.revision += 1;
        if let Some(previous) = self.latest.insert(key.clone(), self.revision) {
            self.order.remove(&previous);
        }
        self.order.insert(self.revision, key);
    }

    pub(crate) fn remove(&mut self, key: K) {
        self.revision += 1;
        if let Some(previous) = self.latest.remove(&key) {
            self.order.remove(&previous);
        }
        self.removals.push_back((self.revision, key));
        if self.removals.len() > REMOVALS_KEPT {
            self.floor = self.removals.pop_front().expect("retained removal").0;
        }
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

    pub(crate) fn touched(&self, after: Option<u64>) -> (u64, Option<HashSet<K>>) {
        let touched = after
            .filter(|n| *n >= self.floor && *n <= self.revision)
            .map(|after| {
                self.updated(after)
                    .map(|(_, key)| key)
                    .chain(self.deleted(after, self.revision))
                    .cloned()
                    .collect()
            });
        (self.revision, touched)
    }

    pub(crate) fn page<V>(
        &self,
        since: Option<(&str, u64)>,
        limit: usize,
        contains: impl Fn(&K) -> bool,
        read: impl Fn(&K) -> Option<V>,
    ) -> ChangePage<K, V> {
        let continued = since.filter(|(epoch, revision)| {
            *epoch == self.epoch
                && *revision <= self.revision
                && (*revision == 0 || *revision >= self.floor)
        });
        let after = continued.map_or(0, |(_, revision)| revision);
        let mut entries = self.updated(after).filter(|(_, key)| contains(key));
        let mut through = self.revision;
        let mut listed = HashSet::new();
        let mut changed = Vec::new();
        for (&revision, key) in entries.by_ref().take(limit) {
            through = revision;
            if let Some(value) = read(key) {
                listed.insert(key);
                changed.push(value);
            }
        }
        let complete = entries.next().is_none();
        if complete {
            through = self.revision;
        }
        let removed = if after == 0 {
            Vec::new()
        } else {
            self.deleted(after, through)
                .filter(|key| contains(key) && !listed.contains(key))
                .cloned()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        ChangePage {
            changed,
            removed,
            cursor: format!("{}:{through}", self.epoch),
            complete,
            reset: since.is_some_and(|(_, revision)| revision != 0) && continued.is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_coalesce_and_a_cursor_behind_the_removal_budget_resets() {
        let mut changes = ObjectVersions::default();
        changes.touch(1);
        let begin = changes.page(None, 1, |_| true, |key| Some(*key));
        changes.touch(2);
        changes.touch(1);
        changes.touch(2);
        changes.remove(1);
        let page = changes.page(
            Some(continuation(&begin.cursor).unwrap()),
            1,
            |_| true,
            |key| Some(*key),
        );
        assert_eq!(page.changed, [2]);
        assert_eq!(page.removed, [1]);
        assert!(page.complete && !page.reset);
        assert_eq!(changes.touched(Some(1)).1.unwrap(), HashSet::from([1, 2]));

        for key in 3..=REMOVALS_KEPT + 3 {
            changes.remove(key);
        }
        assert!(changes.touched(Some(1)).1.is_none());
        let reset = changes.page(
            Some(continuation(&begin.cursor).unwrap()),
            1,
            |_| true,
            |key| Some(*key),
        );
        assert!(reset.reset && reset.complete && reset.removed.is_empty());
        assert_eq!(reset.changed, [2]);
    }
}
