use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Weak};

use anyhow::Result;
use genehub_proto::{
    CatalogSessionRow, ErrorCode, SessionPageRequest, SessionPageResult, SessionSummary, SyncBatch,
    SyncOp, SyncRead,
};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use super::endpoint::{require_request, send_error, send_error_at, PeerServices, ServerStream};
use super::object_versions::{continuation, ChangePage, ObjectRows};
use super::sync_publication::prepare_frames;
use crate::authz::StreamMethod;

pub(crate) const FOREIGN_CURSOR: &str =
    "use an unchanged nextCursor returned by session list on this machine";
pub(crate) const ACTIVITY_PAGE_CHANGED: &str = "activity changed; restart activity pages";

pub(crate) fn encode_cursor(value: impl serde::Serialize) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&value).expect("serializable paging cursor"))
}

pub(crate) fn decode_cursor<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SourceCursor<T> {
    version: u8,
    machine_id: T,
    fingerprint: T,
    cursor: T,
}

/// One confirmed read revision and the durable cursor identity that issued it.
#[derive(Clone)]
pub(crate) struct SourceRead<'a> {
    revision: u64,
    machine_id: &'a str,
    fingerprint: Arc<str>,
}

impl SourceRead<'_> {
    pub(crate) fn decode(&self, raw: Option<&str>) -> Result<Option<String>> {
        let Some(raw) = raw else { return Ok(None) };
        let foreign = || anyhow::anyhow!(FOREIGN_CURSOR);
        let cursor: SourceCursor<String> = decode_cursor(raw).map_err(|_| foreign())?;
        (cursor.version == 1
            && cursor.machine_id == self.machine_id
            && cursor.fingerprint == *self.fingerprint)
            .then_some(Some(cursor.cursor))
            .ok_or_else(foreign)
    }

    pub(crate) fn encode(&self, cursor: &str) -> String {
        encode_cursor(SourceCursor {
            version: 1,
            machine_id: self.machine_id,
            fingerprint: &self.fingerprint,
            cursor,
        })
    }

    /// A foreign continuation restarts the view. A malformed local continuation
    /// still fails, so callers cannot mistake a broken token for a valid cut.
    pub(crate) async fn changes<K, V>(
        &self,
        since: Option<&str>,
        select: impl AsyncFnOnce(Option<(&str, u64)>) -> Result<ChangePage<K, V>>,
    ) -> Result<ChangePage<K, V>> {
        let resumed = self.decode(since).unwrap_or_default();
        let mut page = select(resumed.as_deref().map(continuation).transpose()?).await?;
        page.cursor = self.encode(&page.cursor);
        page.reset |= since.is_some() && resumed.is_none();
        Ok(page)
    }

    #[cfg(test)]
    pub(crate) fn test_source(machine_id: &str) -> SourceRead<'_> {
        SourceRead {
            revision: 0,
            machine_id,
            fingerprint: "test-key".into(),
        }
    }

    pub(crate) fn page(
        &self,
        request: &SessionPageRequest,
        include_archived: bool,
        mut rows: Vec<CatalogSessionRow>,
        next_cursor: Option<String>,
    ) -> Result<SessionPageResult> {
        let etag = super::object_versions::object_version(&(
            &request.workspace_id,
            include_archived,
            &next_cursor,
            rows.iter()
                .map(|row| (&row.summary.id, &row.version))
                .collect::<Vec<_>>(),
        ))?;
        let not_modified = request.if_none_match.as_ref() == Some(&etag);
        if not_modified {
            rows.clear();
        }
        Ok(SessionPageResult {
            workspace_id: request.workspace_id.clone(),
            etag: Some(etag),
            not_modified: Some(not_modified),
            catalog_revision: Some(self.revision),
            rows,
            next_cursor: next_cursor.map(|raw| self.encode(&raw)),
            error: None,
        })
    }

    pub(crate) fn directory(&self, cursor: u64) -> Snapshot {
        Snapshot {
            cursor: Some(cursor),
            version: Some(self.revision.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionPageScope {
    workspace: Option<String>,
    archived: bool,
    #[serde(default)]
    active_only: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionPageAnchor {
    version: u8,
    #[serde(flatten)]
    scope: SessionPageScope,
    activity_revision: Option<String>,
    at: i64,
    id: String,
    owner: String,
}

impl SessionPageAnchor {
    pub(crate) fn order(&self) -> (i64, String, String) {
        (self.at, self.id.clone(), self.owner.clone())
    }

    fn includes(&self, position: (i64, &str, &str)) -> bool {
        position < (self.at, self.id.as_str(), self.owner.as_str())
    }
}

impl SessionPageScope {
    pub(crate) fn new(workspace: Option<String>, archived: bool, active_only: bool) -> Self {
        Self {
            workspace,
            archived,
            active_only,
        }
    }

    pub(crate) fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    pub(crate) fn includes(&self, workspace: &str, archived: bool) -> bool {
        self.workspace().is_none_or(|scope| scope == workspace) && (self.archived || !archived)
    }

    pub(crate) fn decode(&self, raw: Option<&str>) -> Result<Option<SessionPageAnchor>> {
        raw.map(|raw| {
            anyhow::ensure!(raw.len() <= 2048, "invalid page cursor");
            let cursor: SessionPageAnchor = decode_cursor(raw)?;
            anyhow::ensure!(
                cursor.version == 1 && cursor.scope == *self,
                "page cursor does not match query"
            );
            Ok(cursor)
        })
        .transpose()
    }

    /// Continue only within the same ordered active membership cut.
    pub(crate) fn activity_page(
        &self,
        items: Vec<SessionSummary>,
        before: Option<&SessionPageAnchor>,
        limit: usize,
    ) -> Result<(Vec<SessionSummary>, Option<String>)> {
        fn order(row: &SessionSummary) -> (i64, &str, &str) {
            (row.updated_at_ms, &row.id, &row.workspace_id)
        }
        let digest = super::object_versions::object_version(
            &items
                .iter()
                .map(|row| (&row.id, &row.workspace_id, row.updated_at_ms))
                .collect::<Vec<_>>(),
        )?;
        let expected = before.and_then(|cursor| cursor.activity_revision.as_deref());
        if before.is_some() && expected != Some(&digest) {
            if crate::diagnostics::read::failure_allowed("activity_page_changed") {
                tracing::warn!(
                    event = "session_activity_page_changed",
                    scope_key = self.workspace().map(crate::diagnostics::read::key),
                    expected_revision = expected,
                    actual_revision = digest.as_str(),
                    selected_count = items.len(),
                    "activity changed between pages; restart the complete read"
                );
            }
            anyhow::bail!(ACTIVITY_PAGE_CHANGED);
        }
        let continued = items
            .into_iter()
            .filter(|item| before.is_none_or(|cursor| cursor.includes(order(item))));
        let (page, next) = self.page(continued, limit, Some(digest), order);
        tracing::debug!(
            event = "session_activity_page_served",
            continuation = before.is_some(),
            more = next.is_some(),
            rows = page.len(),
            "activity page prepared"
        );
        Ok((page, next))
    }

    pub(crate) fn page<T>(
        &self,
        items: impl IntoIterator<Item = T>,
        limit: usize,
        activity_revision: Option<String>,
        order: impl FnOnce(&T) -> (i64, &str, &str),
    ) -> (Vec<T>, Option<String>) {
        let (items, more) = take_page(items.into_iter(), limit, |_| false, std::convert::identity);
        let cursor = items.last().filter(|_| more).map(|last| {
            let (at, id, owner) = order(last);
            encode_cursor(SessionPageAnchor {
                version: 1,
                scope: self.clone(),
                activity_revision,
                at,
                id: id.to_owned(),
                owner: owner.to_owned(),
            })
        });
        (items, cursor)
    }
}

/// Take an ordered page, including a domain boundary row if reached.
pub(crate) fn take_page<T, R>(
    mut rows: impl Iterator<Item = T>,
    limit: usize,
    stop_after: impl Fn(&T) -> bool,
    mut project: impl FnMut(T) -> R,
) -> (Vec<R>, bool) {
    let mut page = Vec::new();
    for row in rows.by_ref().take(limit) {
        let stop = stop_after(&row);
        page.push(project(row));
        if stop {
            break;
        }
    }
    (page, rows.next().is_some())
}

pub(crate) fn before_page<T: Clone>(
    items: &[T],
    cursor: Option<&str>,
    limit: u32,
) -> Result<(Vec<T>, Option<String>)> {
    let len = items.len();
    let end = match cursor {
        None => len,
        Some(cursor) => cursor
            .strip_prefix("before:")
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid trunk cursor"))?
            .min(len),
    };
    let first = end.saturating_sub(limit.clamp(1, 100) as usize);
    Ok((
        items[first..end].to_vec(),
        (first > 0).then(|| format!("before:{first}")),
    ))
}

pub(super) type Objects = BTreeMap<String, Value>;

/// Version, change stream and commit fence for one source of objects.
#[derive(Clone, Default)]
pub(crate) struct Projection(pub(super) Arc<ProjectionState>);

#[derive(Default)]
pub(super) struct ProjectionState {
    changes: watch::Sender<u64>,
    commit: std::sync::Mutex<()>,
    dependent: Option<Projection>,
    objects: std::sync::Mutex<Option<Box<SourceObjects>>>,
}

// Keep retries in the caller's future. A nested read future caused
// out-of-bounds access in the Guest under concurrent catalog and history reads.
macro_rules! retry_confirmed_read {
    ($owner:expr, |$revision:ident, $stable:ident| $attempt:lifetime: $read:block) => {{
        let owner: &Projection = $owner;
        loop {
            let $revision = owner.revision();
            let $stable = || owner.confirms($revision);
            $attempt: { $read }
            tokio::task::yield_now().await;
        }
    }};
}

impl Projection {
    /// Changes to a new source also invalidate this existing projection. Set
    /// at construction so dependencies cannot change during a commit or cycle.
    pub(crate) fn with_dependent(dependent: &Projection) -> Self {
        Self(Arc::new(ProjectionState {
            dependent: Some(dependent.clone()),
            ..Default::default()
        }))
    }

    pub(crate) fn revision(&self) -> u64 {
        *self.0.changes.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changes.subscribe()
    }

    pub(crate) fn has_watchers(&self) -> bool {
        self.0.changes.receiver_count() != 0
    }

    pub(crate) fn invalidate(&self) {
        self.confirm_observation(|| true);
    }

    /// Install an already observed source update and publish only changed facts.
    pub(crate) fn confirm_observation(&self, install: impl FnOnce() -> bool) {
        Self::confirm_observation_many(&[self], None, install);
    }

    /// Quiet observations invalidate in-flight reads without waking existing watchers.
    pub(crate) fn confirm_observation_many(
        sources: &[&Self],
        quiet: Option<&Self>,
        install: impl FnOnce() -> bool,
    ) {
        Self::commit_sources(sources, quiet, || {
            Ok::<_, std::convert::Infallible>(((), install()))
        })
        .expect("infallible observation");
    }

    /// Return the installed value and publish only when the facts changed.
    pub(crate) fn confirm_change<T, E>(
        &self,
        install: impl FnOnce() -> Result<(T, bool), E>,
    ) -> Result<T, E> {
        Self::commit_sources(&[self], None, install)
    }

    /// Internal publication after installation in a commit or row table.
    pub(super) fn advance(&self, notify: bool) {
        self.0.changes.send_if_modified(|version| {
            *version += 1;
            notify
        });
    }

    fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    fn lock_commit(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0
            .commit
            .lock()
            .expect("object store source commit lock")
    }

    fn confirms(&self, revision: u64) -> bool {
        match self.0.commit.try_lock() {
            Ok(_commit) => self.revision() == revision,
            Err(std::sync::TryLockError::WouldBlock) => false,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                panic!("object store source commit lock poisoned")
            }
        }
    }

    pub(crate) async fn confirmed_read<T, F, Fut>(&self, read: F) -> (u64, T)
    where
        F: Fn(u64) -> Fut,
        Fut: Future<Output = T>,
    {
        retry_confirmed_read!(self, |revision, stable| 'read: {
            if !stable() {
                break 'read;
            }
            let value = read(revision).await;
            if stable() {
                return (revision, value);
            }
        })
    }

    /// Reuse overlapping reads at the confirmed revision when the caller supplies
    /// a query key. An unkeyed read always samples independently.
    pub(crate) async fn query<T, F, Fut, E>(&self, key: Option<&str>, read: F) -> Result<T, E>
    where
        T: Clone + Send + Sync + 'static,
        F: Fn(u64) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let Some(query) = key else {
            return self.confirmed_read(read).await.1;
        };
        let reads = self.source_entry("scope.confirmed-query", QueryReads::<T>::default);
        self.confirmed_read(|revision| {
            let (reads, read) = (&reads, &read);
            async move {
                let cell = crate::blocking::shared_entry(
                    &mut reads.lock().expect("projection query reads"),
                    (revision, query.to_owned()),
                );
                cell.get_or_try_init(|| read(revision)).await.cloned()
            }
        })
        .await
        .1
    }

    /// Bind query retries, accepted revisions and opaque continuation tokens to the same source.
    pub(crate) async fn query_source<'a, T, F, Fut, E>(
        &self,
        machine: &'a crate::config::MachineState,
        key: Option<&str>,
        read: F,
    ) -> Result<T, E>
    where
        T: Clone + Send + Sync + 'static,
        F: Fn(SourceRead<'a>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let candidate = SourceRead {
            revision: 0,
            machine_id: &machine.machine_id,
            fingerprint: machine.fingerprint().into(),
        };
        self.query(key, |revision| {
            read(SourceRead {
                revision,
                ..candidate.clone()
            })
        })
        .await
    }

    /// Serialize a durable source write, install its confirmed in-memory value,
    /// then publish the revision through the same owner used by snapshots.
    pub(crate) fn commit_confirmed<T, R, E>(
        &self,
        persist: impl FnOnce() -> Result<T, E>,
        install_confirmed: impl FnOnce(T) -> R,
    ) -> Result<R, E> {
        Self::commit_confirmed_many(&[self], persist, install_confirmed)
    }

    /// Commit one durable fact that feeds several projections as one boundary.
    /// Source locks are acquired in pointer order so overlapping multi-source
    /// commits cannot deadlock. All views install before any revision advances.
    pub(crate) fn commit_confirmed_many<T, R, E>(
        sources: &[&Projection],
        persist: impl FnOnce() -> Result<T, E>,
        install_confirmed: impl FnOnce(T) -> R,
    ) -> Result<R, E> {
        Self::commit_sources(sources, None, || Ok((install_confirmed(persist()?), true)))
    }

    fn commit_sources<R, E>(
        sources: &[&Projection],
        quiet: Option<&Projection>,
        commit: impl FnOnce() -> Result<(R, bool), E>,
    ) -> Result<R, E> {
        let single = match sources {
            [source] if source.0.dependent.is_none() => Some(*source),
            _ => None,
        };
        let _single_guard = single.map(Self::lock_commit);
        let unique: BTreeMap<_, _> = if single.is_some() {
            BTreeMap::new()
        } else {
            sources
                .iter()
                .flat_map(|source| {
                    std::iter::successors(Some(*source), |source| source.0.dependent.as_ref())
                })
                .map(|source| (source.identity(), source))
                .collect()
        };
        let multiple = unique.values().copied();
        let _guards: Vec<_> = multiple.clone().map(Self::lock_commit).collect();
        let (installed, changed) = commit()?;
        if changed {
            let quiet = quiet.map(Self::identity);
            for source in single.into_iter().chain(multiple) {
                source.advance(quiet != Some(source.identity()));
            }
        }
        Ok(installed)
    }

    /// Recover the confirmed result of an ambiguous write. The physical
    /// adapter decides what durable evidence proves its intended value.
    pub(crate) fn confirm_write<T>(
        persist: impl FnOnce() -> Result<T>,
        reconcile: impl FnOnce(&anyhow::Error) -> Result<Option<T>>,
    ) -> Result<T> {
        match persist() {
            Ok(value) => Ok(value),
            Err(error) => reconcile(&error)?.ok_or(error),
        }
    }

    /// Commit a durable write only if its source read is still current.
    /// Return the published revision so successive writes from that same read
    /// cannot adopt a concurrent writer's revision.
    pub(crate) fn commit_if_current<T>(
        &self,
        observed: u64,
        persist: impl FnOnce() -> Result<T>,
        install_confirmed: impl FnOnce(T),
    ) -> Result<Option<u64>> {
        self.commit_at(observed, || {
            install_confirmed(persist()?);
            Ok((observed + 1, true))
        })
    }

    /// Install a write or observation only while its source revision is current.
    pub(crate) fn commit_at<R, E>(
        &self,
        observed: u64,
        install: impl FnOnce() -> Result<(R, bool), E>,
    ) -> Result<Option<R>, E> {
        self.confirm_change(|| {
            if self.revision() != observed {
                return Ok((None, false));
            }
            install().map(|(value, changed)| (Some(value), changed))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcileSnapshot {
    Cached,
    Refresh,
    Background,
}

type SnapshotValue<T, Tag> = (u64, Option<Tag>, Arc<T>);

struct SourceSnapshot<T, Tag = String> {
    value: std::sync::Mutex<Option<Arc<SnapshotValue<T, Tag>>>>,
    observe: Mutex<()>,
}

impl<T, Tag> Default for SourceSnapshot<T, Tag> {
    fn default() -> Self {
        Self {
            value: Default::default(),
            observe: Default::default(),
        }
    }
}

impl<T, Tag> SourceSnapshot<T, Tag> {
    fn current(&self, revision: u64) -> Option<Arc<SnapshotValue<T, Tag>>> {
        self.value
            .lock()
            .expect("confirmed source snapshot")
            .as_ref()
            .filter(|accepted| accepted.0 == revision)
            .cloned()
    }

    fn install(&self, revision: u64, tag: Option<Tag>, view: Arc<T>) {
        *self.value.lock().expect("confirmed source snapshot") =
            Some(Arc::new((revision, tag, view)));
    }
}
type QueryReads<T> = std::sync::Mutex<HashMap<(u64, String), Weak<tokio::sync::OnceCell<T>>>>;
type SourceObjects = HashMap<(String, TypeId), Arc<dyn Any + Send + Sync>>;

impl Projection {
    /// A typed observation or view with the lifetime of its publishing source.
    pub(crate) fn source_entry<V: Send + Sync + 'static>(
        &self,
        scope: &str,
        create: impl FnOnce() -> V,
    ) -> Arc<V> {
        let mut objects = self.0.objects.lock().expect("projection objects");
        objects
            .get_or_insert_with(Box::default)
            .entry((scope.to_owned(), TypeId::of::<V>()))
            .or_insert_with(|| Arc::new(create()))
            .clone()
            .downcast()
            .expect("projection object type is keyed")
    }

    /// Own the revisioned rows for a persistent view.
    pub(crate) fn object_rows<K, S, V>(
        &self,
        name: &str,
    ) -> crate::dataplane::object_versions::ObjectView<K, S, V>
    where
        K: Send + Sync + 'static,
        S: Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        let rows = self.source_entry(name, || {
            std::sync::Mutex::new(ObjectRows::<K, S, V>::default())
        });
        crate::dataplane::object_versions::ObjectView::new(rows)
    }

    pub(crate) async fn snapshot<E, F, Fut, T>(&self, scope: &str, read: F) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.snapshot_if(
            scope,
            || async { None::<String> },
            || async { read().await.map(|snapshot| (snapshot, true)) },
        )
        .await
    }

    /// Cache a projection against its source invalidation and durable version.
    /// A matching caller version avoids a read; otherwise the version is
    /// rechecked after IO before the snapshot can be returned.
    #[cfg(test)]
    pub(crate) async fn snapshot_versioned<T, E, Tag, F, Fut, V, Vut>(
        &self,
        scope: &str,
        version: V,
        read: F,
    ) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
        Tag: Eq + Send + Sync + 'static,
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        V: Fn() -> Vut,
        Vut: Future<Output = Option<Tag>>,
    {
        self.snapshot_versioned_if(
            scope,
            version,
            || async { read().await.map(|snapshot| (snapshot, true)) },
            true,
        )
        .await
    }

    /// Cache only a complete projection at the confirmed source and dependency
    /// revisions. An incomplete scan can still return the facts it found.
    pub(crate) async fn snapshot_if<T, E, Tag, F, Fut, V, Vut>(
        &self,
        scope: &str,
        version: V,
        read: F,
    ) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
        Tag: Eq + Send + Sync + 'static,
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(T, bool), E>>,
        V: Fn() -> Vut,
        Vut: Future<Output = Option<Tag>>,
    {
        self.snapshot_versioned_if(scope, version, read, false)
            .await
    }

    /// Seed a newly created source with the confirmed facts from its open.
    pub(crate) fn seed_snapshot<T, Tag>(&self, scope: &str, snapshot: T, tag: Option<Tag>)
    where
        T: Send + Sync + 'static,
        Tag: Send + Sync + 'static,
    {
        self.source_entry(scope, || {
            let entry = SourceSnapshot::<T, Tag>::default();
            entry.install(self.revision(), tag, Arc::new(snapshot));
            entry
        });
    }

    /// Reconcile facts at the confirmed revision. Cached reads reuse the
    /// matching input; background discovery skips cold or superseded views.
    pub(crate) async fn reconcile_snapshot<T, Tag, E, Fut>(
        &self,
        scope: &str,
        mode: ReconcileSnapshot,
        tag: Option<&Tag>,
        required_revision: Option<u64>,
        read: impl Fn(Option<Arc<T>>) -> Fut,
    ) -> Result<Option<Arc<T>>, E>
    where
        T: PartialEq + Send + Sync + 'static,
        Tag: Clone + PartialEq + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>>,
    {
        let entry = self.source_entry(scope, SourceSnapshot::<T, Tag>::default);
        let mut observing = None;
        let background = mode == ReconcileSnapshot::Background;
        retry_confirmed_read!(self, |revision, stable| 'read: {
            if required_revision.is_some_and(|expected| expected != revision) {
                return Ok(None);
            }
            let prior = entry.current(revision);
            let prior = prior.as_deref();
            if !stable() || background && prior.is_none() {
                if background {
                    return Ok(None);
                }
                break 'read;
            }
            if mode == ReconcileSnapshot::Cached {
                if let Some((_, _, view)) =
                    prior.filter(|(_, observed, _)| observed.as_ref() == tag)
                {
                    return Ok(Some(view.clone()));
                }
            }
            if observing.is_none() {
                observing = Some(entry.observe.lock().await);
                break 'read;
            }
            let observed = read(prior.map(|(_, _, view)| view.clone())).await;
            if let Some(view) = self.commit_at(revision, || {
                let next = observed?;
                let (view, changed) = match prior {
                    Some((_, _, view)) if **view == next => (view.clone(), false),
                    _ => (Arc::new(next), prior.is_some()),
                };
                entry.install(revision + u64::from(changed), tag.cloned(), view.clone());
                Ok((view, changed))
            })? {
                return Ok(Some(view));
            }
            if background {
                return Ok(None);
            }
        })
    }

    async fn snapshot_versioned_if<T, E, Tag, F, Fut, V, Vut>(
        &self,
        scope: &str,
        version: V,
        read: F,
        retain_confirmed_on_error: bool,
    ) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
        Tag: Eq + Send + Sync + 'static,
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(T, bool), E>>,
        V: Fn() -> Vut,
        Vut: Future<Output = Option<Tag>>,
    {
        let entry = self.source_entry(scope, SourceSnapshot::<T, Tag>::default);
        let _observing = entry.observe.lock().await;
        retry_confirmed_read!(self, |generation, stable| 'read: {
            let observed = version().await;
            if !stable() {
                break 'read;
            }
            let cached = entry.current(generation);
            if let Some((_, _, view)) = cached.as_deref().filter(|(_, tag, _)| *tag == observed) {
                return Ok(view.clone());
            }
            let loaded = read().await;
            if version().await != observed || !stable() {
                break 'read;
            }
            if retain_confirmed_on_error && loaded.is_err() {
                if let Some((_, _, view)) = cached.as_deref() {
                    return Ok(view.clone());
                }
            }
            let (snapshot, cacheable) = loaded?;
            let view = Arc::new(snapshot);
            if cacheable {
                entry.install(generation, observed, view.clone());
            }
            return Ok(view);
        })
    }
}

/// Indexed objects carry their durable version. Other views compare content.
#[derive(Clone, PartialEq)]
pub(crate) enum ObjectProof {
    Version(Arc<str>),
    Content(Arc<Value>),
}

impl ObjectProof {
    pub(crate) fn version(&self) -> Option<&str> {
        match self {
            Self::Version(value) => Some(value),
            Self::Content(_) => None,
        }
    }
}

pub(crate) type ConfirmedObjects = BTreeMap<String, ObjectProof>;

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    objects: BTreeMap<String, (ObjectProof, Arc<Value>)>,
    version: Option<String>,
    cursor: Option<u64>,
    retained: BTreeSet<String>,
}

impl Snapshot {
    pub(crate) fn new(objects: Objects) -> Result<Self> {
        let version = super::object_versions::object_version(&objects)?;
        Ok(Self {
            version: Some(version),
            ..Self::from_objects(objects)
        })
    }

    pub(crate) fn from_objects(objects: Objects) -> Self {
        Self {
            objects: objects
                .into_iter()
                .map(|(key, value)| {
                    let body = Arc::new(value);
                    (key, (ObjectProof::Content(body.clone()), body))
                })
                .collect(),
            ..Self::default()
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &Value> {
        self.objects.values().map(|(_, body)| body.as_ref())
    }

    pub(crate) fn changes_from(&self, baseline: Option<&Self>) -> Vec<SyncOp> {
        let mut proof = baseline
            .into_iter()
            .flat_map(|snapshot| &snapshot.objects)
            .map(|(key, (proof, _))| (key.clone(), proof.clone()))
            .collect();
        self.apply(&mut proof, true)
    }

    #[cfg(test)]
    pub(crate) fn single<T: serde::Serialize>(key: impl Into<String>, value: &T) -> Result<Self> {
        let mut objects = Objects::new();
        objects.insert(key.into(), serde_json::to_value(value)?);
        Self::new(objects)
    }

    #[cfg(test)]
    pub(crate) fn value<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        self.objects
            .get(key)
            .map(|(_, value)| serde_json::from_value(value.as_ref().clone()).map_err(Into::into))
            .transpose()
    }

    pub(crate) fn put(
        &mut self,
        key: String,
        data: impl serde::Serialize,
        version: String,
    ) -> Result<()> {
        self.objects.insert(
            key,
            (
                ObjectProof::Version(version.into()),
                Arc::new(serde_json::to_value(data)?),
            ),
        );
        Ok(())
    }

    pub(crate) fn include(&mut self, snapshot: &Self) {
        self.objects.extend(
            snapshot
                .objects
                .iter()
                .map(|(key, row)| (key.clone(), row.clone())),
        );
    }

    pub(crate) fn retain(&mut self, key: String) {
        self.retained.insert(key);
    }

    fn needs_reset(&self, request: &SyncRead, version: &str) -> bool {
        if self.cursor.is_some() {
            request.known_items.is_none()
        } else {
            request.known.as_deref() != Some(version)
        }
    }

    fn apply(&self, known: &mut ConfirmedObjects, send: bool) -> Vec<SyncOp> {
        let mut ops = Vec::new();
        known.retain(|key, _| {
            let keep = self.objects.contains_key(key) || self.retained.contains(key);
            if send && !keep {
                ops.push(SyncOp::Remove { key: key.clone() });
            }
            keep
        });
        for (key, (proof, body)) in &self.objects {
            if known.get(key) == Some(proof) {
                continue;
            }
            known.insert(key.clone(), proof.clone());
            if send {
                ops.push(SyncOp::Put {
                    key: key.clone(),
                    value: body.as_ref().clone(),
                });
            }
        }
        ops
    }
}

async fn send_revoked(stream: &mut ServerStream) -> Result<()> {
    let message = "sync authorization revoked";
    send_error(stream, ErrorCode::Forbidden, message).await
}

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    use genehub_proto::registry::{view_registration, ViewMode};

    const INVALID_RECOVERY_HINTS: &str = "invalid recovery hints for this scope";
    let body = stream
        .read_body(genehub_proto::MAX_SYNC_MESSAGE_BYTES)
        .await?;
    let mut request: SyncRead = require_request!(stream, serde_json::from_slice(&body), _ => {
        "invalid sync request"
    });
    let caller = services.principal();
    let view = view_registration(&request.scope);
    if !caller.is_full() && (!view.is_some_and(|view| view.preview_share) || request.watch) {
        return send_error(
            stream,
            ErrorCode::Forbidden,
            "preview share does not allow this operation",
        )
        .await;
    }
    let Some(view) = view else {
        return send_error(stream, ErrorCode::NotFound, "unknown sync scope").await;
    };
    if request.watch
        && (!supports_watch(view) || view.mode == ViewMode::Processes && request.query.is_some())
    {
        return stream.bad_request(INVALID_RECOVERY_HINTS).await;
    }
    let maximum = super::sync_publication::frame_limit(Some(view));
    let state = &services.state;
    if view.human_only && caller.session_controller_id().is_some() {
        return send_error(
            stream,
            ErrorCode::Forbidden,
            "Agent requests require a human connection",
        )
        .await;
    }
    use super::workspace_views::View;
    let mut bound_session = None;
    let (workspace, registered_source) = match view.mode {
        ViewMode::FileTree | ViewMode::Git => {
            let Ok(scope) = serde_json::from_value::<View>(
                json!({"mode": view.mode, "query": request.query.take()}),
            ) else {
                return stream.bad_request("invalid workspace view query").await;
            };
            if request.known_items.is_some()
                || (request.watch
                    && matches!(&scope, View::FileTree { depth, .. } if *depth != Some(1)))
            {
                return stream
                    .bad_request("invalid workspace observation scope")
                    .await;
            }
            let lease = if request.watch {
                match state.workspaces.views.observe(state, &scope).await {
                    Ok(Some(lease)) => Some(lease),
                    Ok(None) => {
                        return send_error_at(
                            stream,
                            429,
                            ErrorCode::BadRequest,
                            "workspace observation budget is full",
                        )
                        .await
                    }
                    Err(error) => return stream.bad_request(error.to_string()).await,
                }
            } else {
                state.workspaces.views.active(&scope)
            };
            (Some((scope, lease)), None)
        }
        _ if !view.indexed && request.known_items.is_some() => {
            return stream.bad_request(INVALID_RECOVERY_HINTS).await;
        }
        ViewMode::SessionWatch if request.watch => {
            // Observations are bound to the session; query-specific pages are finite reads.
            let Ok(query) = serde_json::from_value::<genehub_proto::SessionQuery>(
                request.query.clone().unwrap_or_default(),
            ) else {
                return stream.bad_request("invalid view query").await;
            };
            match state.sessions.session_source(&query.session_id).await {
                Ok((key, source)) => {
                    bound_session = Some(key);
                    (None, Some(source))
                }
                Err(error) => {
                    return send_error(stream, ErrorCode::NotFound, error.to_string()).await
                }
            }
        }
        _ => {
            if view.indexed {
                if !crate::router::views::valid_query(&request.scope, request.query.as_ref()) {
                    return stream.bad_request(INVALID_RECOVERY_HINTS).await;
                }
                if request.known_items.as_ref().is_some_and(|known| {
                    known.len() > 16_096
                        || known
                            .iter()
                            .any(|(key, version)| key.len() > 900 || version.len() > 66)
                }) {
                    return stream.bad_request("invalid cached read set").await;
                }
            }
            (
                None,
                crate::router::views::registered_projection(state, &request.scope).cloned(),
            )
        }
    };
    let source = workspace
        .as_ref()
        .and_then(|(_, lease)| lease.as_deref())
        .map(|lease| &lease.source)
        .or(registered_source.as_ref());
    let _observation = source
        .filter(|_| view.mode == ViewMode::Processes)
        .map(|source| {
            if request.known.is_some() || !request.watch || !source.has_watchers() {
                source.invalidate();
            }
            state
                .processes
                .observation
                .open(&state.processes, &state.paths.root.join("service-previews"))
        });
    let scoped_query = matches!(view.mode, ViewMode::NativeWatch | ViewMode::Processes);
    let query_key = source
        .filter(|_| scoped_query && !view.indexed)
        .and(request.query.as_ref())
        .map(|query| format!("{}:{query}", view.scope));
    let (workspace, request, caller) = (&workspace, &request, &caller);
    let (bound_session, query_key) = (bound_session.as_ref(), query_key.as_deref());
    handle_projection(
        stream,
        services,
        source,
        request,
        maximum,
        view.debounce_ms,
        |after, refs| async move {
            // A cold workspace read still belongs to the confirmed registration.
            let source =
                source.or_else(|| workspace.as_ref().map(|_| &state.workspaces.projection));
            let read = || async {
                match workspace {
                    Some((scope, lease)) => {
                        let observation = lease.as_deref().filter(|_| request.watch);
                        let objects = match scope.snapshot(state, observation).await {
                            Ok(objects) => objects,
                            Err(error) if request.watch => {
                                let error = crate::router::protocol_failure(error);
                                Objects::from([("error".into(), json!(error))])
                            }
                            Err(error) => return Err(crate::router::protocol_failure(error)),
                        };
                        Snapshot::new(objects).map_err(crate::router::protocol_failure)
                    }
                    None => {
                        crate::router::views::snapshot(
                            state,
                            caller,
                            &request.scope,
                            request.query.as_ref(),
                            after,
                            &refs,
                            bound_session,
                            &services.access,
                        )
                        .await
                    }
                }
            };
            // Indexed sources supply a snapshot from their own confirmed query.
            match (source.filter(|_| !view.indexed), query_key) {
                // A finite workspace read samples the current filesystem, even
                // before the native watcher has reported an external change.
                // An active view still fences committed registration changes.
                (Some(source), key) if key.is_some() || (workspace.is_some() && !request.watch) => {
                    source
                        .query(key, |_| async { read().await.map(Arc::new) })
                        .await
                }
                (Some(source), _) => source.snapshot(view.scope, read).await,
                (None, _) => read().await.map(Arc::new),
            }
        },
    )
    .await
}

fn supports_watch(view: &genehub_proto::registry::ViewRegistration) -> bool {
    view.semantics() == genehub_proto::registry::ViewSemantics::PersistentView
}

async fn handle_projection<F>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: Option<&Projection>,
    request: &SyncRead,
    maximum: usize,
    debounce_ms: u64,
    read: impl Fn(Option<u64>, Arc<ConfirmedObjects>) -> F,
) -> Result<()>
where
    F: Future<Output = Result<Arc<Snapshot>, genehub_proto::ProtocolError>>,
{
    let mut changes = source.filter(|_| request.watch).map(Projection::subscribe);
    let mut cursor = None;
    let mut known: Arc<ConfirmedObjects> = Arc::new(
        request
            .known_items
            .iter()
            .flatten()
            .map(|(key, version)| (key.clone(), ObjectProof::Version(version.as_str().into())))
            .collect(),
    );
    let mut published_version = None;
    loop {
        let initial = published_version.is_none();
        if let Some(changes) = &mut changes {
            changes.mark_unchanged();
        }
        let projected = match read(cursor, known.clone()).await {
            Ok(value) => value,
            Err(error) if changes.is_none() => {
                return super::endpoint::send_protocol_error(stream, error).await;
            }
            Err(error) if initial => {
                return send_error_at(stream, 503, ErrorCode::Internal, error.message).await;
            }
            Err(error) => return Err(anyhow::anyhow!(error.message)),
        };
        if !services.stream_admitted(StreamMethod::Sync) {
            if initial {
                return send_revoked(stream).await;
            }
            break;
        }
        cursor = projected.cursor;
        let Some(version) = projected.version.clone() else {
            anyhow::bail!("sync snapshot is missing its confirmed version");
        };
        let reset = initial && projected.needs_reset(request, &version);
        let ops = if cursor.is_some() || published_version.as_deref() != Some(version.as_str()) {
            projected.apply(
                Arc::make_mut(&mut known),
                cursor.is_some() || !initial || reset,
            )
        } else {
            Vec::new()
        };
        let batch = confirmed_batch(version, published_version.clone(), reset, ops);
        if initial || !batch.ops.is_empty() {
            let reconnect_limit =
                (cursor.is_some() && !initial).then_some(16 * (128 * 1024 - 4096));
            if !publish(stream, services, &batch, maximum, initial, reconnect_limit).await? {
                return Ok(());
            }
            published_version = Some(batch.version);
        }
        let Some(changes) = changes.as_mut() else {
            break;
        };
        if changes.changed().await.is_err() {
            break;
        }
        let debounce = debounce_ms.max(u64::from(cursor.is_some()) * 100);
        if debounce != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(debounce)).await;
        }
    }
    stream.finish().await
}

fn confirmed_batch(
    version: String,
    base_version: Option<String>,
    reset: bool,
    ops: Vec<SyncOp>,
) -> SyncBatch {
    SyncBatch {
        version,
        base_version,
        reset,
        ops,
        complete: true,
    }
}

async fn publish(
    stream: &mut ServerStream,
    services: &PeerServices,
    batch: &SyncBatch,
    maximum: usize,
    initial: bool,
    reconnect_limit: Option<usize>,
) -> Result<bool> {
    let frames = match prepare_frames(
        batch,
        maximum,
        genehub_proto::MAX_SYNC_READ_BYTES,
        reconnect_limit,
    )
    .await
    {
        Ok(Some(frames)) => frames,
        Ok(None) => {
            stream.finish().await?;
            return Ok(false);
        }
        Err(error) if initial => {
            send_error_at(stream, 413, ErrorCode::BadRequest, error.to_string()).await?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let admitted = || services.stream_admitted(StreamMethod::Sync);
    if initial {
        if !admitted() {
            send_revoked(stream).await?;
            return Ok(false);
        }
        stream.respond_messages(Value::Null).await?;
    }
    for body in frames {
        anyhow::ensure!(admitted(), "sync authorization revoked");
        stream.write(&body?).await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_admission_retries_rows_tokens_and_version_as_one_cut() {
        let source = Projection::default();
        let machine = crate::config::MachineState {
            machine_id: "catalog-fixture".into(),
            secret: "fixture".into(),
            enrollment: None,
            rendezvous: None,
        };
        let (page, directory, decoded) = source
            .query_source(&machine, None, |read| {
                let source = &source;
                async move {
                    if read.revision == 0 {
                        source.invalidate();
                    }
                    let mut request = SessionPageRequest {
                        workspace_id: Some("w".into()),
                        limit: 1,
                        active_only: None,
                        cursor: None,
                        if_none_match: None,
                    };
                    let cursor = Some(read.revision.to_string());
                    let page = read.page(&request, false, Vec::new(), cursor.clone())?;
                    let etag = super::super::object_versions::object_version(&(
                        &request.workspace_id,
                        false,
                        &cursor,
                        Vec::<(&str, &str)>::new(),
                    ))?;
                    assert_eq!(page.etag.as_deref(), Some(etag.as_str()));
                    assert_eq!(page.not_modified, Some(false));
                    request.if_none_match = Some(etag);
                    let reused = read.page(&request, false, Vec::new(), cursor)?;
                    assert_eq!(reused.not_modified, Some(true));
                    assert_eq!(reused.next_cursor, page.next_cursor);
                    assert_eq!(reused.catalog_revision, page.catalog_revision);
                    let decoded = read.decode(page.next_cursor.as_deref())?;
                    Ok::<_, anyhow::Error>((page, read.directory(read.revision), decoded))
                }
            })
            .await
            .unwrap();
        assert_eq!(page.catalog_revision, Some(1));
        assert_eq!(directory.version.as_deref(), Some("1"));
        assert_eq!(directory.cursor, Some(1));
        assert_eq!(decoded.as_deref(), Some("1"));
    }

    #[test]
    fn only_registered_persistent_views_accept_watch_requests() {
        for scope in [
            "agents",
            "settings",
            "session.drafts",
            "round.trunk.list",
            "processes",
        ] {
            assert!(
                supports_watch(genehub_proto::registry::view_registration(scope).unwrap()),
                "{scope}"
            );
        }
        for scope in [
            "session.page",
            "session.changes",
            "session.history",
            "speech.runtime.probe",
            "diagnostics.snapshot",
            "log.tail",
            "directory.list",
        ] {
            assert!(
                !supports_watch(genehub_proto::registry::view_registration(scope).unwrap()),
                "{scope}"
            );
        }
    }

    #[tokio::test]
    async fn source_query_shares_only_overlapping_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let source = Projection::default();
        let reads = Arc::new(AtomicUsize::new(0));
        let left_reads = reads.clone();
        let right_reads = reads.clone();
        let (left, right) = tokio::join!(
            source.query(Some("same-query"), |_| {
                let reads = left_reads.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    anyhow::Ok(vec![7u8])
                }
            }),
            source.query(Some("same-query"), |_| {
                let reads = right_reads.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    anyhow::Ok(vec![7u8])
                }
            }),
        );
        assert_eq!(left.unwrap(), vec![7]);
        assert_eq!(right.unwrap(), vec![7]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        let next_reads = reads.clone();
        let next = source
            .query(Some("same-query"), |_| {
                let reads = next_reads.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    anyhow::Ok(vec![8u8])
                }
            })
            .await
            .unwrap();
        assert_eq!(next, vec![8]);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn source_query_retries_when_source_changes_during_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let source = Projection::default();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let reads = Arc::new(AtomicUsize::new(0));
        let query_source = source.clone();
        let query_started = started.clone();
        let query_release = release.clone();
        let query_reads = reads.clone();
        let query = tokio::spawn(async move {
            query_source
                .query(Some("changing-source"), |revision| {
                    let started = query_started.clone();
                    let release = query_release.clone();
                    let reads = query_reads.clone();
                    async move {
                        let first_page = revision;
                        if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                            started.notify_one();
                            release.notified().await;
                        }
                        anyhow::Ok([first_page, revision])
                    }
                })
                .await
        });

        started.notified().await;
        source.invalidate();
        release.notify_one();

        assert_eq!(query.await.unwrap().unwrap(), [1, 1]);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn source_query_waits_until_durable_commit_is_published() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let source = Projection::default();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let writer_source = source.clone();
        let writer_entered = entered.clone();
        let writer_release = release.clone();
        let writer = tokio::task::spawn_blocking(move || {
            writer_source.commit_confirmed(
                || {
                    writer_entered.wait();
                    writer_release.wait();
                    Ok::<_, anyhow::Error>(())
                },
                |_| {},
            )
        });
        let wait_for_entered = entered.clone();
        tokio::task::spawn_blocking(move || wait_for_entered.wait())
            .await
            .unwrap();

        let reads = Arc::new(AtomicUsize::new(0));
        let query_reads = reads.clone();
        let query_source = source.clone();
        let query = tokio::spawn(async move {
            query_source
                .query(Some("commit-fence"), |_| {
                    let source = query_source.clone();
                    let reads = query_reads.clone();
                    async move {
                        reads.fetch_add(1, Ordering::SeqCst);
                        anyhow::Ok(source.revision())
                    }
                })
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        let release_commit = release.clone();
        tokio::task::spawn_blocking(move || release_commit.wait())
            .await
            .unwrap();
        writer.await.unwrap().unwrap();
        assert_eq!(query.await.unwrap().unwrap(), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_does_not_return_a_durable_value_before_commit_confirmation() {
        use std::sync::{atomic::AtomicBool, Barrier};

        let source = Projection::default();
        let durable = Arc::new(AtomicBool::new(false));
        let read_entered = Arc::new(Barrier::new(2));
        let continue_read = Arc::new(Barrier::new(2));
        let durable_written = Arc::new(Barrier::new(2));
        let release_commit = Arc::new(Barrier::new(2));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let reader_source = source.clone();
        let reader_durable = durable.clone();
        let reader_entered = read_entered.clone();
        let reader_continue = continue_read.clone();
        let reader_reads = reads.clone();
        let mut reader = tokio::spawn(async move {
            let snapshot = reader_source
                .snapshot("commit-visibility", || async {
                    if reader_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        reader_entered.wait();
                        reader_continue.wait();
                    }
                    if reader_durable.load(std::sync::atomic::Ordering::SeqCst)
                        && reader_reads.load(std::sync::atomic::Ordering::SeqCst) == 1
                    {
                        Err(anyhow::anyhow!("temporary partial durable read"))
                    } else {
                        let value = if reader_durable.load(std::sync::atomic::Ordering::SeqCst) {
                            "new"
                        } else {
                            "old"
                        };
                        Snapshot::single("value", &value)
                    }
                })
                .await?;
            snapshot
                .value::<String>("value")?
                .ok_or_else(|| anyhow::anyhow!("commit visibility snapshot omitted its value"))
        });

        read_entered.wait();
        // A cloned source shares the same fence used by the snapshot reader.
        let writer_source = source.clone();
        let writer_durable = durable.clone();
        let writer_written = durable_written.clone();
        let writer_release = release_commit.clone();
        let writer = tokio::task::spawn_blocking(move || {
            writer_source.commit_confirmed(
                || {
                    writer_durable.store(true, std::sync::atomic::Ordering::SeqCst);
                    writer_written.wait();
                    writer_release.wait();
                    Ok::<_, anyhow::Error>(())
                },
                |_| {},
            )
        });
        durable_written.wait();
        continue_read.wait();

        let exposed = tokio::time::timeout(std::time::Duration::from_millis(25), &mut reader)
            .await
            .is_ok();
        release_commit.wait();
        writer.await.unwrap().unwrap();
        assert!(!exposed, "reader returned before its confirmation commit");
        assert_eq!(reader.await.unwrap().unwrap(), "new");

        let advanced = AtomicBool::new(false);
        let warm = source
            .snapshot_versioned(
                "commit-visibility",
                || async {
                    if !advanced.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        source
                            .commit_confirmed(|| Ok::<_, anyhow::Error>(()), |_| {})
                            .unwrap();
                    }
                    None::<String>
                },
                || async { Snapshot::single("value", &"later") },
            )
            .await
            .unwrap();
        assert_eq!(
            warm.value::<String>("value").unwrap().as_deref(),
            Some("later")
        );
    }

    #[test]
    fn selected_snapshot_retains_unreadable_keys_and_deletes_confirmed_absences() {
        let mut known = BTreeMap::from([
            ("unreadable".into(), ObjectProof::Version("old".into())),
            ("gone".into(), ObjectProof::Version("old".into())),
            ("same".into(), ObjectProof::Version("unchanged".into())),
            ("changed".into(), ObjectProof::Version("old".into())),
        ]);
        let mut selection = SourceRead::test_source("machine").directory(3);
        selection.retain("unreadable".into());
        selection
            .put("same".into(), Value::Null, "unchanged".into())
            .unwrap();
        selection
            .put("changed".into(), Value::Bool(true), "current".into())
            .unwrap();
        assert_eq!(
            selection.apply(&mut known, true),
            vec![
                SyncOp::Remove { key: "gone".into() },
                SyncOp::Put {
                    key: "changed".into(),
                    value: Value::Bool(true)
                },
            ]
        );
        assert_eq!(
            known.get("unreadable").and_then(ObjectProof::version),
            Some("old")
        );
        assert_eq!(
            known.get("changed").and_then(ObjectProof::version),
            Some("current")
        );
    }

    #[test]
    fn backward_pages_return_the_same_opaque_cursor_and_move_selected_values() {
        let read = |cursor, limit| before_page(&[0, 1, 2, 3, 4], cursor, limit).unwrap();
        let (tail, previous) = read(None, 2);
        assert_eq!(tail, [3, 4]);
        assert_eq!(previous.as_deref(), Some("before:3"));
        assert_eq!(
            read(Some("before:3"), 2),
            (vec![1, 2], Some("before:1".into()))
        );
        assert_eq!(read(Some("before:1"), 2), (vec![0], None));
        assert_eq!(
            read(Some("before:9"), 0),
            (vec![4], Some("before:4".into()))
        );
        assert!(before_page(&[0], Some("after:2"), 2).is_err());
    }

    #[test]
    fn session_page_cursor_is_owned_by_the_sync_query_contract() {
        let workspace = Some("w1".to_owned());
        let scope = SessionPageScope::new(workspace.clone(), true, true);
        let (page, cursor) = scope.page(
            vec![
                (12, "s1".to_owned(), "w1".to_owned()),
                (11, "s2".to_owned(), "w1".to_owned()),
            ],
            1,
            Some("activity-v4".into()),
            |(at, id, owner)| (*at, id, owner),
        );
        assert_eq!(page.len(), 1);
        let cursor = cursor.unwrap();
        assert_eq!(
            cursor,
            "eyJ2ZXJzaW9uIjoxLCJ3b3Jrc3BhY2UiOiJ3MSIsImFyY2hpdmVkIjp0cnVlLCJhY3RpdmVfb25seSI6dHJ1ZSwiYWN0aXZpdHlfcmV2aXNpb24iOiJhY3Rpdml0eS12NCIsImF0IjoxMiwiaWQiOiJzMSIsIm93bmVyIjoidzEifQ"
        );
        let decoded = scope.decode(Some(&cursor)).unwrap().unwrap();
        assert_eq!(decoded.activity_revision.as_deref(), Some("activity-v4"));
        assert_eq!(decoded.order(), (12, "s1".to_owned(), "w1".to_owned()));
        for position in [(11, "s9", "w9"), (12, "s0", "w9"), (12, "s1", "w0")] {
            assert!(decoded.includes(position));
        }
        for position in [(12, "s1", "w1"), (12, "s1", "w2"), (12, "s2", "w0")] {
            assert!(!decoded.includes(position));
        }
        assert_eq!(
            SessionPageScope::new(workspace, false, true)
                .decode(Some(&cursor))
                .err()
                .unwrap()
                .to_string(),
            "page cursor does not match query"
        );
        let oversized = "x".repeat(2049);
        assert!(scope.decode(Some(&oversized)).is_err());
        let legacy = encode_cursor(json!({
            "version": 1, "workspace": null, "archived": false, "activity_revision": null,
            "at": 12, "id": "s1", "owner": "w1",
        }));
        assert!(SessionPageScope::new(None, false, false)
            .decode(Some(&legacy))
            .unwrap()
            .is_some());
    }

    #[test]
    fn machine_bound_cursors_preserve_cli_bytes_and_reject_foreign_owners() {
        let codec = SourceRead {
            revision: 0,
            machine_id: "machine",
            fingerprint: "identity".into(),
        };
        let token = codec.encode("sequence:3");
        assert_eq!(token, "eyJ2ZXJzaW9uIjoxLCJtYWNoaW5lX2lkIjoibWFjaGluZSIsImZpbmdlcnByaW50IjoiaWRlbnRpdHkiLCJjdXJzb3IiOiJzZXF1ZW5jZTozIn0");
        assert_eq!(
            codec.decode(Some(&token)).unwrap().as_deref(),
            Some("sequence:3")
        );
        let foreign = SourceRead {
            machine_id: "other",
            ..codec.clone()
        };
        assert_eq!(
            foreign.decode(Some(&token)).unwrap_err().to_string(),
            FOREIGN_CURSOR
        );
        let replaced_identity = SourceRead {
            fingerprint: "other".into(),
            ..codec
        };
        for raw in [&token, "invalid token"] {
            assert_eq!(
                replaced_identity.decode(Some(raw)).unwrap_err().to_string(),
                FOREIGN_CURSOR
            );
        }
    }

    #[tokio::test]
    async fn source_objects_share_one_version_and_retire_with_the_source() {
        let first = Projection::default();
        let second = Projection::default();
        let rows = || async {
            Snapshot::new(Objects::from([(
                "device".into(),
                json!({"connected": false}),
            )]))
        };
        let before = first.snapshot("devices", rows).await.unwrap();
        let again = first
            .snapshot::<anyhow::Error, _, _, Snapshot>("devices", || async {
                panic!("a current version needs no data read")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&before, &again));

        let independent = second.snapshot("devices", rows).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &independent));
        first.invalidate();
        let after = first
            .snapshot::<anyhow::Error, _, _, Snapshot>("devices", || async {
                Snapshot::new(Objects::from([(
                    "device".into(),
                    json!({"connected": true}),
                )]))
            })
            .await
            .unwrap();
        let mut confirmed = ConfirmedObjects::new();
        before.apply(&mut confirmed, false);
        assert!(
            matches!(after.apply(&mut confirmed, true).as_slice(), [SyncOp::Put { key, value }]
            if key == "device" && value["connected"] == true)
        );

        let cached = Arc::downgrade(&after);
        drop(after);
        assert!(cached.upgrade().is_some());
        drop(first);
        assert!(cached.upgrade().is_none());
    }

    #[tokio::test]
    async fn reconciliation_returns_only_the_view_it_confirmed() {
        let source = Projection::default();
        source.seed_snapshot::<_, String>("view", 1, None);
        let confirmed = source
            .reconcile_snapshot(
                "view",
                ReconcileSnapshot::Background,
                None::<&String>,
                None,
                |_| async { Ok::<_, anyhow::Error>(2) },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*confirmed, 2);
        assert_eq!(source.revision(), 1);

        let unchanged = source
            .reconcile_snapshot(
                "view",
                ReconcileSnapshot::Background,
                None::<&String>,
                None,
                |_| async { Ok::<_, anyhow::Error>(2) },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&confirmed, &unchanged));
        assert_eq!(source.revision(), 1);

        let earlier = source
            .reconcile_snapshot(
                "view",
                ReconcileSnapshot::Background,
                None::<&String>,
                None,
                |_| async {
                    source.invalidate();
                    Ok::<_, anyhow::Error>(3)
                },
            )
            .await
            .unwrap();
        assert!(earlier.is_none());
        assert_eq!(source.revision(), 2);

        let reads = std::sync::atomic::AtomicUsize::new(0);
        let latest = source
            .reconcile_snapshot(
                "view",
                ReconcileSnapshot::Refresh,
                None::<&String>,
                None,
                |_| async {
                    if reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                        source.invalidate();
                        return Ok::<_, anyhow::Error>(3);
                    }
                    Ok(4)
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*latest, 4);
        assert_eq!(source.revision(), 3);
        let cached = source
            .snapshot_if(
                "view",
                || async { None::<String> },
                || async { Ok::<_, anyhow::Error>((5, true)) },
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&latest, &cached));
    }

    #[tokio::test]
    async fn dynamic_query_scopes_keep_independent_snapshots() {
        let source = Projection::default();
        let left = source
            .snapshot("processes:workspace:left", || async {
                Snapshot::single("processes", &json!([{"workspaceId": "left"}]))
            })
            .await
            .unwrap();
        let right = source
            .snapshot("processes:workspace:right", || async {
                Snapshot::single("processes", &json!([{"workspaceId": "right"}]))
            })
            .await
            .unwrap();
        let left_again = source
            .snapshot::<anyhow::Error, _, _, Snapshot>("processes:workspace:left", || async {
                panic!("a current query scope needs no data read")
            })
            .await
            .unwrap();

        assert!(Arc::ptr_eq(&left, &left_again));
        assert_eq!(
            left.value::<Vec<serde_json::Value>>("processes")
                .unwrap()
                .unwrap()[0]["workspaceId"],
            "left"
        );
        assert_eq!(
            right
                .value::<Vec<serde_json::Value>>("processes")
                .unwrap()
                .unwrap()[0]["workspaceId"],
            "right"
        );
        assert!(!Arc::ptr_eq(&left, &right));
    }

    #[tokio::test]
    async fn snapshot_retries_when_a_confirmed_commit_races_its_read() {
        let source = Projection::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let snapshot = source
            .snapshot("devices", || async {
                let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if read == 0 {
                    source.invalidate();
                }
                Snapshot::new(Objects::from([(
                    "device".into(),
                    json!({"connected": read != 0}),
                )]))
            })
            .await
            .unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(snapshot.objects["device"].1["connected"], true);
    }

    #[tokio::test]
    async fn versioned_snapshot_reuses_a_current_version_and_confirms_a_racing_commit() {
        let source = Projection::default();
        let revision = std::cell::Cell::new(3);
        let first = source
            .snapshot_versioned(
                "rounds",
                || async { Some(revision.get()) },
                || async { Snapshot::single("rounds", &revision.get()) },
            )
            .await
            .unwrap();
        let warm = source
            .snapshot_versioned::<Snapshot, anyhow::Error, _, _, _, _, _>(
                "rounds",
                || async { Some(revision.get()) },
                || async { panic!("a current durable version must not load again") },
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &warm));

        let changed = source
            .snapshot_versioned(
                "rounds",
                || async {
                    let before = revision.get();
                    if before == 3 {
                        source
                            .commit_confirmed(
                                || Ok::<_, anyhow::Error>(4),
                                |next| revision.set(next),
                            )
                            .unwrap();
                    }
                    Some(before)
                },
                || async { Snapshot::single("rounds", &revision.get()) },
            )
            .await
            .unwrap();
        assert_eq!(changed.value::<u64>("rounds").unwrap(), Some(4));
    }

    #[tokio::test]
    async fn versioned_snapshot_retries_when_durable_version_changes_during_read() {
        let source = Projection::default();
        let versions = std::sync::atomic::AtomicUsize::new(0);
        let reads = std::sync::atomic::AtomicUsize::new(0);

        let snapshot = source
            .snapshot_versioned(
                "directory.workspaces",
                || async {
                    let read = versions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(if read == 0 { "v1" } else { "v2" }.to_owned())
                },
                || async {
                    let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Snapshot::new(Objects::from([(
                        "catalog".into(),
                        json!({"version": if read == 0 { "v1" } else { "v2" }}),
                    )]))
                },
            )
            .await
            .unwrap();

        assert_eq!(snapshot.objects["catalog"].1["version"], "v2");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);

        let cached = source
            .snapshot_versioned::<Snapshot, anyhow::Error, _, _, _, _, _>(
                "directory.workspaces",
                || async { Some("v2".to_owned()) },
                || async { panic!("a current durable version must reuse its snapshot") },
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&snapshot, &cached));

        // A projection-only change can retain the same durable file stamp.
        // It must still invalidate a read racing the final version callback.
        let checks = std::cell::Cell::new(0);
        let value = std::cell::Cell::new("before");
        let latest = source
            .snapshot_versioned(
                "directory.workspaces",
                || async {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        source
                            .commit_confirmed(
                                || Ok::<_, anyhow::Error>("after"),
                                |next| value.set(next),
                            )
                            .unwrap();
                    }
                    Some("same-durable-stamp".to_owned())
                },
                || async { Snapshot::single("workspace", &value.get()) },
            )
            .await
            .unwrap();
        assert_eq!(
            latest.value::<String>("workspace").unwrap().as_deref(),
            Some("after")
        );
    }

    #[tokio::test]
    async fn typed_snapshot_seed_survives_a_failed_read_in_the_same_projection_revision() {
        let source = Projection::default();
        source.seed_snapshot("rounds", vec![1_u32], Some(1_u64));
        let unreadable = || async { Err::<Vec<u32>, _>(anyhow::anyhow!("unreadable")) };
        let version = || async { Some(1_u64) };
        let seeded = source
            .snapshot_versioned("rounds", version, || async {
                Ok::<_, anyhow::Error>(vec![2_u32])
            })
            .await
            .unwrap();
        assert_eq!(seeded.as_slice(), &[1]);
        let confirmed = source
            .snapshot_versioned("rounds", || async { Some(2_u64) }, unreadable)
            .await
            .unwrap();
        assert_eq!(confirmed.as_slice(), &[1]);

        source.invalidate();
        assert!(source
            .snapshot_versioned("rounds", version, unreadable)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn incomplete_snapshot_is_returned_but_not_cached() {
        let source = Projection::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let registration = std::sync::atomic::AtomicUsize::new(1);
        let version = || async { Some(registration.load(std::sync::atomic::Ordering::SeqCst)) };
        for _ in 0..2 {
            source
                .snapshot_if("session.inherited-rounds", version, || async {
                    let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Snapshot::single("rounds", &vec![read]).map(|snapshot| (snapshot, false))
                })
                .await
                .unwrap();
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);

        let complete = source
            .snapshot_if("session.inherited-rounds", version, || async {
                let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Snapshot::single("rounds", &vec![read]).map(|snapshot| (snapshot, true))
            })
            .await
            .unwrap();
        let cached = source
            .snapshot_if::<Snapshot, anyhow::Error, _, _, _, _, _>(
                "session.inherited-rounds",
                version,
                || async { panic!("a complete projection should be reused") },
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&complete, &cached));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 3);

        registration.store(2, std::sync::atomic::Ordering::SeqCst);
        let rebound = source
            .snapshot_if("session.inherited-rounds", version, || async {
                Snapshot::single("rounds", &vec![3]).map(|snapshot| (snapshot, false))
            })
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&cached, &rebound));
    }

    #[tokio::test]
    async fn views_on_one_source_never_share_their_cached_objects() {
        let source = Projection::default();
        for key in ["file-access", "directory", "file-access", "directory"] {
            let snapshot = source
                .snapshot(key, || async {
                    Snapshot::new(Objects::from([(key.into(), Value::String(key.into()))]))
                })
                .await
                .unwrap();
            assert_eq!(snapshot.objects.len(), 1);
            assert_eq!(snapshot.objects[key].1.as_ref(), &Value::String(key.into()));
        }
    }

    #[test]
    fn persistent_view_rows_are_owned_and_reused_by_the_object_store() {
        let source = Projection::default();
        let first = source.object_rows::<String, u64, String>("catalog");
        first.put_in_commit("session".into(), 1, "confirmed".into(), &[]);

        let same = source.object_rows::<String, u64, String>("catalog");
        assert_eq!(same.get("session").as_deref(), Some("confirmed"));

        let other_view = source.object_rows::<String, u64, String>("other-view");
        assert!(other_view.get("session").is_none());
    }

    #[test]
    fn object_updates_replace_the_value_against_the_last_confirmed_version() {
        let old = Snapshot::new(Objects::from([(
            "small".into(),
            json!({"status": "pending", "obsolete": true}),
        )]))
        .unwrap();
        let new =
            Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let mut confirmed = ConfirmedObjects::new();
        old.apply(&mut confirmed, false);
        let ops = new.apply(&mut confirmed, true);
        let batch = confirmed_batch(new.version.unwrap(), old.version.clone(), false, ops);
        assert_eq!(batch.base_version, old.version);
        assert_eq!(
            batch.ops,
            [SyncOp::Put {
                key: "small".into(),
                value: json!({"status": "done"})
            }]
        );
    }

    #[test]
    fn reconnect_confirms_known_version_and_replaces_unknown_version() {
        let snapshot =
            Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let known_version = snapshot.version.as_deref();
        for (version, expected) in [(known_version, 0), (Some("different"), 1)] {
            let request = SyncRead {
                scope: "test".into(),
                query: None,
                known: version.map(str::to_owned),
                known_items: None,
                watch: false,
            };
            let reset = snapshot.needs_reset(&request, known_version.unwrap());
            let ops = snapshot.apply(&mut ConfirmedObjects::new(), reset);
            let batch = confirmed_batch(known_version.unwrap().to_owned(), None, reset, ops);
            assert!(batch.complete && batch.base_version.is_none());
            assert_eq!(batch.reset, expected != 0);
            assert_eq!(batch.ops.len(), expected);
        }
    }
}
