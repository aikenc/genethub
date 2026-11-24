//! Directory projection on the existing PageCatalog, subscription bus and
//! discovery task. No replay log, message-body cache or execution state here.
use super::*;
use genehub_proto::{CatalogSessionRef, CatalogSessionRow, CatalogWorkspaceRow, SyncBatch, SyncOp};

const MAX_LIVE_BYTES: usize = 16 * (128 * 1024 - 4096);
pub(super) const PUBLISH_QUEUE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct CatalogPublication {
    pub batch: SyncBatch,
    _bytes: Option<tokio::sync::OwnedSemaphorePermit>,
}

pub(super) fn is_active(s: &SessionSummary) -> bool {
    matches!(
        s.status,
        SessionStatus::Running | SessionStatus::Waiting | SessionStatus::Failed
    ) || s.interaction_summary.as_ref().is_some_and(|i| i.count > 0)
        || s.coordination
            .as_ref()
            .is_some_and(|c| c.active || c.pending > 0 || c.ready > 0 || c.unknown > 0 || c.stale)
}
#[derive(Default)]
pub(crate) struct CatalogHints {
    pub sessions: HashMap<CatalogSessionRef, (String, bool)>,
    pub workspaces: HashMap<String, String>,
}

fn key(m: &SessionMeta) -> CatalogSessionRef {
    CatalogSessionRef {
        workspace_id: m.workspace_id.clone(),
        id: m.id.clone(),
    }
}
fn put(parts: &[&str], value: &impl serde::Serialize) -> Result<SyncOp> {
    Ok(SyncOp::Put {
        key: serde_json::to_string(parts)?,
        value: serde_json::to_value(value)?,
    })
}

fn remove(parts: &[&str]) -> SyncOp {
    SyncOp::Remove {
        key: serde_json::to_string(parts).expect("serializable catalog key"),
    }
}

pub(super) fn lean_summary(summary: &mut SessionSummary) {
    summary.lineage = None;
    if let Some(preview) = &mut summary.message_preview {
        if preview.text.chars().count() > 200 {
            preview.text = preview.text.chars().take(200).collect::<String>() + "…";
        }
    }
}

pub(super) fn summary_etag(summary: &SessionSummary) -> Result<String> {
    let mut stable = summary.clone();
    stable.last_activity_at_ms = None;
    lean_summary(&mut stable);
    digest(&stable)
}
fn digest(value: &impl serde::Serialize) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&serde_json::to_value(value)?)?)
    ))
}

impl SessionManager {
    pub(super) async fn activity_metadata(
        &self,
        workspace: Option<&str>,
        strict: bool,
    ) -> Result<Vec<SessionMeta>> {
        let lives: Vec<_> = self.sessions.read().await.values().cloned().collect();
        let mut ids = Vec::new();
        for live in lives {
            let status = *live.status.lock().await;
            if matches!(
                status,
                SessionStatus::Running | SessionStatus::Waiting | SessionStatus::Failed
            ) {
                ids.push(live.meta.lock().await.id.clone());
            }
        }
        self.store.activity_metadata(workspace, &ids, strict).await
    }

    async fn catalog_row(&self, meta: &Arc<SessionMeta>) -> Result<CatalogSessionRow> {
        let mut summary = self.project_meta(meta).await;
        lean_summary(&mut summary);
        let active = is_active(&summary);
        // Token traffic updates the open transcript, not directory revisions.
        Ok(CatalogSessionRow {
            etag: summary_etag(&summary)?,
            summary,
            active,
        })
    }

    pub(crate) fn catalog_wake(&self) -> Arc<tokio::sync::Notify> {
        self.store.catalog_wake()
    }

    /// Called by the already-existing Space discovery task, and before taking
    /// a repair snapshot. Native writers only dirty a key and wake that task.
    pub(crate) async fn refresh_catalog(
        &self,
        workspaces: &crate::workspace::Workspaces,
        refresh_previews: bool,
    ) -> Result<()> {
        // Reconcile even with no browser observer: CLI readers must also see
        // external writers. Do not hold the projection handoff gate while a
        // global file walk is in flight, so cached reads remain independent.
        self.store.reconcile_catalog().await?;
        if self.catalog_updates.receiver_count() == 0 {
            // No observer needs a change history. Cached browsers validate
            // against current content on their next connection.
            self.store.catalog_edit(|p| {
                p.dirty.clear();
                p.removed.clear();
                p.rows.clear();
            });
            return Ok(());
        }
        let _gate = self.catalog_gate.lock().await;
        self.refresh_catalog_locked(workspaces, refresh_previews)
            .await
            .map(|_| ())
    }

    async fn refresh_catalog_locked(
        &self,
        workspaces: &crate::workspace::Workspaces,
        refresh_previews: bool,
    ) -> Result<(
        HashMap<String, Arc<CatalogWorkspaceRow>>,
        HashSet<CatalogSessionRef>,
    )> {
        let active = self.activity_metadata(None, false).await?;
        let active_keys: HashSet<_> = active.iter().map(key).collect();
        let emitting = self.catalog_updates.receiver_count() > 0;
        let (mut keys, removed) = self.store.catalog_edit(|p| {
            let dirty = std::mem::take(&mut p.dirty);
            // Without a directory observer, history need not be projected.
            // A future browser validates just its cached read set.
            let mut keys = if emitting { dirty } else { HashSet::new() };
            keys.extend(
                p.rows
                    .iter()
                    .filter(|(_, (_, active))| *active)
                    .map(|(k, _)| k.clone()),
            );
            (keys, std::mem::take(&mut p.removed))
        });
        keys.extend(active_keys.iter().cloned());
        let mut ops = Vec::new();
        let mut budget = crate::blocking::WorkBudget::new();
        for meta in self.store.catalog_metadata_keys(&keys) {
            budget.checkpoint().await;
            let row = self.catalog_row(&meta).await?;
            if self.store.catalog_accept(&meta, &row) {
                ops.push(put(&["session", &meta.workspace_id, &meta.id], &row)?);
            }
        }
        let present: HashSet<_> = self
            .store
            .catalog_metadata_keys(&removed)
            .iter()
            .map(|m| key(m))
            .collect();
        self.store.catalog_edit(|p| {
            for removed in removed.difference(&present) {
                p.rows.remove(removed);
                ops.push(remove(&["session", &removed.workspace_id, &removed.id]));
            }
        });
        let spaces = workspaces.catalog_rows(refresh_previews).await?;
        let errors = self.store.catalog_scope_errors();
        let errors_hash = digest(&errors)?;
        let (changed, removed, errors_changed) = self.store.catalog_edit(|p| {
            let mut changed = Vec::new();
            for (id, row) in &spaces {
                if p.workspaces.get(id) != Some(&row.etag) {
                    changed.push(row.clone());
                    p.workspaces.insert(id.clone(), row.etag.clone());
                }
            }
            let mut removed = Vec::new();
            p.workspaces.retain(|id, _| {
                let present = spaces.contains_key(id);
                if !present {
                    removed.push(id.clone());
                }
                present
            });
            let errors_changed = p.errors != errors_hash;
            p.errors = errors_hash;
            (changed, removed, errors_changed)
        });
        for row in changed {
            budget.checkpoint().await;
            ops.push(put(&["workspace", &row.workspace.id], row.as_ref())?);
        }
        for id in removed {
            ops.push(remove(&["workspace", &id]));
        }
        if errors_changed {
            ops.push(put(&["errors"], &errors)?);
        }
        if !ops.is_empty() {
            let previous = self.store.catalog_edit(|p| {
                p.revision += 1;
                p.revision - 1
            });
            if emitting {
                let mut batch = SyncBatch {
                    version: (previous + 1).to_string(),
                    base_version: Some(previous.to_string()),
                    reset: false,
                    complete: true,
                    ops,
                };
                let size = crate::dataplane::sync_publication::encoded_len(&batch)?;
                let permit = (size <= MAX_LIVE_BYTES)
                    .then(|| {
                        self.catalog_publish_bytes
                            .clone()
                            .try_acquire_many_owned(size as u32)
                            .ok()
                    })
                    .flatten();
                if permit.is_none() {
                    batch.reset = true;
                    batch.ops.clear();
                }
                let _ = self.catalog_updates.send(Arc::new(CatalogPublication {
                    batch,
                    _bytes: permit,
                }));
            }
        }
        Ok((spaces, active_keys))
    }

    /// Subscribe before the snapshot handoff. Cached row hashes allow browser
    /// restarts to repair from current data, including deletions, without a log.
    pub(crate) async fn catalog_sync(
        &self,
        workspaces: &crate::workspace::Workspaces,
        CatalogHints {
            sessions: known,
            workspaces: known_spaces,
        }: CatalogHints,
    ) -> Result<(SyncBatch, broadcast::Receiver<Arc<CatalogPublication>>)> {
        anyhow::ensure!(
            known.len() <= 12_000 && known_spaces.len() <= 4096,
            "directory capacity: cached read set is too large"
        );
        anyhow::ensure!(
            known.iter().all(|(key, (etag, _))| key.id.len() <= 200
                && key.workspace_id.len() <= 200
                && etag.len() <= 64)
                && known_spaces
                    .iter()
                    .all(|(id, etag)| id.len() <= 200 && etag.len() <= 64),
            "invalid directory cache reference"
        );
        let _gate = self.catalog_gate.lock().await;
        let cold = self.catalog_updates.receiver_count() == 0;
        let (spaces, active) = self.refresh_catalog_locked(workspaces, cold).await?;
        let receiver = self.catalog_updates.subscribe();
        let revision = self.store.catalog_edit(|p| p.revision);
        let mut keys = active;
        keys.extend(known.keys().cloned());
        let metadata = self.store.catalog_metadata_keys(&keys);
        let present: HashSet<_> = metadata.iter().map(|m| key(m)).collect();
        let errors = self.store.catalog_scope_errors();
        let mut ops = vec![put(&["errors"], &errors)?];
        let mut budget = crate::blocking::WorkBudget::new();
        for meta in metadata {
            budget.checkpoint().await;
            let row = self.catalog_row(&meta).await?;
            let reference = key(&meta);
            match known.get(&reference) {
                Some((etag, active)) if etag == &row.etag => {
                    if *active != row.active {
                        ops.push(put(&["active", &meta.workspace_id, &meta.id], &row.active)?);
                    }
                }
                _ => ops.push(put(&["session", &meta.workspace_id, &meta.id], &row)?),
            }
        }
        for key in known.keys().filter(|key| !present.contains(*key)) {
            if !errors.iter().any(|error| {
                error
                    .workspace_id
                    .as_ref()
                    .is_none_or(|id| id == &key.workspace_id)
            }) {
                ops.push(remove(&["session", &key.workspace_id, &key.id]));
            }
        }
        let mut updated: Vec<_> = spaces
            .values()
            .filter(|row| known_spaces.get(&row.workspace.id) != Some(&row.etag))
            .collect();
        updated.sort_by(|a, b| a.workspace.name.cmp(&b.workspace.name));
        for row in updated {
            ops.push(put(&["workspace", &row.workspace.id], row.as_ref())?);
        }
        for id in known_spaces.keys().filter(|id| !spaces.contains_key(*id)) {
            ops.push(remove(&["workspace", id]));
        }
        Ok((
            SyncBatch {
                version: revision.to_string(),
                base_version: None,
                reset: false,
                complete: true,
                ops,
            },
            receiver,
        ))
    }
}
