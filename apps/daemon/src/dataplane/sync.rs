use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Weak};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, SyncBatch, SyncOp, SyncRead};
use serde_json::{json, Value};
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
#[derive(Clone, Default)]
pub(crate) struct Projection {
    pub(super) invalidation: Arc<watch::Sender<u64>>,
}

impl Projection {
    pub(crate) fn revision(&self) -> u64 { *self.invalidation.borrow() }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.invalidation.subscribe()
    }

    pub(crate) fn invalidate(&self) {
        self.invalidation.send_modify(|version| *version += 1);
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

/// Indexed objects carry their durable version. Other views compare content.
#[derive(Clone, PartialEq)]
pub(crate) enum ObjectProof {
    Version(String),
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

pub(crate) struct Snapshot {
    objects: BTreeMap<String, (ObjectProof, Arc<Value>)>,
    version: Option<String>,
    cursor: Option<u64>,
    retained: BTreeSet<String>,
}

impl Snapshot {
    fn new(objects: Objects) -> Result<Self> {
        let version = super::object_versions::object_version(&objects)?;
        let objects = objects.into_iter().map(|(key, value)| {
            let body = Arc::new(value);
            (key, (ObjectProof::Content(body.clone()), body))
        }).collect();
        Ok(Self { objects, version: Some(version), cursor: None, retained: BTreeSet::new() })
    }

    pub(crate) fn indexed(cursor: u64) -> Self {
        Self { objects: BTreeMap::new(), version: None, cursor: Some(cursor), retained: BTreeSet::new() }
    }

    pub(crate) fn put(&mut self, key: String, data: impl serde::Serialize, version: String) -> Result<()> {
        self.objects.insert(key, (ObjectProof::Version(version), Arc::new(serde_json::to_value(data)?)));
        Ok(())
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.objects.iter().map(|(key, (_, body))| (key, body.as_ref()))
    }

    pub(crate) fn retain(&mut self, key: String) {
        self.retained.insert(key);
    }

    fn needs_reset(&self, request: &SyncRead, version: &str) -> bool {
        if self.cursor.is_some() { request.known_items.is_none() }
        else { request.known.as_deref() != Some(version) }
    }

    fn apply(&self, known: &mut ConfirmedObjects, send: bool) -> Vec<SyncOp> {
        let mut ops = Vec::new();
        known.retain(|key, _| {
            let keep = self.objects.contains_key(key) || self.retained.contains(key);
            if send && !keep { ops.push(SyncOp::Remove { key: key.clone() }); }
            keep
        });
        for (key, (proof, body)) in &self.objects {
            if known.get(key) == Some(proof) { continue; }
            known.insert(key.clone(), proof.clone());
            if send { ops.push(SyncOp::Put { key: key.clone(), value: body.as_ref().clone() }); }
        }
        ops
    }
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
    let maximum = if view.bulk_read() {
        genehub_proto::MAX_SYNC_READ_BYTES
    } else {
        genehub_proto::MAX_SYNC_MESSAGE_BYTES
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
    // The workspace lease owns the native filesystem observation for this stream.
    let mut _workspace_lease = None;
    let source = match (&workspace, view.mode, request.watch) {
        (Some(super::workspace_views::View::FileTree { depth, .. }), _, true)
            if *depth != Some(1) =>
        {
            return invalid_view(stream, "invalid workspace observation scope").await
        }
        (Some(scope), _, true) => match state.workspace_views.observe(state, scope.clone()).await {
            Ok(Some(lease)) => {
                let source = lease.source.clone();
                _workspace_lease = Some(lease);
                Some(source)
            }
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
        (_, ViewMode::Directory, _) if request.query.as_ref().is_none_or(Value::is_boolean) => {
            let valid = request.known_items.as_ref().is_none_or(|known| {
                known.len() <= 16_096 && known.iter().all(|(key, version)| key.len() <= 900 && version.len() <= 66)
            });
            if !valid { return invalid_view(stream, "invalid cached read set").await; }
            Some(state.sessions.summary_source().clone())
        }
        (_, ViewMode::SessionWatch, true) => {
            let Ok(query) = serde_json::from_value::<genehub_proto::SessionQuery>(
                request.query.clone().unwrap_or_default(),
            ) else {
                return invalid_view(stream, "invalid view query").await;
            };
            match state.sessions.session_source(&query.session_id).await {
                Ok(source) => Some(source),
                Err(error) => {
                    return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await
                }
            }
        }
        (_, mode, watch)
            if request.query.is_none()
                && (mode == ViewMode::NativeWatch || mode == ViewMode::Processes && watch) =>
        {
            Some(crate::router::views::registered_projection(state, &request.scope)
                .expect("a registered watch supplies its source").clone())
        }
        (Some(_), _, false) | (None, ViewMode::NativeRead | ViewMode::SessionWatch, false) => {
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
    let source = source.as_ref();
    let _observation = source.filter(|_| view.mode == ViewMode::Processes).map(|source| {
        if request.known.is_some() || source.invalidation.receiver_count() == 0 {
            source.invalidate();
        }
        state.processes.observation.open(
            &state.processes,
            &state.paths.root.join("service-previews"),
        )
    });
    let (read, request) = (&read, &request);
    handle_projection(stream, services, source, request, maximum, |after, refs| async move {
        if view.mode == ViewMode::Directory {
            return state.sessions.directory_snapshot(state, &refs, after, request.query.as_ref().and_then(Value::as_bool))
                .await.map(Arc::new).map_err(crate::router::protocol_failure);
        }
        let snapshot = if let Some(source) = source {
            state.sync_objects.snapshot((source, view.scope), async {
                match read().await {
                    Ok(objects) => Ok(objects),
                    Err(error) if matches!(view.mode, ViewMode::FileTree | ViewMode::Git) => {
                        Ok(Objects::from([("error".into(), serde_json::to_value(error)?)]))
                    }
                    Err(error) => Err(anyhow::anyhow!(error.message)),
                }
            }).await
        } else {
            Snapshot::new(read().await?).map(Arc::new)
        };
        snapshot.map_err(crate::router::protocol_failure)
    }).await
}

async fn handle_projection<F>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: Option<&Projection>,
    request: &SyncRead,
    maximum: usize,
    read: impl Fn(Option<u64>, Arc<ConfirmedObjects>) -> F,
) -> Result<()>
where
    F: Future<Output = Result<Arc<Snapshot>, genehub_proto::ProtocolError>>,
{
    let mut changes = source.map(Projection::subscribe);
    let mut cursor = None;
    let mut known: Arc<ConfirmedObjects> = Arc::new(request.known_items.iter().flatten()
        .map(|(key, version)| (key.clone(), ObjectProof::Version(version.clone()))).collect());
    let mut published_version = None;
    let mut initial = true;
    loop {
        let revision = changes.as_mut().map_or(0, |changes| *changes.borrow_and_update());
        let projected = match read(cursor, known.clone()).await {
            Ok(value) => value,
            Err(error) if source.is_none() => {
                return super::endpoint::send_protocol_error(stream, error).await;
            }
            Err(error) if initial => {
                return send_error(stream, 503, ErrorCode::Internal, error.message).await;
            }
            Err(error) => return Err(anyhow::anyhow!(error.message)),
        };
        if !may_publish(services) {
            if initial { return send_revoked(stream).await; }
            break;
        }
        cursor = projected.cursor;
        let version = projected.version.clone().unwrap_or_else(|| revision.to_string());
        let reset = initial && projected.needs_reset(request, &version);
        let ops = if cursor.is_some() || published_version.as_deref() != Some(version.as_str()) {
            projected.apply(Arc::make_mut(&mut known), cursor.is_some() || !initial || reset)
        } else { Vec::new() };
        let batch = confirmed_batch(version, published_version.clone(), reset, ops);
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
        let Some(changes) = changes.as_mut().filter(|_| request.watch) else { break; };
        if changes.changed().await.is_err() { break; }
        let debounce = match request.scope.as_str() { "agents" => 150, "round.latest" => 125, _ if cursor.is_some() => 100, _ => 0 };
        if debounce != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(debounce)).await;
        }
    }
    stream.finish().await
}

fn confirmed_batch(version: String, base_version: Option<String>, reset: bool, ops: Vec<SyncOp>) -> SyncBatch {
    SyncBatch { version, base_version, reset, ops, complete: true }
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
        stream.respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({"codec": "json-u32be"}),
            body_length: None,
            error: None,
        }).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_snapshot_retains_unreadable_keys_and_deletes_confirmed_absences() {
        let mut known = BTreeMap::from([
            ("unreadable".into(), ObjectProof::Version("old".into())), ("gone".into(), ObjectProof::Version("old".into())),
            ("same".into(), ObjectProof::Version("unchanged".into())), ("changed".into(), ObjectProof::Version("old".into())),
        ]);
        let mut selection = Snapshot::indexed(3);
        selection.retain("unreadable".into());
        selection.put("same".into(), Value::Null, "unchanged".into()).unwrap();
        selection.put("changed".into(), Value::Bool(true), "current".into()).unwrap();
        assert_eq!(selection.apply(&mut known, true), vec![
            SyncOp::Remove { key: "gone".into() },
            SyncOp::Put { key: "changed".into(), value: Value::Bool(true) },
        ]);
        assert_eq!(known.get("unreadable").and_then(ObjectProof::version), Some("old"));
        assert_eq!(known.get("changed").and_then(ObjectProof::version), Some("current"));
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
        let mut confirmed = ConfirmedObjects::new();
        before.apply(&mut confirmed, false);
        assert!(
            matches!(after.apply(&mut confirmed, true).as_slice(), [SyncOp::Put { key, value }]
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
            assert_eq!(snapshot.entries().map(|(key, value)| (key.clone(), value.clone())).collect::<Objects>(),
                Objects::from([(key.into(), Value::String(key.into()))]));
        }
    }

    #[test]
    fn object_updates_replace_the_value_against_the_last_confirmed_version() {
        let old = Snapshot::new(Objects::from([("small".into(), json!({"status": "pending", "obsolete": true}))])).unwrap();
        let new = Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let mut confirmed = ConfirmedObjects::new();
        old.apply(&mut confirmed, false);
        let ops = new.apply(&mut confirmed, true);
        let batch = confirmed_batch(new.version.unwrap(), old.version.clone(), false, ops);
        assert_eq!(batch.base_version, old.version);
        assert_eq!(batch.ops, [SyncOp::Put { key: "small".into(), value: json!({"status": "done"}) }]);
    }

    #[test]
    fn reconnect_confirms_known_version_and_replaces_unknown_version() {
        let snapshot = Snapshot::new(Objects::from([("small".into(), json!({"status": "done"}))])).unwrap();
        let known_version = snapshot.version.as_deref();
        for (version, expected) in [(known_version, 0), (Some("different"), 1)] {
            let request = SyncRead {
                scope: "test".into(), query: None, known: version.map(str::to_owned), known_items: None, watch: false,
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
