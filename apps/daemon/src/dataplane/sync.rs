use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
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

pub(crate) fn before_cursor(start: usize) -> Option<String> {
    (start > 0).then(|| format!("before:{start}"))
}

pub(crate) fn before_position(cursor: Option<&str>, len: usize) -> Result<usize> {
    match cursor {
        None => Ok(len),
        Some(cursor) => cursor.strip_prefix("before:")
            .and_then(|value| value.parse::<usize>().ok())
            .map(|value| value.min(len))
            .ok_or_else(|| anyhow::anyhow!("invalid trunk cursor")),
    }
}

pub(super) type Objects = BTreeMap<String, Value>;

/// Invalidates a published source after its durable or runtime facts change.
pub(crate) struct Projection {
    id: u64,
    invalidation: Arc<watch::Sender<u64>>,
}

impl Default for Projection {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            invalidation: Arc::new(watch::Sender::default()),
        }
    }
}

impl Projection {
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
    sources: std::sync::Mutex<BTreeMap<u64, SourceEntry>>,
}

impl ObjectStore {
    async fn snapshot(
        &self,
        source: &Projection,
        read: impl Future<Output = Result<Objects>>,
    ) -> Result<Arc<Snapshot>> {
        let entry = {
            let mut sources = self.sources.lock().expect("sync object store lock");
            if let Some((_, entry)) = sources.get(&source.id) {
                entry.clone()
            } else {
                sources.retain(|_, (live, _)| live.strong_count() > 0);
                let entry = SourceSnapshot::default();
                sources.insert(
                    source.id,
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

struct Snapshot {
    objects: Objects,
    version: String,
}

impl Snapshot {
    fn new(objects: Objects) -> Result<Self> {
        let version = format!("{:x}", Sha256::digest(serde_json::to_vec(&objects)?));
        Ok(Self { objects, version })
    }

    fn batch(&self, base: Option<&Self>, known: Option<&str>) -> SyncBatch {
        let reset = base.is_none() && known != Some(self.version.as_str());
        let mut ops = Vec::new();
        if reset || base.is_some_and(|previous| previous.version != self.version) {
            for (key, value) in &self.objects {
                let old = base.and_then(|previous| previous.objects.get(key));
                if old != Some(value) {
                    ops.push(SyncOp::Put {
                        key: key.clone(),
                        value: value.clone(),
                    });
                }
            }
            if let Some(previous) = base {
                ops.extend(
                    previous
                        .objects
                        .keys()
                        .filter(|key| !self.objects.contains_key(*key))
                        .cloned()
                        .map(|key| SyncOp::Remove { key }),
                );
            }
        }
        SyncBatch {
            complete: true,
            version: self.version.clone(),
            base_version: base.map(|view| view.version.clone()),
            reset,
            ops,
        }
    }
}

fn may_publish(services: &PeerServices) -> bool {
    services.admission_valid() && services.principal().permits_stream(StreamMethod::Sync)
}

async fn send_revoked(stream: &mut ServerStream) -> Result<()> {
    let message = "sync authorization revoked";
    send_error(stream, 403, ErrorCode::Forbidden, message).await
}

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream
        .read_body(genehub_proto::MAX_SYNC_MESSAGE_BYTES)
        .await?;
    let request: SyncRead = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return send_error(stream, 400, ErrorCode::BadRequest, "invalid sync request").await
        }
    };
    use genehub_proto::registry::{view_registration, ViewMode};
    let Some(view) = view_registration(&request.scope) else {
        return send_error(stream, 404, ErrorCode::NotFound, "unknown sync scope").await;
    };
    if view.human_only && services.principal().session_controller_id().is_some() {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "Agent requests require a human connection",
        )
        .await;
    }
    let base_view = request.query.is_none() && request.known_items.is_none();
    match view.mode {
        ViewMode::FileTree | ViewMode::Git => {
            handle_workspace_view(stream, services, request, view.mode).await
        }
        mode if request.known_items.is_none() && (
            base_view && (mode == ViewMode::NativeWatch || mode == ViewMode::Processes && request.watch)
            || request.watch && matches!(mode, ViewMode::SessionWatch(_))
        ) => {
            let state = &services.state;
            let caller = services.principal();
            let session_source;
            let source = if let ViewMode::SessionWatch(view) = mode {
                let Ok(session) = serde_json::from_value::<crate::router::views::SessionQuery>(request.query.clone().unwrap_or_default()) else {
                    return send_error(stream, 400, ErrorCode::BadRequest, "invalid view query").await;
                };
                session_source = match state.sessions.observe_view(&session.session_id, view).await {
                    Ok(source) => source,
                    Err(error) => return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await,
                };
                &*session_source
            } else {
                crate::router::views::registered_projection(state, &request.scope)
                    .expect("a registered watch supplies its projection")
            };
            let _observation = (mode == ViewMode::Processes).then(|| {
                // External registrations can change while nobody watches.
                if source.invalidation.receiver_count() == 0 {
                    source.invalidate();
                }
                state.processes.observation.open(
                    &state.processes, caller.is_full(), &state.paths.root.join("service-previews"),
                )
            });
            handle_projection(stream, services, source, &request, || async {
                crate::router::views::snapshot(state, &caller, &request.scope, request.query.clone())
                    .await
                    .map_err(|error| anyhow::anyhow!(error.message))
            }).await
        }
        ViewMode::Directory if request.known.is_none() && request.query.is_none() => {
            handle_directory(stream, services, request).await
        }
        mode if !request.watch && request.known_items.is_none()
            && (matches!(mode, ViewMode::NativeRead | ViewMode::SessionWatch(_))
                || request.known.is_none() && mode == ViewMode::Processes) =>
        {
            handle_read_view(stream, services, request).await
        }
        _ => {
            send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "invalid recovery hints for this scope",
            )
            .await
        }
    }
}

async fn handle_read_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    mut request: SyncRead,
) -> Result<()> {
    let query = request.query.take();
    let result = crate::router::views::snapshot(&services.state, &services.principal(), &request.scope, query).await;
    read_snapshot(stream, services, &request, result).await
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

async fn handle_workspace_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    mut request: SyncRead,
    mode: genehub_proto::registry::ViewMode,
) -> Result<()> {
    use super::workspace_views::View;

    let view: View =
        match serde_json::from_value(json!({"mode": mode, "query": request.query.take()})) {
            Ok(view) => view,
            Err(_) => {
                return send_error(
                    stream,
                    400,
                    ErrorCode::BadRequest,
                    "invalid workspace view query",
                )
                .await
            }
        };
    if request.known_items.is_some()
        || (request.watch && matches!(&view, View::FileTree { depth, .. } if *depth != Some(1)))
    {
        return send_error(
            stream,
            400,
            ErrorCode::BadRequest,
            "invalid workspace observation scope",
        )
        .await;
    }
    let state = &services.state;
    if request.watch {
        let source = match state.workspace_views.observe(state, view.clone()).await {
            Ok(Some(source)) => source,
            Ok(None) => {
                return send_error(
                    stream,
                    429,
                    ErrorCode::BadRequest,
                    "workspace observation budget is full",
                )
                .await
            }
            Err(error) => {
                return send_error(stream, 400, ErrorCode::BadRequest, error.to_string()).await
            }
        };
        return handle_projection(stream, services, &source.source, &request, || async {
            match view.snapshot(state).await {
                Ok(objects) => Ok(objects),
                Err(error) => Ok(Objects::from([(
                    "error".into(),
                    serde_json::to_value(crate::router::protocol_failure(error))?,
                )])),
            }
        })
        .await;
    }

    let result = view
        .snapshot(state)
        .await
        .map_err(crate::router::protocol_failure);
    read_snapshot(stream, services, &request, result).await
}

async fn handle_projection<Read, Reading>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: &Projection,
    request: &SyncRead,
    read: Read,
) -> Result<()>
where
    Read: Fn() -> Reading,
    Reading: Future<Output = Result<Objects>>,
{
    let mut changes = source.invalidation.subscribe();
    // Subscribe before the initial read. A change during the read remains
    // pending on this receiver and the next publication will include it.
    changes.borrow_and_update();
    let mut current = services.state.sync_objects.snapshot(source, read()).await?;
    if !may_publish(services) {
        return send_revoked(stream).await;
    }
    let maximum = snapshot_limit(request);
    if !publish(
        stream,
        services,
        &current.batch(None, request.known.as_deref()),
        maximum,
        true,
    )
    .await?
    {
        return Ok(());
    }
    // The data-plane runtime aborts this handler on reset or peer teardown.
    while request.watch && changes.changed().await.is_ok() {
        if !may_publish(services) {
            break;
        }
        if request.scope == "round.latest" {
            // Bound recompute while the visible trunk receives a burst of tool items.
            tokio::time::sleep(std::time::Duration::from_millis(125)).await;
            changes.borrow_and_update();
        }
        let next = services.state.sync_objects.snapshot(source, read()).await?;
        if !may_publish(services) {
            break;
        }
        if next.version != current.version {
            let batch = next.batch(Some(&current), None);
            publish(stream, services, &batch, maximum, false).await?;
            current = next;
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

fn read_directory_hints(request: SyncRead) -> Result<crate::session::manager::CatalogHints> {
    use genehub_proto::CatalogSessionRef;
    let mut hints = crate::session::manager::CatalogHints::default();
    for (key, version) in request.known_items.unwrap_or_default() {
        let parts: Vec<String> = serde_json::from_str(&key)?;
        let parts: Vec<_> = parts.iter().map(String::as_str).collect();
        let unique = match parts.as_slice() {
            ["session", workspace_id, id] => {
                let (etag, active) = version
                    .split_once(':')
                    .ok_or_else(|| anyhow::anyhow!("invalid session cache hint"))?;
                anyhow::ensure!(matches!(active, "0" | "1"), "invalid session activity hint");
                hints
                    .sessions
                    .insert(
                        CatalogSessionRef {
                            workspace_id: (*workspace_id).into(),
                            id: (*id).into(),
                        },
                        (etag.into(), active == "1"),
                    )
                    .is_none()
            }
            ["workspace", id] => hints.workspaces.insert((*id).into(), version).is_none(),
            _ => anyhow::bail!("unknown directory cache key"),
        };
        anyhow::ensure!(unique, "duplicate directory cache key");
    }
    Ok(hints)
}

async fn handle_directory(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: SyncRead,
) -> Result<()> {
    let watch = request.watch;
    let hints = match read_directory_hints(request) {
        Ok(value) => value,
        Err(error) => {
            return send_error(stream, 400, ErrorCode::BadRequest, error.to_string()).await
        }
    };
    let state = &services.state;
    let (snapshot, mut updates) =
        match state.sessions.catalog_sync(&state.workspaces, hints).await {
            Ok(value) => value,
            Err(error) => {
                return send_error(stream, 503, ErrorCode::Internal, error.to_string()).await
            }
        };
    if !may_publish(services) {
        return send_revoked(stream).await;
    }
    if !publish(
        stream,
        services,
        &snapshot,
        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
        true,
    )
    .await?
    {
        return Ok(());
    }
    if watch {
        loop {
            match updates.recv().await {
                Ok(publication) if !publication.batch.reset => {
                    if !may_publish(services) {
                        break;
                    }
                    publish(
                        stream,
                        services,
                        &publication.batch,
                        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
                        false,
                    )
                    .await?;
                }
                _ => break,
            }
        }
    }
    stream.finish().await
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let before = store.snapshot(&first, rows()).await.unwrap();
        let again = store
            .snapshot(&first, async {
                panic!("a current version needs no data read")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&before, &again));

        let independent = store.snapshot(&second, rows()).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &independent));
        first.invalidate();
        let after = store
            .snapshot(&first, async {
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

        let retired = first.id;
        drop(first);
        store
            .snapshot(&Projection::default(), rows())
            .await
            .unwrap();
        assert!(!store.sources.lock().unwrap().contains_key(&retired));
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
