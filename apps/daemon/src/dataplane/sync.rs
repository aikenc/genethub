use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, SyncBatch, SyncEdit, SyncOp, SyncRead};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex};

use super::endpoint::{send_error, PeerServices, ServerStream};
use super::sync_publication::Publication;
use crate::authz::{Principal, StreamMethod};

pub(super) type Objects = BTreeMap<String, Value>;

#[derive(Default)]
pub(crate) struct Projection {
    invalidation: watch::Sender<u64>,
    current: Mutex<Option<(u64, Arc<Snapshot>)>>,
}

impl Projection {
    pub(crate) fn invalidate(&self) {
        self.invalidation.send_modify(|version| *version += 1);
    }

    async fn snapshot(&self, read: impl Future<Output = Result<Objects>>) -> Result<Arc<Snapshot>> {
        let mut current = self.current.lock().await;
        let generation = *self.invalidation.borrow();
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
                    ops.push(object_update(key, old, value));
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

fn object_update(key: &str, old: Option<&Value>, value: &Value) -> SyncOp {
    if let (Some(Value::Object(old)), Value::Object(next)) = (old, value) {
        let mut edits = Vec::new();
        if diff_fields(old, next, &mut Vec::new(), &mut edits) && !edits.is_empty() {
            let patch = SyncOp::Patch {
                key: key.into(),
                edits,
            };
            // A smaller patch than the value alone also covers its envelope.
            if serde_json::to_vec(&patch).is_ok_and(|bytes| {
                serde_json::to_vec(value).is_ok_and(|full| bytes.len() < full.len())
            }) {
                return patch;
            }
        }
    }
    SyncOp::Put {
        key: key.into(),
        value: value.clone(),
    }
}

fn diff_fields(
    before: &serde_json::Map<String, Value>,
    after: &serde_json::Map<String, Value>,
    path: &mut Vec<String>,
    edits: &mut Vec<SyncEdit>,
) -> bool {
    if path.len() >= 16 {
        return false;
    }
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        path.push(key.clone());
        edits.push(SyncEdit::Remove { path: path.clone() });
        path.pop();
        if edits.len() > 64 {
            return false;
        }
    }
    for (key, value) in after {
        let previous = before.get(key);
        if previous == Some(value) {
            continue;
        }
        path.push(key.clone());
        if let (Some(Value::Object(old)), Value::Object(next)) = (previous, value) {
            if !diff_fields(old, next, path, edits) {
                return false;
            }
        } else {
            edits.push(SyncEdit::Put {
                path: path.clone(),
                value: value.clone(),
            });
        }
        path.pop();
        if edits.len() > 64 {
            return false;
        }
    }
    true
}

fn may_publish(services: &PeerServices) -> bool {
    services.admission_valid()
        && Principal::of(&services.state, &services.access).permits_stream(StreamMethod::Sync)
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
    let has_query = request.query.is_some();
    match request.scope.as_str() {
        "file-tree" | "git-status" => handle_workspace_view(stream, services, request).await,
        scope if genehub_proto::session_views::is_session_view(scope) => {
            handle_read_view(stream, services, request).await
        }
        "agents" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.agent_sync,
                request,
                || async {
                    let agents = crate::router::agent_infos(&services.state, false).await;
                    Ok(genehub_proto::session_views::project_reply(
                        genehub_proto::Reply::Agents(agents),
                    )?)
                },
            )
            .await
        }
        "agent-requests" if request.known_items.is_none() && !has_query => {
            if matches!(
                Principal::of(&services.state, &services.access),
                Principal::SessionController { .. }
            ) {
                return send_error(
                    stream,
                    403,
                    ErrorCode::Forbidden,
                    "Agent requests require a human connection",
                )
                .await;
            }
            handle_projection(
                stream,
                services,
                &services.state.registry.request_sync.view,
                request,
                || async {
                    let reply =
                        genehub_proto::Reply::AgentRequests(services.state.registry.requests());
                    Ok(genehub_proto::session_views::project_reply(reply)?)
                },
            )
            .await
        }
        "processes" if request.watch && request.known_items.is_none() && !has_query => {
            let processes = &services.state.processes;
            let source = &processes.projection;
            let caller = Principal::of(&services.state, &services.access);
            let observation = processes.observation.open(
                processes,
                caller.is_full(),
                &services.state.paths.root.join("service-previews"),
            );
            // While nobody is watching, the OS and external registrations
            // can change without any daemon event. Resample on first demand.
            if source.invalidation.receiver_count() == 0 {
                source.invalidate();
            }
            handle_projection(stream, services, source, request, || async {
                let rows = super::service_preview::process_snapshot(&services.state, &caller, None)
                    .await?;
                observation.published(&rows);
                Ok(genehub_proto::session_views::project_reply(
                    genehub_proto::Reply::Processes(rows),
                )?)
            })
            .await
        }
        "update" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.updates.projection,
                request,
                || async {
                    Ok(Objects::from([(
                        "download".into(),
                        serde_json::to_value(services.state.updates.state())?,
                    )]))
                },
            )
            .await
        }
        "hub-status" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.hub_sync,
                request,
                || async {
                    let reply = genehub_proto::Reply::HubStatus(
                        crate::router::hub_status(&services.state).await,
                    );
                    Ok(genehub_proto::session_views::project_reply(reply)?)
                },
            )
            .await
        }
        "devices" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.devices.projection,
                request,
                || async {
                    let (devices, remote) = crate::router::device_view(&services.state).await;
                    let reply = genehub_proto::Reply::Devices { devices, remote };
                    Ok(genehub_proto::session_views::project_reply(reply)?)
                },
            )
            .await
        }
        "settings" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.settings_sync,
                request,
                || async {
                    let reply = genehub_proto::Reply::Settings(services.state.settings().await);
                    Ok(genehub_proto::session_views::project_reply(reply)?)
                },
            )
            .await
        }
        "directory" if request.known.is_none() && !has_query => {
            handle_directory(stream, services, request).await
        }
        scope
            if genehub_proto::session_views::is_view_scope(scope)
                && !request.watch
                && request.known.is_none()
                && request.known_items.is_none() =>
        {
            handle_read_view(stream, services, request).await
        }
        scope
            if matches!(scope, "update" | "directory")
                || genehub_proto::session_views::is_view_scope(scope) =>
        {
            send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "invalid recovery hints for this scope",
            )
            .await
        }
        _ => send_error(stream, 404, ErrorCode::NotFound, "unknown sync scope").await,
    }
}

async fn handle_read_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    mut request: SyncRead,
) -> Result<()> {
    if request.known_items.is_some() {
        return send_error(
            stream,
            400,
            ErrorCode::BadRequest,
            "invalid recovery hints for this scope",
        )
        .await;
    }
    let history = genehub_proto::session_views::is_session_view(&request.scope);
    let query =
        match genehub_proto::session_views::read_request(&request.scope, request.query.take()) {
            Ok(query) => query,
            Err(_) => {
                return send_error(stream, 400, ErrorCode::BadRequest, "invalid view query").await
            }
        };
    let state = &services.state;
    let caller = Principal::of(state, &services.access);
    if request.watch {
        return follow_session_view(stream, services, &caller, request, query).await;
    }
    let handled = crate::router::handle(state, services.access.transport, &caller, query).await;
    let reply = match handled.reply {
        Ok(reply) => reply,
        Err(error) if history => return super::endpoint::send_protocol_error(stream, error).await,
        Err(error) => return send_error(stream, 400, error.code, error.message).await,
    };
    finish_snapshot(
        stream,
        services,
        &request,
        genehub_proto::session_views::project_reply(reply)?,
    )
    .await
}

async fn finish_snapshot(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: &SyncRead,
    objects: Objects,
) -> Result<()> {
    let snapshot = Snapshot::new(objects)?;
    let batch = snapshot.batch(None, request.known.as_deref());
    if respond_and_write(stream, services, &batch, snapshot_limit(request)).await? {
        stream.finish().await?;
    }
    Ok(())
}

fn snapshot_limit(request: &SyncRead) -> usize {
    if genehub_proto::session_views::is_session_view(&request.scope) {
        genehub_proto::MAX_SYNC_READ_BYTES
    } else {
        genehub_proto::MAX_SYNC_MESSAGE_BYTES
    }
}

async fn follow_session_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    caller: &Principal,
    request: SyncRead,
    query: genehub_proto::Request,
) -> Result<()> {
    use crate::session::manager::ObservedSessionView;
    use genehub_proto::{Reply, Request};
    let (session_id, view) = match &query {
        Request::SessionDrafts { session_id } => (session_id, ObservedSessionView::Drafts),
        Request::SessionPreviewAnnotationsGet { session_id } => {
            (session_id, ObservedSessionView::Annotations)
        }
        Request::RoundTrunkList {
            session_id,
            round_id,
            cursor: None,
            limit: Some(20),
        } if round_id == "latest" => (session_id, ObservedSessionView::LatestRound),
        _ => {
            return send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "view cannot be observed",
            )
            .await
        }
    };
    if !caller.permits(&query) || !may_publish(services) {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await;
    }
    let sessions = &services.state.sessions;
    let source = match sessions.observe_view(session_id, view).await {
        Ok(source) => source,
        Err(error) => return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await,
    };
    handle_projection(stream, services, &source, request, || async {
        let reply = match view {
            ObservedSessionView::Drafts => Reply::SessionDrafts(sessions.drafts(session_id).await?),
            ObservedSessionView::Annotations => {
                Reply::PreviewAnnotations(sessions.preview_annotations(session_id).await?)
            }
            ObservedSessionView::LatestRound => sessions
                .observed_latest_round(session_id)
                .await?
                .map(Reply::RoundLayer)
                .unwrap_or(Reply::Ack),
        };
        Ok(genehub_proto::session_views::project_reply(reply)?)
    })
    .await
}

async fn handle_workspace_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    mut request: SyncRead,
) -> Result<()> {
    use super::workspace_views::{tree_objects, TreeQuery, View};
    use genehub_proto::{Reply, Request};

    let mut query =
        match genehub_proto::session_views::read_request(&request.scope, request.query.take()) {
            Ok(query) => query,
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
    let view = match &mut query {
        Request::FileTree {
            workspace_id,
            path,
            depth,
        } => {
            *depth = Some(depth.unwrap_or(2).min(8));
            View::Tree(TreeQuery {
                workspace_id: workspace_id.clone(),
                path: path.clone(),
                depth: *depth,
            })
        }
        Request::GitStatus { workspace_id } => View::Git(workspace_id.clone()),
        _ => anyhow::bail!("unexpected workspace view request"),
    };
    if request.known_items.is_some()
        || (request.watch && matches!(&view, View::Tree(query) if query.depth != Some(1)))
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
    let read = || async {
        let principal = Principal::of(state, &services.access);
        crate::router::handle(state, services.access.transport, &principal, query.clone())
            .await
            .reply
    };
    let objects = |reply| match reply {
        Reply::FileTree(tree) => tree_objects(tree),
        reply @ Reply::GitStatus(_) => Ok(genehub_proto::session_views::project_reply(reply)?),
        _ => anyhow::bail!("unexpected workspace view result"),
    };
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
        return handle_projection(stream, services, &source.source, request, || async {
            match read().await {
                Ok(reply) => objects(reply),
                Err(error) => Ok(Objects::from([(
                    "error".into(),
                    serde_json::to_value(error)?,
                )])),
            }
        })
        .await;
    }

    let reply = match read().await {
        Ok(reply) => reply,
        Err(error) => return send_error(stream, 400, error.code, error.message).await,
    };
    finish_snapshot(stream, services, &request, objects(reply)?).await
}

async fn handle_projection<Read, Reading>(
    stream: &mut ServerStream,
    services: &PeerServices,
    source: &Projection,
    request: SyncRead,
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
    let mut current = source.snapshot(read()).await?;
    if !may_publish(services) {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await;
    }
    let maximum = snapshot_limit(&request);
    if !respond_and_write(
        stream,
        services,
        &current.batch(None, request.known.as_deref()),
        maximum,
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
        if request.scope == "round.trunk.list" {
            // Bound recompute while the visible trunk receives a burst of tool items.
            tokio::time::sleep(std::time::Duration::from_millis(125)).await;
            changes.borrow_and_update();
        }
        let next = source.snapshot(read()).await?;
        if !may_publish(services) {
            break;
        }
        if next.version != current.version {
            let batch = next.batch(Some(&current), None);
            let publication =
                Publication::prepare(&batch, maximum, genehub_proto::MAX_SYNC_READ_BYTES).await?;
            write_publication(stream, services, &publication).await?;
            current = next;
        }
    }
    stream.finish().await
}

async fn respond_and_write(
    stream: &mut ServerStream,
    services: &PeerServices,
    batch: &SyncBatch,
    maximum: usize,
) -> Result<bool> {
    let publication =
        match Publication::prepare(batch, maximum, genehub_proto::MAX_SYNC_READ_BYTES).await {
            Ok(publication) => publication,
            Err(error) => {
                send_error(stream, 413, ErrorCode::BadRequest, error.to_string()).await?;
                return Ok(false);
            }
        };
    if !may_publish(services) {
        send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await?;
        return Ok(false);
    }
    respond(stream).await?;
    write_publication(stream, services, &publication).await?;
    Ok(true)
}

async fn write_publication(
    stream: &mut ServerStream,
    services: &PeerServices,
    publication: &Publication<'_>,
) -> Result<()> {
    for body in publication.frames() {
        anyhow::ensure!(may_publish(services), "sync authorization revoked");
        write_message_body(stream, &body?).await?;
    }
    Ok(())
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

fn directory_key(parts: &[&str]) -> String {
    // A JSON tuple is unambiguous even when an identifier contains separators.
    json!(parts).to_string()
}

fn read_directory_hints(
    request: SyncRead,
) -> Result<(
    Vec<genehub_proto::CatalogKnownSession>,
    Vec<genehub_proto::CatalogKnownWorkspace>,
)> {
    use genehub_proto::{CatalogKnownSession, CatalogKnownWorkspace};
    let mut sessions = Vec::new();
    let mut workspaces = Vec::new();
    for (key, version) in request.known_items.unwrap_or_default() {
        let parts: Vec<String> = serde_json::from_str(&key)?;
        let parts: Vec<_> = parts.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["session", workspace_id, id] => {
                let (etag, active) = version
                    .split_once(':')
                    .ok_or_else(|| anyhow::anyhow!("invalid session cache hint"))?;
                anyhow::ensure!(matches!(active, "0" | "1"), "invalid session activity hint");
                sessions.push(CatalogKnownSession {
                    workspace_id: (*workspace_id).into(),
                    id: (*id).into(),
                    etag: etag.into(),
                    active: active == "1",
                });
            }
            ["workspace", id] => workspaces.push(CatalogKnownWorkspace {
                id: (*id).into(),
                etag: version,
            }),
            _ => anyhow::bail!("unknown directory cache key"),
        }
    }
    Ok((sessions, workspaces))
}

async fn handle_directory(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: SyncRead,
) -> Result<()> {
    let watch = request.watch;
    let (sessions, workspaces) = match read_directory_hints(request) {
        Ok(value) => value,
        Err(error) => {
            return send_error(stream, 400, ErrorCode::BadRequest, error.to_string()).await
        }
    };
    let state = &services.state;
    let (snapshot, mut updates) = match state
        .sessions
        .catalog_sync(&state.workspaces, sessions, workspaces)
        .await
    {
        Ok(value) => value,
        Err(error) => return send_error(stream, 503, ErrorCode::Internal, error.to_string()).await,
    };
    if !may_publish(services) {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await;
    }
    let mut objects = DirectoryObjects::default();
    let initial = directory_batch(&snapshot, &mut objects).await?;
    if !respond_and_write(
        stream,
        services,
        &initial,
        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
    )
    .await?
    {
        return Ok(());
    }
    if watch {
        loop {
            match updates.recv().await {
                Ok(publication) if !publication.batch.reset_required => {
                    if !may_publish(services) {
                        break;
                    }
                    let batch = directory_batch(&publication.batch, &mut objects).await?;
                    let publication = Publication::prepare(
                        &batch,
                        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
                        genehub_proto::MAX_SYNC_READ_BYTES,
                    )
                    .await?;
                    write_publication(stream, services, &publication).await?;
                }
                _ => break,
            }
        }
    }
    stream.finish().await
}

// Only objects transmitted on this stream are patch bases. Known items at
// reconnect advertise content hashes, not the source's previous JSON values.
// Reserve matching keys in the client, even when a value is too large to keep.
const DIRECTORY_BASE_KEYS: usize = 512;
const DIRECTORY_BASE_VALUE_BYTES: usize = 4096;

#[derive(Default)]
struct DirectoryObjects {
    bases: BTreeMap<String, Option<Value>>,
}

impl DirectoryObjects {
    fn update(&mut self, key: String, value: Value, allow_patch: bool) -> Result<SyncOp> {
        if !self.bases.contains_key(&key) && self.bases.len() >= DIRECTORY_BASE_KEYS {
            return Ok(SyncOp::Put { key, value });
        }
        let previous = if allow_patch {
            self.bases.get(&key).and_then(Option::as_ref)
        } else {
            None
        };
        let fits = serde_json::to_vec(&value)?.len() <= DIRECTORY_BASE_VALUE_BYTES;
        let update = object_update(&key, previous, &value);
        self.bases.insert(key, fits.then_some(value));
        Ok(update)
    }
}

async fn directory_batch(
    batch: &genehub_proto::CatalogBatch,
    objects: &mut DirectoryObjects,
) -> Result<SyncBatch> {
    let mut ops = Vec::new();
    let mut put = |parts: &[&str], value: Value| -> Result<()> {
        let key = directory_key(parts);
        let op = if !matches!(parts.first().copied(), Some("session" | "workspace")) {
            SyncOp::Put { key, value }
        } else {
            objects.update(key, value, !batch.snapshot)?
        };
        ops.push(op);
        Ok(())
    };
    let mut budget = crate::blocking::WorkBudget::new();
    for row in &batch.sessions {
        budget.checkpoint().await;
        put(
            &["session", &row.summary.workspace_id, &row.summary.id],
            serde_json::to_value(row)?,
        )?;
    }
    for row in &batch.workspaces {
        budget.checkpoint().await;
        put(
            &["workspace", &row.workspace.id],
            serde_json::to_value(row)?,
        )?;
    }
    for (references, value) in [(&batch.active, true), (&batch.inactive, false)] {
        for row in references {
            budget.checkpoint().await;
            put(&["active", &row.workspace_id, &row.id], Value::Bool(value))?;
        }
    }
    if let Some(errors) = &batch.scope_errors {
        put(&["errors"], serde_json::to_value(errors)?)?;
    }
    for row in &batch.removed_sessions {
        budget.checkpoint().await;
        let key = directory_key(&["session", &row.workspace_id, &row.id]);
        objects.bases.remove(&key);
        ops.push(SyncOp::Remove { key });
    }
    for id in &batch.removed_workspaces {
        budget.checkpoint().await;
        let key = directory_key(&["workspace", id]);
        objects.bases.remove(&key);
        ops.push(SyncOp::Remove { key });
    }
    Ok(SyncBatch {
        version: batch.revision.to_string(),
        base_version: (!batch.snapshot).then(|| batch.previous_revision.to_string()),
        reset: false,
        complete: true,
        ops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_edits_nested_fields_without_resending_unchanged_values() {
        let unchanged = "x".repeat(4096);
        let before = json!({"icon": unchanged, "job": {"done": false, "error": "pending"}});
        let after = json!({"icon": unchanged, "job": {"done": true}});
        let update = object_update("agent/a", Some(&before), &after);
        assert_eq!(
            update,
            SyncOp::Patch {
                key: "agent/a".into(),
                edits: vec![
                    SyncEdit::Remove {
                        path: vec!["job".into(), "error".into()]
                    },
                    SyncEdit::Put {
                        path: vec!["job".into(), "done".into()],
                        value: Value::Bool(true)
                    },
                ],
            }
        );
        assert!(serde_json::to_vec(&update).unwrap().len() < 256);
    }

    #[test]
    fn tiny_objects_and_initial_reads_are_replacements() {
        let before = json!({"n": 0});
        let after = json!({"n": 1});
        let replacement = SyncOp::Put {
            key: "small".into(),
            value: after.clone(),
        };
        assert_eq!(object_update("small", None, &after), replacement);
        assert_eq!(object_update("small", Some(&before), &after), replacement);
    }
}
