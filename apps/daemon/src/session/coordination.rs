//! Bounded, read-only projections published by timer-driven coordinators.
//! The coordinator owns durable obligations. This file is a replaceable view,
//! never an execution lock or a second task state machine.
use crate::dataplane::sync::Projection;
use crate::fs_stamp::{settled, Stamp};
use genehub_proto::SessionCoordinationSummary;
use serde::Deserialize;
use std::io::Read;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    version: u32,
    updated_at_ms: i64,
    #[serde(default)]
    received_at_ms: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    revision: Option<u64>,
    sessions: HashMap<String, SessionCoordinationSummary>,
}
struct Entry {
    checked: Instant,
    snapshot: Option<Snapshot>,
    unavailable: bool,
    stamp: Option<Stamp>,
    stale: bool,
}
type Entries = Mutex<HashMap<PathBuf, Entry>>;

fn entries(source: &Projection) -> Arc<Entries> {
    source.source_entry("session.coordination", Entries::default)
}

/// None means the declared projection is unavailable: all rows in that
/// home require the existing unknown projection, never a complete idle set.
pub(super) fn candidates(source: &Projection, home: &Path) -> Option<Vec<String>> {
    with_entry(source, home, |entry| {
        (!entry.unavailable).then(|| {
            entry
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.sessions.keys().cloned().collect())
                .unwrap_or_default()
        })
    })
}

pub(super) fn read(
    source: &Projection,
    home: &Path,
    session: &str,
) -> Option<SessionCoordinationSummary> {
    with_entry(source, home, |entry| {
        if let Some((snapshot, mut value)) = entry
            .snapshot
            .as_ref()
            .and_then(|snapshot| Some((snapshot, snapshot.sessions.get(session)?.clone())))
        {
            value.updated_at_ms = snapshot.updated_at_ms;
            value.stale = entry.unavailable || entry.stale;
            Some(value)
        } else {
            entry.unavailable.then(|| SessionCoordinationSummary {
                source: "unavailable".into(),
                active: true,
                unknown: 1,
                stale: true,
                ..Default::default()
            })
        }
    })
}

pub(super) fn observe(source: &Projection, home: &Path) {
    let _ = with_entry::<()>(source, home, |_| None);
}

fn with_entry<T>(
    source: &Projection,
    home: &Path,
    project: impl FnOnce(&Entry) -> Option<T>,
) -> Option<T> {
    let path = home.join("session-coordination.json");
    let observations = entries(source);
    let mut cache = observations.lock().ok()?;
    let now = Instant::now();
    let entry = cache.entry(path.clone()).or_insert_with(|| Entry {
        checked: now - Duration::from_secs(3),
        snapshot: None,
        unavailable: false,
        stamp: None,
        stale: false,
    });
    let mut changed = false;
    if now.duration_since(entry.checked) >= Duration::from_secs(2) {
        entry.checked = now;
        let observed = (|| -> anyhow::Result<bool> {
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(
                        entry.snapshot.is_none() && !home.join("coordination-source.json").exists()
                    );
                }
                Err(error) => return Err(error.into()),
            };
            anyhow::ensure!(
                meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 524288,
                "invalid coordination projection"
            );
            let stamp = meta.modified().ok().map(|_| Stamp::of(&meta));
            if !entry.unavailable
                && stamp.is_some()
                && entry.stamp == stamp
                && settled(stamp.as_ref())
            {
                return Ok(true);
            }
            let mut bytes = Vec::new();
            std::fs::File::open(&path)?
                .take(524289)
                .read_to_end(&mut bytes)?;
            anyhow::ensure!(bytes.len() <= 524288, "oversized coordination projection");
            let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(
                snapshot.version == 1
                    && snapshot.sessions.len() <= 4096
                    && snapshot.updated_at_ms > 0,
                "unsupported coordination projection"
            );
            anyhow::ensure!(
                snapshot.sessions.values().all(|s| s.source.len() <= 200
                    && s.task_id.as_ref().is_none_or(|id| id.len() <= 200)),
                "oversized coordination identity"
            );
            if entry.snapshot.as_ref().is_some_and(|old| {
                old.revision.is_some_and(|revision| {
                    old.source != snapshot.source
                        || snapshot.revision.is_none_or(|next| next < revision)
                })
            }) {
                return Ok(false);
            }
            if entry.snapshot.as_ref() != Some(&snapshot) {
                entry.snapshot = Some(snapshot);
                changed = true;
            }
            entry.stamp = stamp;
            Ok(true)
        })();
        let unavailable = !observed.unwrap_or(false);
        changed |= entry.unavailable != unavailable;
        entry.unavailable = unavailable;
    }
    let stale = entry.snapshot.as_ref().is_some_and(|snapshot| {
        super::store::now_ms()
            .saturating_sub(snapshot.received_at_ms.unwrap_or(snapshot.updated_at_ms))
            > 120_000
    });
    changed |= entry.stale != stale;
    entry.stale = stale;
    // Readers cannot observe this entry until its public revision advances.
    if changed {
        source.invalidate();
    }
    project(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_and_rows_share_the_last_verified_coordinator() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session-coordination.json");
        let source = Projection::default();
        let cache = entries(&source);
        let time = super::super::store::now_ms();
        let publish = |source: &str, revision| {
            let row = SessionCoordinationSummary {
                source: source.into(),
                active: true,
                ..Default::default()
            };
            std::fs::write(
                &path,
                serde_json::json!({
                    "version": 1, "source": source, "revision": revision, "updatedAtMs": time,
                    "sessions": {"sample": row}
                })
                .to_string(),
            )
            .unwrap();
            if let Some(entry) = cache.lock().unwrap().get_mut(&path) {
                entry.checked = Instant::now() - Duration::from_secs(3);
            }
        };
        publish("first", 2);
        assert_eq!(candidates(&source, root.path()).unwrap(), ["sample"]);
        assert_eq!(source.revision(), 1);
        assert!(!read(&source, root.path(), "sample").unwrap().stale);
        observe(&source, root.path());
        assert_eq!(source.revision(), 1);

        publish("first", 1);
        assert!(candidates(&source, root.path()).is_none());
        assert!(read(&source, root.path(), "sample").unwrap().stale);
        assert_eq!(source.revision(), 2);
        publish("other", 3);
        assert!(candidates(&source, root.path()).is_none());
        assert_eq!(
            read(&source, root.path(), "sample").unwrap().source,
            "first"
        );
        assert_eq!(source.revision(), 2);

        publish("first", 3);
        observe(&source, root.path());
        assert_eq!(candidates(&source, root.path()).unwrap(), ["sample"]);
        assert!(!read(&source, root.path(), "sample").unwrap().stale);
        assert_eq!(source.revision(), 3);
        cache
            .lock()
            .unwrap()
            .get_mut(&path)
            .unwrap()
            .snapshot
            .as_mut()
            .unwrap()
            .received_at_ms = Some(time - 121_000);
        assert!(read(&source, root.path(), "sample").unwrap().stale);
        observe(&source, root.path());
        assert_eq!(source.revision(), 4);
    }
}
