use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Weak};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, SyncBatch, SyncOp, SyncRead};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex};

use super::endpoint::{send_error, PeerServices, ServerStream};
use super::sync_publication::Publication;
use crate::authz::StreamMethod;

pub(crate) const FOREIGN_CURSOR: &str = "use an unchanged nextCursor returned by session list on this machine";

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

/// Bind a continuation to the machine that issued it. The envelope is also
/// the opaque token published by session list, including across restarts.
pub(crate) struct SourceTokens<'a> {
    machine_id: &'a str,
    fingerprint: String,
}

impl<'a> SourceTokens<'a> {
    pub(crate) fn new(machine: &'a crate::config::MachineState) -> Self {
        Self { machine_id: &machine.machine_id, fingerprint: machine.fingerprint() }
    }

    pub(crate) fn encode(&self, cursor: &str) -> String {
        encode_cursor(SourceCursor {
            version: 1, machine_id: self.machine_id, fingerprint: &self.fingerprint, cursor,
        })
    }

    pub(crate) fn decode(&self, raw: &str) -> Option<String> {
        let cursor: SourceCursor<String> = decode_cursor(raw).ok()?;
        (cursor.version == 1 && cursor.machine_id == self.machine_id && cursor.fingerprint == self.fingerprint)
            .then_some(cursor.cursor)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionPageAnchor {
    pub(crate) version: u8,
    pub(crate) workspace: Option<String>,
    pub(crate) archived: bool,
    #[serde(default)]
    pub(crate) active_only: bool,
    pub(crate) activity_revision: Option<String>,
    pub(crate) at: i64,
    pub(crate) id: String,
    pub(crate) owner: String,
}

pub(crate) fn before_page<T>(
    mut items: Vec<T>, cursor: Option<&str>, limit: u32,
) -> Result<(Vec<T>, Option<String>)> {
    let len = items.len();
    let end = match cursor {
        None => len,
        Some(cursor) => cursor.strip_prefix("before:").and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid trunk cursor"))?.min(len),
    };
    let start = end.saturating_sub(limit.clamp(1, 100) as usize);
    items.truncate(end);
    Ok((items.split_off(start), (start > 0).then(|| format!("before:{start}"))))
}

pub(super) type Objects = BTreeMap<String, Value>;

/// Version and change stream for one source of durable or runtime objects.
#[derive(Default)]
pub(crate) struct Projection {
    invalidation: Arc<watch::Sender<u64>>,
}

impl Projection {
    pub(crate) fn revision(&self) -> u64 { *self.invalidation.borrow() }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.invalidation.subscribe()
    }

    pub(crate) fn invalidate(&self) {
        self.invalidation.send_modify(|version| *version += 1);
    }

    /// The caller holds the source's write lock through persistence and publication.
    pub(crate) fn commit(&self, persist: impl FnOnce() -> Result<()>) -> Result<()> {
        persist()?;
        self.invalidate();
        Ok(())
    }
}

type SourceSnapshot = Arc<Mutex<Option<(u64, Arc<Snapshot>)>>>;
type SourceEntry = (Weak<watch::Sender<u64>>, SourceSnapshot);

/// The daemon owns published snapshots in one place. Source handles carry only
/// invalidation, and a retired source is evicted at the next insertion.
#[derive(Default)]
pub(crate) struct ObjectStore {
    sources: std::sync::Mutex<BTreeMap<(usize, &'static str), SourceEntry>>,
}

impl ObjectStore {
    pub(crate) async fn snapshot(
        &self,
        (source, scope): (&Projection, &'static str),
        read: impl Future<Output = Result<Objects>>,
    ) -> Result<Arc<Snapshot>> {
        // A weak pointer preserves source identity until eviction. Different
        // scopes can observe the same source revision with different objects.
        let id = (Arc::as_ptr(&source.invalidation) as usize, scope);
        let entry = {
            let mut sources = self.sources.lock().expect("sync object store lock");
            if let Some((_, entry)) = sources.get(&id) {
                entry.clone()
            } else {
                sources.retain(|_, (live, _)| live.strong_count() > 0);
                let entry = SourceSnapshot::default();
                sources.insert(
                    id,
                    (Arc::downgrade(&source.invalidation), entry.clone()),
                );
                entry
            }
        };
        let mut current = entry.lock().await;
        let generation = *source.invalidation.borrow();
        if let Some((cached_generation, view)) = current.as_ref() {
            if *cached_generation == generation {
                return Ok(view.clone());
            }
        }
        let view = Arc::new(Snapshot::new(read.await?)?);
        *current = Some((generation, view.clone()));
        Ok(view)
    }
}

pub(crate) struct Snapshot {
    pub(crate) objects: Objects,
    version: String,
}

impl Snapshot {
    fn new(objects: Objects) -> Result<Self> {
        let version = format!("{:x}", Sha256::digest(serde_json::to_vec(&objects)?));
        Ok(Self { objects, version })
    }

    fn batch(&self, base: Option<&Self>, known: Option<&str>) -> SyncBatch {
        let reset = base.is_none() && known != Some(self.version.as_str());
        let ops = if reset || base.is_some_and(|previous| previous.version != self.version) {
            object_changes(base.map(|view| &view.objects), &self.objects, &self.objects, |_| false)
        } else {
            Vec::new()
        };
        SyncBatch {
            complete: true,
            version: self.version.clone(),
            base_version: base.map(|view| view.version.clone()),
            reset,
            ops,
        }
    }
}

/// A view may confirm only the selected rows. Unreadable rows and rows outside
/// the selection retain the receiver's last confirmed value.
pub(crate) struct Selection {
    cursor: u64,
    rows: Objects,
    versions: BTreeMap<String, String>,
    unconfirmed: BTreeSet<String>,
}

impl Selection {
    pub(crate) fn new(cursor: u64) -> Self {
        Self { cursor, rows: Objects::new(), versions: BTreeMap::new(), unconfirmed: BTreeSet::new() }
    }

    pub(crate) fn put(
        &mut self, key: String, data: impl serde::Serialize, version: String,
    ) -> Result<()> {
        self.rows.insert(key.clone(), serde_json::to_value(data)?);
        self.versions.insert(key, version);
        Ok(())
    }

    pub(crate) fn retain(&mut self, key: String) {
        self.unconfirmed.insert(key);
    }

    fn apply(self, known: &mut BTreeMap<String, String>) -> Vec<SyncOp> {
        let ops = object_changes(Some(known), &self.versions, &self.rows, |key| self.unconfirmed.contains(key));
        known.retain(|key, _| self.versions.contains_key(key) || self.unconfirmed.contains(key));
        known.extend(self.versions);
        ops
    }
}

fn object_changes<V: PartialEq>(
    previous: Option<&BTreeMap<String, V>>,
    current: &BTreeMap<String, V>,
    rows: &Objects,
    retain: impl Fn(&str) -> bool,
) -> Vec<SyncOp> {
    let removals = previous.into_iter().flat_map(BTreeMap::keys)
        .filter(|key| !current.contains_key(*key) && !retain(key))
        .map(|key| SyncOp::Remove { key: key.clone() });
    let updates = rows.iter()
        .filter(|(key, _)| previous.and_then(|old| old.get(*key)) != current.get(*key))
        .map(|(key, value)| SyncOp::Put { key: key.clone(), value: value.clone() });
    removals.chain(updates).collect()
}

enum Projected {
    Snapshot(Arc<Snapshot>),
    Selection(Selection),
}

fn may_publish(services: &PeerServices) -> bool {
    services.admission_valid() && services.principal().permits_stream(StreamMethod::Sync)
}

async fn send_revoked(stream: &mut ServerStream) -> Result<()> {
    let message = "sync authorization revoked";
    send_error(stream, 403, ErrorCode::Forbidden, message).await
}

async fn invalid_view(stream: &mut ServerStream, message: impl Into<String>) -> Result<()> {
    send_error(stream, 400, ErrorCode::BadRequest, message).await
}

enum Source<'a> {
    Fixed(&'a Projection),
    Session(Arc<Projection>),
    Workspace(Arc<super::workspace_views::ObservedView>),
}

impl Source<'_> {
    fn projection(&self) -> &Projection {
        match self {
            Self::Fixed(source) => source,
            Self::Session(source) => source,
            Self::Workspace(view) => &view.source,
        }
    }
}

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    use genehub_proto::registry::{view_registration, ViewMode};

    let body = stream
        .read_body(genehub_proto::MAX_SYNC_MESSAGE_BYTES)
        .await?;
    let mut request: SyncRead = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return invalid_view(stream, "invalid sync request").await,
    };
    let Some(view) = view_registration(&request.scope) else {
        return send_error(stream, 404, ErrorCode::NotFound, "unknown sync scope").await;
    };
    let state = &services.state;
    let caller = services.principal();
    if view.human_only && caller.session_controller_id().is_some() {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "Agent requests require a human connection",
        )
        .await;
    }
    let workspace = if matches!(view.mode, ViewMode::FileTree | ViewMode::Git) {
        match serde_json::from_value::<super::workspace_views::View>(
            json!({"mode": view.mode, "query": request.query.take()}),
        ) {
            Ok(scope) => Some(scope),
            Err(_) => return invalid_view(stream, "invalid workspace view query").await,
        }
    } else {
        None
    };
    if request.known_items.is_some() && view.mode != ViewMode::Directory {
        let message = if workspace.is_some() {
            "invalid workspace observation scope"
        } else {
            "invalid recovery hints for this scope"
        };
        return invalid_view(stream, message).await;
    }
    let source = match (&workspace, view.mode, request.watch) {
        (Some(super::workspace_views::View::FileTree { depth, .. }), _, true)
            if *depth != Some(1) =>
        {
            return invalid_view(stream, "invalid workspace observation scope").await
        }
        (Some(scope), _, true) => match state.workspace_views.observe(state, scope.clone()).await {
            Ok(Some(source)) => Some(Source::Workspace(source)),
            Ok(None) => {
                return send_error(
                    stream,
                    429,
                    ErrorCode::BadRequest,
                    "workspace observation budget is full",
                )
                .await
            }
            Err(error) => return invalid_view(stream, error.to_string()).await,
        },
        (_, ViewMode::Directory, _) if request.known.is_none() && request.query.as_ref().is_none_or(Value::is_boolean) => {
            let valid = request.known_items.as_ref().is_none_or(|known| {
                known.len() <= 16_096 && known.iter().all(|(key, version)| key.len() <= 900 && version.len() <= 66)
            });
            if !valid { return invalid_view(stream, "invalid cached read set").await; }
            Some(Source::Fixed(state.sessions.summary_source()))
        }
        (_, ViewMode::SessionWatch(view), true) => {
            let Ok(query) = serde_json::from_value::<genehub_proto::SessionQuery>(
                request.query.clone().unwrap_or_default(),
            ) else {
                return invalid_view(stream, "invalid view query").await;
            };
            match state.sessions.observe_view(&query.session_id, view).await {
                Ok(source) => Some(Source::Session(source)),
                Err(error) => {
                    return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await
                }
            }
        }
        (_, mode, watch)
            if request.query.is_none()
                && (mode == ViewMode::NativeWatch || mode == ViewMode::Processes && watch) =>
        {
            Some(Source::Fixed(
                crate::router::views::registered_projection(state, &request.scope)
                    .expect("a registered watch supplies its source"),
            ))
        }
        (Some(_), _, false) | (None, ViewMode::NativeRead | ViewMode::SessionWatch(_), false) => {
            None
        }
        (None, ViewMode::Processes, false) if request.known.is_none() => None,
        _ => return invalid_view(stream, "invalid recovery hints for this scope").await,
    };
    let read = || async {
        if let Some(scope) = &workspace {
            scope
                .snapshot(state)
                .await
                .map_err(crate::router::protocol_failure)
        } else {
            crate::router::views::snapshot(state, &caller, &request.scope, request.query.clone())
                .await
        }
    };
    let Some(source) = source else {
        return read_snapshot(stream, services, &request, read().await).await;
    };
    let source = source.projection();
    let _observation = (view.mode == ViewMode::Processes).then(|| {
        if request.known.is_some() || source.invalidation.receiver_count() == 0 {
            source.invalidate();
        }
        state.processes.observation.open(
            &state.processes,
            caller.is_full(),
            &state.paths.root.join("service-previews"),
        )
    });
    let (read, workspace, request) = (&read, &workspace, &request);
    handle_projection(stream, services, source, request, |after, refs| async move {
        if view.mode == ViewMode::Directory {
            return state.sessions.summary_selection(state, &refs, after, request.query.as_ref().and_then(Value::as_bool))
                .await.map(Projected::Selection);
        }
        state.sync_objects.snapshot((source, view.scope), async {
            match read().await {
                Ok(objects) => Ok(objects),
                Err(error) if workspace.is_some() => Ok(Objects::from([(
                    "error".into(), serde_json::to_value(error)?,
                )])),
                Err(error) => Err(anyhow::anyhow!(error.message)),
            }
        }).await.map(Projected::Snapshot)
    }).await
}

async fn read_snapshot(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: &SyncRead,
    result: Result<Objects, genehub_proto::ProtocolError>,
) -> Result<()> {
    let objects = match result {
        Ok(objects) => objects,
        Err(error) => return super::endpoint::send_protocol_error(stream, error).await,
    };
    let snapshot = Snapshot::new(objects)?;
    let batch = snapshot.batch(None, request.known.as_deref());
    if publish(stream, services, &batch, snapshot_limit(request), true).await? {
        stream.finish().await?;
    }
    Ok(())
}

fn snapshot_limit(request: &SyncRead) -> usize {
    if genehub_proto::registry::view_registration(&request.scope)
        .is_some_and(genehub_proto::registry::ViewRegistration::bulk_read)
    {
        genehub_proto::MAX_SYNC_READ_BYTES
    } else {
        genehub_proto::MAX_SYNC_MESSAGE_BYTES
    }
}

async fn handle_projection<F>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: &Projection,
    request: &SyncRead,
    read: impl Fn(Option<u64>, Arc<BTreeMap<String, String>>) -> F,
) -> Result<()>
where
    F: Future<Output = Result<Projected>>,
{
    let mut changes = source.subscribe();
    let maximum = snapshot_limit(request);
    let mut last = None;
    let mut cursor = None;
    let mut known = Arc::new(request.known_items.clone().unwrap_or_default());
    let mut published_version = None;
    let mut initial = true;
    loop {
        let revision = *changes.borrow_and_update();
        let projected = match read(cursor, known.clone()).await {
            Ok(value) => value,
            Err(error) if initial => {
                return send_error(stream, 503, ErrorCode::Internal, error.to_string()).await;
            }
            Err(error) => return Err(error),
        };
        if !may_publish(services) {
            if initial { return send_revoked(stream).await; }
            break;
        }
        let batch = match projected {
            Projected::Snapshot(snapshot) => {
                let batch = snapshot.batch(last.as_deref(), request.known.as_deref());
                last = Some(snapshot);
                batch
            }
            Projected::Selection(selection) => {
                cursor = Some(selection.cursor);
                SyncBatch {
                    ops: selection.apply(Arc::make_mut(&mut known)),
                    version: revision.to_string(),
                    base_version: published_version.clone(),
                    complete: true,
                    reset: initial && request.known_items.is_none(),
                }
            }
        };
        if initial || !batch.ops.is_empty() {
            // An oversized change starts a fresh snapshot on the same carrier.
            // A slow observer never holds a publisher's queue.
            if cursor.is_some() && !initial
                && super::sync_publication::encoded_len(&batch)? > 16 * (128 * 1024 - 4096)
            {
                break;
            }
            if !publish(stream, services, &batch, maximum, initial).await? {
                return Ok(());
            }
            published_version = Some(batch.version);
        }
        initial = false;
        if !request.watch || changes.changed().await.is_err() {
            break;
        }
        let debounce = if request.scope == "round.latest" { 125 } else if cursor.is_some() { 100 } else { 0 };
        if debounce != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(debounce)).await;
        }
    }
    stream.finish().await
}

async fn publish(
    stream: &mut ServerStream,
    services: &PeerServices,
    batch: &SyncBatch,
    maximum: usize,
    initial: bool,
) -> Result<bool> {
    let publication =
        match Publication::prepare(batch, maximum, genehub_proto::MAX_SYNC_READ_BYTES).await {
            Ok(publication) => publication,
            Err(error) if initial => {
                send_error(stream, 413, ErrorCode::BadRequest, error.to_string()).await?;
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
    if initial {
        if !may_publish(services) {
            send_revoked(stream).await?;
            return Ok(false);
        }
        respond(stream).await?;
    }
    for body in publication.frames() {
        anyhow::ensure!(may_publish(services), "sync authorization revoked");
        write_message_body(stream, &body?).await?;
    }
    Ok(true)
}

async fn write_message_body(stream: &mut ServerStream, body: &[u8]) -> Result<()> {
    stream
        .write(&(u32::try_from(body.len())?.to_be_bytes()))
        .await?;
    stream.write(body).await
}

async fn respond(stream: &mut ServerStream) -> Result<()> {
    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({"codec": "json-u32be"}),
            body_length: None,
            error: None,
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_snapshot_retains_unreadable_keys_and_deletes_confirmed_absences() {
        let mut known = BTreeMap::from([
            ("unreadable".into(), "old".into()), ("gone".into(), "old".into()),
            ("same".into(), "unchanged".into()), ("changed".into(), "old".into()),
        ]);
        let mut selection = Selection::new(3);
        selection.retain("unreadable".into());
        selection.put("same".into(), Value::Null, "unchanged".into()).unwrap();
        selection.put("changed".into(), Value::Bool(true), "current".into()).unwrap();
        assert_eq!(selection.apply(&mut known), vec![
            SyncOp::Remove { key: "gone".into() },
            SyncOp::Put { key: "changed".into(), value: Value::Bool(true) },
        ]);
        assert_eq!(known.get("unreadable").map(String::as_str), Some("old"));
        assert_eq!(known.get("changed").map(String::as_str), Some("current"));
    }

    #[test]
    fn backward_pages_return_the_same_opaque_cursor_and_move_selected_values() {
        let read = |cursor, limit| before_page((0..5).collect(), cursor, limit).unwrap();
        let (tail, previous) = read(None, 2);
        assert_eq!(tail, [3, 4]);
        assert_eq!(previous.as_deref(), Some("before:3"));
        assert_eq!(read(Some("before:3"), 2), (vec![1, 2], Some("before:1".into())));
        assert_eq!(read(Some("before:1"), 2), (vec![0], None));
        assert_eq!(read(Some("before:9"), 0), (vec![4], Some("before:4".into())));
        assert!(before_page(vec![0], Some("after:2"), 2).is_err());
    }

    #[test]
    fn machine_bound_cursors_preserve_cli_bytes_and_reject_foreign_owners() {
        let codec = SourceTokens { machine_id: "machine", fingerprint: "identity".into() };
        let token = codec.encode("sequence:3");
        assert_eq!(token, "eyJ2ZXJzaW9uIjoxLCJtYWNoaW5lX2lkIjoibWFjaGluZSIsImZpbmdlcnByaW50IjoiaWRlbnRpdHkiLCJjdXJzb3IiOiJzZXF1ZW5jZTozIn0");
        assert_eq!(codec.decode(&token).as_deref(), Some("sequence:3"));
        let foreign = SourceTokens { machine_id: "other", fingerprint: "identity".into() };
        assert!(foreign.decode(&token).is_none());
        let replaced_identity = SourceTokens { machine_id: "machine", fingerprint: "other".into() };
        assert!(replaced_identity.decode(&token).is_none());
    }

    #[tokio::test]
    async fn source_objects_share_one_version_and_retire_with_the_source() {
        let store = ObjectStore::default();
        let first = Projection::default();
        let second = Projection::default();
        let rows = || async {
            Ok(Objects::from([(
                "device".into(),
                json!({"connected": false}),
            )]))
        };
        let before = store.snapshot((&first, "devices"), rows()).await.unwrap();
        let again = store
            .snapshot((&first, "devices"), async {
                panic!("a current version needs no data read")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&before, &again));

        let independent = store.snapshot((&second, "devices"), rows()).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &independent));
        first.invalidate();
        let after = store
            .snapshot((&first, "devices"), async {
                Ok(Objects::from([(
                    "device".into(),
                    json!({"connected": true}),
                )]))
            })
            .await
            .unwrap();
        assert!(
            matches!(after.batch(Some(&before), None).ops.as_slice(), [SyncOp::Put { key, value }]
            if key == "device" && value["connected"] == true)
        );

        let retired = Arc::as_ptr(&first.invalidation) as usize;
        drop(first);
        store
            .snapshot((&Projection::default(), "devices"), rows())
            .await
            .unwrap();
        assert!(!store.sources.lock().unwrap().keys().any(|(source, _)| *source == retired));
    }

    #[tokio::test]
    async fn views_on_one_source_never_share_their_cached_objects() {
        let store = ObjectStore::default();
        let source = Projection::default();
        for key in ["file-access", "directory", "file-access", "directory"] {
            let snapshot = store.snapshot((&source, key), async {
                Ok(Objects::from([(key.into(), Value::String(key.into()))]))
            }).await.unwrap();
            assert_eq!(snapshot.objects, Objects::from([(key.into(), Value::String(key.into()))]));
        }
    }

    #[test]
    fn object_updates_replace_the_value_against_the_last_confirmed_version() {
        let old = Snapshot::new(Objects::from([("small".into(), json!({"status": "pending", "obsolete": true}))])).unwrap();
        let new = Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let batch = new.batch(Some(&old), None);
        assert_eq!(batch.base_version.as_deref(), Some(old.version.as_str()));
        assert_eq!(batch.ops, [SyncOp::Put { key: "small".into(), value: json!({"status": "done"}) }]);
    }

    #[test]
    fn reconnect_confirms_known_version_and_replaces_unknown_version() {
        let snapshot = Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let known = snapshot.batch(None, Some(&snapshot.version));
        assert!(known.complete && !known.reset && known.ops.is_empty());
        let unknown = snapshot.batch(None, Some("different"));
        assert!(unknown.complete && unknown.reset && unknown.base_version.is_none());
        assert_eq!(unknown.ops.len(), 1);
    }
}
