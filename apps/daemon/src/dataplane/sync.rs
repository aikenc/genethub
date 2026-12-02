use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use genehub_proto::{registry, ErrorCode, SyncBatch, SyncOp, SyncRead};
use serde_json::Value;
use tokio::sync::{watch, Mutex};

use super::endpoint::{require_request, PeerServices, ServerStream};
use super::object_versions::{continuation, ChangePage, ObjectRows, ObjectView};
use super::sync_publication::prepare_frames;
use crate::authz::StreamMethod;

pub(crate) const FOREIGN_CURSOR: &str =
    "use an unchanged nextCursor returned by session list on this machine";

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

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn indexed(&self, cursor: u64) -> Snapshot {
        Snapshot {
            cursor: Some(cursor),
            version: Some(self.revision.to_string()),
            ..Default::default()
        }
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
            .context("invalid trunk cursor")?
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

    pub(crate) async fn confirmed_read<T, Fut>(&self, read: impl Fn(u64) -> Fut) -> (u64, T)
    where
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
    pub(crate) async fn query<T, Fut, E>(
        &self,
        key: Option<&str>,
        read: impl Fn(u64) -> Fut,
    ) -> Result<T, E>
    where
        T: Clone + Send + Sync + 'static,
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
    pub(crate) async fn query_source<'a, T, Fut, E>(
        &self,
        machine: &'a crate::config::MachineState,
        key: Option<&str>,
        read: impl Fn(SourceRead<'a>) -> Fut,
    ) -> Result<T, E>
    where
        T: Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>>,
    {
        let fingerprint: Arc<str> = machine.fingerprint().into();
        self.query(key, |revision| {
            read(SourceRead {
                revision,
                machine_id: &machine.machine_id,
                fingerprint: fingerprint.clone(),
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
        let mut multiple = Vec::new();
        if single.is_none() {
            multiple.extend(sources.iter().flat_map(|source| {
                std::iter::successors(Some(*source), |source| source.0.dependent.as_ref())
            }));
            multiple.sort_unstable_by_key(|source| source.identity());
            multiple.dedup_by_key(|source| source.identity());
        }
        let _guards: Vec<_> = multiple.iter().map(|source| source.lock_commit()).collect();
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
        persist().or_else(|error| reconcile(&error)?.ok_or(error))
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

type SnapshotValue<T, Tag> = Arc<(u64, Option<Tag>, Arc<T>)>;
type SnapshotRows<T, Tag> = Arc<std::sync::Mutex<ObjectRows<(), u64, SnapshotValue<T, Tag>>>>;

// Lease and row share one entry keyed by scope and value/tag types.
type SnapshotEntry<T, Tag> = (Mutex<()>, SnapshotRows<T, Tag>);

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
    pub(crate) fn object_rows<K, S, V>(&self, name: &str) -> ObjectView<K, S, V>
    where
        K: Send + Sync + 'static,
        S: Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        ObjectView::new(self.source_entry(name, std::sync::Mutex::default))
    }

    pub(crate) async fn snapshot<T: Send + Sync + 'static, E, Fut>(
        &self, scope: &str, read: impl Fn() -> Fut,
    ) -> Result<Arc<T>, E>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        self.snapshot_if(
            scope,
            || async { None::<String> },
            || async { read().await.map(|snapshot| (snapshot, true)) },
        )
        .await
    }

    /// Cache only a complete projection at the confirmed source and dependency
    /// revisions. An incomplete scan can still return the facts it found.
    pub(crate) async fn snapshot_if<T, E, Tag, Fut, Vut>(
        &self,
        scope: &str,
        version: impl Fn() -> Vut,
        read: impl Fn() -> Fut,
    ) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
        Tag: Eq + Send + Sync + 'static,
        Fut: Future<Output = Result<(T, bool), E>>,
        Vut: Future<Output = Option<Tag>>,
    {
        self.observe_snapshot(
            scope,
            ReconcileSnapshot::Cached,
            None,
            None,
            version,
            |_| read(),
        )
        .await
        .map(|value| value.expect("foreground snapshot always reads"))
    }

    /// Seed a newly created source with the confirmed facts from its open.
    pub(crate) fn seed_snapshot<T, Tag>(&self, scope: &str, snapshot: T, tag: Option<Tag>)
    where
        T: Send + Sync + 'static,
        Tag: Send + Sync + 'static,
    {
        self.source_entry(scope, || {
            let (lease, rows) = SnapshotEntry::default();
            ObjectView::new(rows.clone())
                .append((), Arc::new((self.revision(), tag, Arc::new(snapshot))));
            (lease, rows)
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
        self.observe_snapshot(
            scope,
            mode,
            required_revision,
            Some(T::eq),
            || async { tag.cloned() },
            |prior| async { read(prior).await.map(|value| (value, true)) },
        )
        .await
    }

    async fn observe_snapshot<T, Tag, E, Fut, Vut>(
        &self,
        scope: &str,
        mode: ReconcileSnapshot,
        required_revision: Option<u64>,
        compare: Option<fn(&T, &T) -> bool>,
        version: impl Fn() -> Vut,
        read: impl Fn(Option<Arc<T>>) -> Fut,
    ) -> Result<Option<Arc<T>>, E>
    where
        T: Send + Sync + 'static,
        Tag: PartialEq + Send + Sync + 'static,
        Fut: Future<Output = Result<(T, bool), E>>,
        Vut: Future<Output = Option<Tag>>,
    {
        let entry = self.source_entry(scope, SnapshotEntry::<T, Tag>::default);
        let (lease, rows) = entry.as_ref();
        let rows = ObjectView::new(rows.clone());
        // Asynchronous dependency stamps are read under the observation lease.
        // For an already observed tag, a warm reader can reuse the current value.
        let mut observing = if compare.is_none() {
            Some(lease.lock().await)
        } else {
            None
        };
        let background = mode == ReconcileSnapshot::Background;
        retry_confirmed_read!(self, |revision, stable| 'read: {
            if required_revision.is_some_and(|expected| expected != revision) {
                return Ok(None);
            }
            let tag = version().await;
            let prior = rows.get(&()).filter(|accepted| accepted.0 == revision);
            let prior = prior.as_deref();
            if !stable() || background && prior.is_none() {
                if background {
                    return Ok(None);
                }
                break 'read;
            }
            if let Some((_, _, view)) = prior.filter(|(_, accepted, _)| {
                mode == ReconcileSnapshot::Cached && *accepted == tag
            }) {
                return Ok(Some(view.clone()));
            }
            if observing.is_none() {
                observing = Some(lease.lock().await);
                break 'read;
            }
            let loaded = read(prior.map(|(_, _, view)| view.clone())).await;
            if compare.is_none() && version().await != tag {
                break 'read;
            }
            let committed = self.commit_at(revision, || {
                let (next, cacheable) = loaded?;
                let (view, changed) = match prior.zip(compare) {
                    Some(((_, _, view), equal)) if equal(view, &next) => (view.clone(), false),
                    _ => (Arc::new(next), compare.is_some() && prior.is_some()),
                };
                if cacheable {
                    rows.append(
                        (),
                        Arc::new((revision + u64::from(changed), tag, view.clone())),
                    );
                }
                Ok((view, changed))
            })?;
            if committed.is_some() || background {
                return Ok(committed);
            }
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
        let Self::Version(value) = self else {
            return None;
        };
        Some(value)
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
        key: impl Into<String>,
        data: impl serde::Serialize,
        version: impl Into<Arc<str>>,
    ) -> Result<()> {
        self.objects.insert(
            key.into(),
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
            let removed = !self.objects.contains_key(key) && !self.retained.contains(key);
            if send && removed {
                ops.push(SyncOp::Remove { key: key.clone() });
            }
            !removed
        });
        for (key, (proof, body)) in &self.objects {
            if known.get(key) != Some(proof) {
                known.insert(key.clone(), proof.clone());
                if send {
                    ops.push(SyncOp::Put {
                        key: key.clone(),
                        value: body.as_ref().clone(),
                    });
                }
            }
        }
        ops
    }
}

const SYNC_REVOKED: &str = "sync authorization revoked";
pub(crate) const INVALID_HINTS: &str = "invalid recovery hints for this scope";

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let request: SyncRead = require_request!(
        stream, stream.read_json(genehub_proto::MAX_SYNC_MESSAGE_BYTES).await?,
        _ => "invalid sync request"
    );
    let caller = services.principal();
    let view = registry::view_registration(&request.scope);
    let (code, message) = match view {
        _ if !caller.is_full() && (request.watch || !view.is_some_and(|v| v.preview_share)) => (
            ErrorCode::Forbidden,
            "preview share does not allow this operation",
        ),
        None => (ErrorCode::NotFound, "unknown sync scope"),
        Some(view) if request.watch && !supports_watch(view) => (ErrorCode::BadRequest, INVALID_HINTS),
        Some(view) if view.human_only && caller.session_controller_id().is_some() => (
            ErrorCode::Forbidden,
            "Agent requests require a human connection",
        ),
        Some(view) => {
            return crate::router::views::serve(stream, services, &caller, &request, view).await
        }
    };
    stream.send_error(code, message).await
}

fn supports_watch(view: &registry::ViewRegistration) -> bool {
    view.semantics() == registry::ViewSemantics::PersistentView
}

pub(crate) enum ReadPolicy<'a> {
    Cached,
    Query(Option<&'a str>),
}

pub(crate) async fn publish_view<F>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: Option<&Projection>,
    request: &SyncRead,
    view: &registry::ViewRegistration,
    policy: ReadPolicy<'_>,
    read: impl Fn(Option<u64>, Arc<ConfirmedObjects>) -> F,
) -> Result<()>
where
    F: Future<Output = crate::router::ProtocolResult<Snapshot>>,
{
    let maximum = super::sync_publication::frame_limit(Some(view));
    let admitted = || services.stream_admitted(StreamMethod::Sync);
    let mut changes = source.filter(|_| request.watch).map(Projection::subscribe);
    let mut cursor = None;
    let known_items = request.known_items.iter().flatten();
    let mut known = Arc::new(
        known_items
            .map(|(key, version)| (key.clone(), ObjectProof::Version(version.as_str().into())))
            .collect::<ConfirmedObjects>(),
    );
    let mut published_version = None;
    loop {
        let initial = published_version.is_none();
        if let Some(changes) = &mut changes {
            changes.mark_unchanged();
        }
        let attempt = || read(cursor, known.clone());
        let uncached = || async { attempt().await.map(Arc::new) };
        let projected = match (&policy, source.filter(|_| !view.indexed)) {
            (ReadPolicy::Cached, Some(source)) => source.snapshot(view.scope, attempt).await,
            (ReadPolicy::Query(key), Some(source)) => source.query(*key, |_| uncached()).await,
            _ => uncached().await,
        };
        let projected = match projected {
            Ok(value) => value,
            Err(error) => return match (changes.is_some(), initial) {
                (false, _) => stream.send_protocol_error(error).await,
                (true, true) => stream.send_error_at(503, ErrorCode::Internal, error.message).await,
                (true, false) => Err(anyhow::anyhow!(error.message)),
            },
        };
        if !admitted() {
            if initial {
                return stream.send_error(ErrorCode::Forbidden, SYNC_REVOKED).await;
            }
            break;
        }
        cursor = projected.cursor;
        let version = projected
            .version
            .as_deref()
            .context("sync snapshot is missing its confirmed version")?;
        let indexed = cursor.is_some();
        let reset = initial && projected.needs_reset(request, version);
        let ops = if indexed || published_version.as_deref() != Some(version) {
            projected.apply(Arc::make_mut(&mut known), indexed || !initial || reset)
        } else {
            Vec::new()
        };
        if initial || !ops.is_empty() {
            let batch = SyncBatch {
                version: version.to_owned(),
                base_version: published_version.take(),
                reset,
                ops,
                complete: true,
            };
            let reconnect_limit = (indexed && !initial).then_some(16 * (128 * 1024 - 4096));
            let frames = match prepare_frames(
                &batch,
                maximum,
                genehub_proto::MAX_SYNC_READ_BYTES,
                reconnect_limit,
            )
            .await
            {
                Ok(Some(frames)) => frames,
                Ok(None) => break,
                Err(error) if initial => {
                    return stream
                        .send_error_at(413, ErrorCode::BadRequest, error.to_string())
                        .await;
                }
                Err(error) => return Err(error),
            };
            if initial {
                if !admitted() {
                    return stream.send_error(ErrorCode::Forbidden, SYNC_REVOKED).await;
                }
                stream.respond_messages(Value::Null).await?;
            }
            for body in frames {
                anyhow::ensure!(admitted(), SYNC_REVOKED);
                stream.write(&body?).await?;
            }
            published_version = Some(batch.version);
        }
        let Some(changes) = changes.as_mut() else { break };
        if changes.changed().await.is_err() {
            break;
        }
        let debounce = view.debounce_ms.max(u64::from(indexed) * 100);
        if debounce != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(debounce)).await;
        }
    }
    stream.finish().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            .snapshot_if(
                "commit-visibility",
                || async {
                    if !advanced.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        source
                            .commit_confirmed(|| Ok::<_, anyhow::Error>(()), |_| {})
                            .unwrap();
                    }
                    None::<String>
                },
                || async { Snapshot::single("value", &"later").map(|snapshot| (snapshot, true)) },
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
        let mut selection = SourceRead::test_source("machine").indexed(3);
        assert_eq!(selection.version.as_deref(), Some("0"));
        assert_eq!(selection.cursor, Some(3));
        selection.retain("unreadable".into());
        selection
            .put("same", Value::Null, "unchanged")
            .unwrap();
        selection
            .put("changed", Value::Bool(true), "current")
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
            .snapshot::<Snapshot, anyhow::Error, _>("devices", || async {
                panic!("a current version needs no data read")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&before, &again));

        let independent = second.snapshot("devices", rows).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &independent));
        first.invalidate();
        let after = first
            .snapshot::<Snapshot, anyhow::Error, _>("devices", || async {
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
            .snapshot::<Snapshot, anyhow::Error, _>("processes:workspace:left", || async {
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
            .snapshot_if(
                "rounds",
                || async { Some(revision.get()) },
                || async {
                    Snapshot::single("rounds", &revision.get()).map(|snapshot| (snapshot, true))
                },
            )
            .await
            .unwrap();
        let warm = source
            .snapshot_if::<Snapshot, anyhow::Error, _, _, _>(
                "rounds",
                || async { Some(revision.get()) },
                || async { panic!("a current durable version must not load again") },
            )
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &warm));

        let changed = source
            .snapshot_if(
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
                || async {
                    Snapshot::single("rounds", &revision.get()).map(|snapshot| (snapshot, true))
                },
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
            .snapshot_if(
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
                    .map(|snapshot| (snapshot, true))
                },
            )
            .await
            .unwrap();

        assert_eq!(snapshot.objects["catalog"].1["version"], "v2");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);

        let cached = source
            .snapshot_if::<Snapshot, anyhow::Error, _, _, _>(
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
            .snapshot_if(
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
                || async {
                    Snapshot::single("workspace", &value.get()).map(|snapshot| (snapshot, true))
                },
            )
            .await
            .unwrap();
        assert_eq!(
            latest.value::<String>("workspace").unwrap().as_deref(),
            Some("after")
        );
    }

    #[tokio::test]
    async fn a_failed_read_preserves_only_the_matching_confirmed_snapshot() {
        let source = Projection::default();
        source.seed_snapshot("rounds", vec![1_u32], Some(1_u64));
        let unreadable = || async { Err::<(Vec<u32>, bool), _>(anyhow::anyhow!("unreadable")) };
        let version = || async { Some(1_u64) };
        assert!(source
            .snapshot_if("rounds", || async { Some(2_u64) }, unreadable)
            .await
            .is_err());
        let confirmed = source
            .snapshot_if("rounds", version, unreadable)
            .await
            .unwrap();
        assert_eq!(confirmed.as_slice(), &[1]);
        source.invalidate();
        assert!(source
            .snapshot_if("rounds", version, unreadable)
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
            .snapshot_if::<Snapshot, anyhow::Error, _, _, _>(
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
        let batch = SyncBatch {
            version: new.version.unwrap(), base_version: old.version.clone(), reset: false, ops,
            complete: true,
        };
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
            let batch = SyncBatch {
                version: known_version.unwrap().to_owned(), base_version: None, reset, ops,
                complete: true,
            };
            assert!(batch.complete && batch.base_version.is_none());
            assert_eq!(batch.reset, expected != 0);
            assert_eq!(batch.ops.len(), expected);
        }
    }
}
