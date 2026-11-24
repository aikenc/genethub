use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use genehub_proto::{
    BackgroundProcess, ErrorCode, ExchangeResponseHead, SyncBatch, SyncEdit, SyncOp, SyncRead,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex};

use super::endpoint::{send_error, PeerServices, ServerStream};
use super::sync_publication::Publication;
use crate::authz::{Principal, StreamMethod};
use crate::state::Shared;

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

async fn agents(state: &Shared) -> Result<Objects> {
    let agents = crate::router::agent_infos(state, false).await;
    let order: Vec<_> = agents.iter().map(|agent| agent.id.clone()).collect();
    let mut objects = Objects::new();
    objects.insert("order".into(), serde_json::to_value(order)?);
    for agent in agents {
        objects.insert(format!("agent/{}", agent.id), serde_json::to_value(agent)?);
    }
    Ok(objects)
}

fn agent_requests(state: &Shared) -> Result<Objects> {
    let mut objects = Objects::new();
    let mut order = Vec::new();
    for request in state.registry.requests() {
        let key = serde_json::to_string(&(&request.agent_id, &request.id))?;
        order.push(key.clone());
        objects.insert(key, serde_json::to_value(request)?);
    }
    objects.insert("order".into(), serde_json::to_value(order)?);
    Ok(objects)
}

fn process_objects(rows: Vec<BackgroundProcess>) -> Result<Objects> {
    let mut objects = Objects::new();
    let mut order = Vec::with_capacity(rows.len());
    for row in rows {
        let key = json!([
            row.workspace_id,
            row.session_id,
            row.pid,
            row.service.as_ref().map(|service| &service.run_id),
            row.service.as_ref().map(|service| &service.entry_path),
        ])
        .to_string();
        order.push(key.clone());
        objects.insert(key, serde_json::to_value(row)?);
    }
    objects.insert("order".into(), serde_json::to_value(order)?);
    Ok(objects)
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
            handle_session_view(stream, services, request).await
        }
        "agents" if request.known_items.is_none() && !has_query => {
            handle_projection(
                stream,
                services,
                &services.state.agent_sync,
                request,
                || agents(&services.state),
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
                || async { agent_requests(&services.state) },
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
                process_objects(rows)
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
                || async { result(crate::router::hub_status(&services.state).await) },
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
                    let mut order = Vec::with_capacity(devices.len());
                    let mut objects = Objects::new();
                    for row in devices {
                        let key = format!("device/{}", row.id);
                        order.push(key.clone());
                        objects.insert(key, serde_json::to_value(row)?);
                    }
                    objects.insert("order".into(), serde_json::to_value(order)?);
                    objects.insert("remote".into(), serde_json::to_value(remote)?);
                    Ok(objects)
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
                    Ok(Objects::from([(
                        "result".into(),
                        serde_json::to_value(services.state.settings().await)?,
                    )]))
                },
            )
            .await
        }
        "directory" if request.known.is_none() && !has_query => {
            handle_directory(stream, services, request).await
        }
        "workspace-list"
        | "session-pages"
        | "session-list"
        | "session-changes"
        | "processes"
        | "hub-machines"
        | "providers"
        | "access"
        | "file-access"
        | "speech-capabilities"
        | "space-children"
            if !request.watch && request.known.is_none() && request.known_items.is_none() =>
        {
            handle_read_view(stream, services, request).await
        }
        "agents"
        | "agent-requests"
        | "update"
        | "directory"
        | "workspace-list"
        | "settings"
        | "session-pages"
        | "session-list"
        | "session-changes"
        | "processes"
        | "hub-status"
        | "hub-machines"
        | "devices"
        | "providers"
        | "access"
        | "file-access"
        | "speech-capabilities"
        | "space-children" => {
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

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkspaceQuery {
    workspace_id: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PagesQuery {
    requests: Vec<genehub_proto::SessionPageRequest>,
    #[serde(default)]
    include_archived: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionsQuery {
    workspace_id: Option<String>,
    #[serde(default)]
    include_archived: bool,
    lean: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionChangesQuery {
    workspace_ids: Vec<String>,
    since: Option<String>,
    #[serde(default)]
    include_archived: bool,
    lean: bool,
    limit: u32,
}

fn result(value: impl serde::Serialize) -> Result<Objects> {
    Ok(Objects::from([(
        "result".into(),
        serde_json::to_value(value)?,
    )]))
}

async fn handle_read_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: SyncRead,
) -> Result<()> {
    let state = &services.state;
    let query = match (request.scope.as_str(), request.query) {
        ("processes", None) => Ok(genehub_proto::Request::ProcessList),
        ("processes", Some(query)) => serde_json::from_value::<WorkspaceQuery>(query).map(|q| {
            genehub_proto::Request::ProcessWorkspaceList {
                workspace_id: q.workspace_id,
            }
        }),
        ("providers", None) => Ok(genehub_proto::Request::ProviderList),
        ("access", None) => Ok(genehub_proto::Request::AccessList),
        ("file-access", None) => Ok(genehub_proto::Request::FileAccessList),
        ("speech-capabilities", None) => Ok(genehub_proto::Request::SpeechCapabilities),
        ("space-children", Some(query)) => {
            serde_json::from_value::<WorkspaceQuery>(query).map(|query| {
                genehub_proto::Request::AgentSpaceChildren {
                    workspace_id: query.workspace_id,
                }
            })
        }
        ("hub-machines", None) => Ok(genehub_proto::Request::HubMachines),
        ("workspace-list", None) => Ok(genehub_proto::Request::WorkspaceList),
        ("session-pages", Some(query)) => serde_json::from_value::<PagesQuery>(query).map(|q| {
            genehub_proto::Request::SessionPage {
                requests: q.requests,
                include_archived: q.include_archived,
            }
        }),
        ("session-list", Some(query)) => serde_json::from_value::<SessionsQuery>(query).map(|q| {
            genehub_proto::Request::SessionList {
                workspace_id: q.workspace_id,
                include_archived: q.include_archived,
                lean: q.lean,
            }
        }),
        ("session-changes", Some(query)) => serde_json::from_value::<SessionChangesQuery>(query)
            .map(|q| genehub_proto::Request::SessionChanges {
                workspace_ids: q.workspace_ids,
                since: q.since,
                include_archived: q.include_archived,
                lean: q.lean,
                limit: q.limit,
            }),
        _ => return send_error(stream, 400, ErrorCode::BadRequest, "invalid view arguments").await,
    };
    let query = match query {
        Ok(query) => query,
        Err(_) => {
            return send_error(stream, 400, ErrorCode::BadRequest, "invalid view query").await
        }
    };
    let caller = Principal::of(state, &services.access);
    let handled = crate::router::handle(state, services.access.transport, &caller, query).await;
    let objects = match handled.reply {
        Ok(genehub_proto::Reply::Processes(rows)) => process_objects(rows)?,
        Ok(genehub_proto::Reply::Workspaces(rows)) => result(rows)?,
        Ok(genehub_proto::Reply::Providers(value)) => result(value)?,
        Ok(genehub_proto::Reply::Access(value)) => result(value)?,
        Ok(genehub_proto::Reply::FileAccess(value)) => result(value)?,
        Ok(genehub_proto::Reply::SpeechCapabilities(value)) => result(value)?,
        Ok(genehub_proto::Reply::HubMachines(rows)) => result(rows)?,
        Ok(genehub_proto::Reply::SessionPages(pages)) => result(pages)?,
        Ok(genehub_proto::Reply::Sessions(sessions)) => result(sessions)?,
        Ok(genehub_proto::Reply::SessionChanges(changes)) => result(changes)?,
        Ok(_) => anyhow::bail!("view returned an unexpected result"),
        Err(error) => return send_error(stream, 400, error.code, error.message).await,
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
    let snapshot = Snapshot::new(objects)?;
    let batch = snapshot.batch(None, None);
    if !respond_and_write(
        stream,
        services,
        &batch,
        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
    )
    .await?
    {
        return Ok(());
    }
    stream.finish().await
}

async fn handle_session_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: SyncRead,
) -> Result<()> {
    if request.known_items.is_some() {
        return send_error(
            stream,
            400,
            ErrorCode::BadRequest,
            "invalid session read scope",
        )
        .await;
    }
    let query = match serde_json::from_value::<genehub_proto::Request>(json!({
        "type": request.scope, "payload": request.query,
    })) {
        Ok(query) => query,
        Err(_) => {
            return send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "invalid session view query",
            )
            .await
        }
    };
    let state = &services.state;
    let principal = Principal::of(state, &services.access);
    if request.watch {
        return follow_session_view(stream, services, &principal, request, query).await;
    }
    let handled = crate::router::handle(state, services.access.transport, &principal, query).await;
    let reply = match handled.reply {
        Ok(reply) => reply,
        Err(error) => return super::endpoint::send_protocol_error(stream, error).await,
    };
    let snapshot = Snapshot::new(genehub_proto::session_views::session_view_reply(reply)?)?;
    let batch = snapshot.batch(None, request.known.as_deref());
    if !may_publish(services) {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await;
    }
    if !respond_and_write(stream, services, &batch, genehub_proto::MAX_SYNC_READ_BYTES).await? {
        return Ok(());
    }
    stream.finish().await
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
        Ok(genehub_proto::session_views::session_view_reply(reply)?)
    })
    .await
}

async fn handle_workspace_view(
    stream: &mut ServerStream,
    services: &PeerServices,
    request: SyncRead,
) -> Result<()> {
    use super::workspace_views::{git_objects, tree_objects, TreeQuery, View};

    let view = match request.query.clone() {
        Some(query) if request.scope == "file-tree" => serde_json::from_value::<TreeQuery>(query)
            .map(|mut query| {
                query.depth = Some(query.depth.unwrap_or(2).min(8));
                View::Tree(query)
            })
            .map_err(|_| "invalid file tree query"),
        Some(query) => serde_json::from_value::<WorkspaceQuery>(query)
            .map(|query| View::Git(query.workspace_id))
            .map_err(|_| "invalid Git status query"),
        None => Err("workspace view needs a query"),
    };
    let view = match view {
        Ok(view)
            if request.known_items.is_none()
                && (!request.watch
                    || !matches!(&view, View::Tree(query) if query.depth != Some(1))) =>
        {
            view
        }
        Err(message) => return send_error(stream, 400, ErrorCode::BadRequest, message).await,
        Ok(_) => {
            return send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "invalid workspace observation scope",
            )
            .await
        }
    };
    let query = || match &view {
        View::Tree(query) => genehub_proto::Request::FileTree {
            workspace_id: query.workspace_id.clone(),
            path: query.path.clone(),
            depth: query.depth,
        },
        View::Git(workspace) => genehub_proto::Request::GitStatus {
            workspace_id: workspace.clone(),
        },
    };
    let state = &services.state;
    let read = || async {
        let principal = Principal::of(state, &services.access);
        crate::router::handle(state, services.access.transport, &principal, query())
            .await
            .reply
    };
    let objects = |reply| match reply {
        genehub_proto::Reply::FileTree(tree) => tree_objects(tree),
        genehub_proto::Reply::GitStatus(status) => git_objects(status),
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
    if !may_publish(services) {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "sync authorization revoked",
        )
        .await;
    }
    let snapshot = Snapshot::new(objects(reply)?)?;
    let batch = snapshot.batch(None, request.known.as_deref());
    if !respond_and_write(
        stream,
        services,
        &batch,
        genehub_proto::MAX_SYNC_MESSAGE_BYTES,
    )
    .await?
    {
        return Ok(());
    }
    stream.finish().await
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
    let maximum = if genehub_proto::session_views::is_session_view(&request.scope) {
        genehub_proto::MAX_SYNC_READ_BYTES
    } else {
        genehub_proto::MAX_SYNC_MESSAGE_BYTES
    };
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
