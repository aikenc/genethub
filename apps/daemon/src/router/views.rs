use std::path::Path;
use std::sync::Arc;

use genehub_proto::registry::ViewRegistration;
use genehub_proto::{
    AgentSpaceChangePlan, AgentSpacePlanQuery, AgentSpaceReceiptQuery, BackgroundProcess,
    CatalogSessionRef, DeviceInventory, DirectoryListing, ErrorCode, HubMachine, LogEntry, LogTail,
    PreviewDraftQuery, PreviewReceiptQuery, PreviewSourceQuery, ProviderOperationReceipt,
    ProviderReceiptQuery, SessionChangesQuery, SessionCreateArgs, SessionCreationReceipt,
    SessionPagesQuery, SessionQuery, SupportDiagnostics, SyncRead, WorkspaceQuery,
};
use serde::Deserialize;
use serde_json::Value;

use super::{
    agent_error, agent_space_receipt, hub_status, protocol_failure, record_operation,
    remote_status, space_children, wire_error, ProtocolResult,
};
use crate::{
    authz::Principal,
    dataplane::{
        endpoint::{require_request, PeerServices, ServerStream},
        sync::{publish_view, ConfirmedObjects, Projection, ReadPolicy, Snapshot, INVALID_HINTS},
        workspace_views,
    },
    session::manager::{HistoryQuery, HistoryRead},
    state::Shared,
};

enum ViewSource<'a> {
    Workspace,
    Session,
    Observed(&'a Projection),
    Processes(&'a Projection),
    Uncached,
}

macro_rules! view_source {
    ($state:ident) => { ViewSource::Uncached };
    ($state:ident, $mode:ident: workspace_view) => { ViewSource::Workspace };
    ($state:ident, SessionWatch: $view:ident) => { ViewSource::Session };
    ($state:ident, Processes: $($source:ident).+) => { ViewSource::Processes(&$state.$($source).+) };
    ($state:ident, NativeWatch: session_catalog) => { ViewSource::Observed($state.sessions.summary_source()) };
    ($state:ident, $mode:ident: $($source:ident).+) => { ViewSource::Observed(&$state.$($source).+) };
}

macro_rules! rows {
    () => {
        &[][..]
    };
    ($rows:expr) => {
        $rows
    };
}

const PROCESS_ROWS: &[(&str, &[&str])] = &[(
    "",
    &[
        "/workspaceId",
        "/sessionId",
        "/pid",
        "/service/runId",
        "/service/entryPath",
    ],
)];

macro_rules! view_snapshot {
    ((workspace_view) $(: $output:ty)?, $input:ty, $view:ident, $key:literal, $rows:expr, $after:ident, $known:ident) => {{
        unreachable!("workspace views are read by their observed workspace owner")
    }};
    ((indexed $handler:ident) $(: $output:ty)?, $input:ty, $view:ident, $key:literal, $rows:expr, $after:ident, $known:ident) => {
        $handler(&$view.services.state, $view.catalog_history, $after, $known).await.map_err(protocol_failure)
    };
    ((($($parameter:pat),+) $body:block) $(: $output:ty)?, $input:ty, $view:ident, $key:literal, $rows:expr, $after:ident, $known:ident) => {{
        let query = <$input>::deserialize($view.query)
            .map_err(|_| wire_error(ErrorCode::BadRequest, "invalid view query"))?;
        let ($($parameter),+) = (&$view.services.state, $view.caller, query, $view.bound, &$view.services.access);
        let (value, observation): (_, Option<Value>) = $body;
        let mut value = serde_json::to_value(value).map_err(|error| protocol_failure(error.into()))?;
        let mut objects = genehub_proto::session_views::project_rows(&mut value, $rows);
        objects.extend(observation.map(|revision| ("catalog.revision".into(), revision)));
        objects.insert($key.into(), value);
        Snapshot::new(objects).map_err(protocol_failure)
    }};
}

struct NativeView<'a> {
    services: &'a PeerServices,
    caller: &'a Principal,
    scope: &'a str,
    query: &'a Value,
    catalog_history: Option<bool>,
    bound: Option<&'a CatalogSessionRef>,
}

macro_rules! indexed_query {
    ((indexed $handler:ident), $input:ty, $raw:ident) => {
        <$input>::deserialize($raw)
    };
    ($handler:tt, $input:ty, $raw:ident) => {
        Ok(None)
    };
}

macro_rules! handlers {
    ($($scope:literal => ($query:ty, $handler:tt $(=> $output:ty)?, $key:literal, $bulk:literal $(# $preview_share:literal)? $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)? $(, debounce: $debounce:literal)?);)+) => {
        fn registered_reader<'a>(
            state: &'a Shared, scope: &str, raw: &Value,
        ) -> serde_json::Result<(ViewSource<'a>, Option<bool>)> {
            match scope {
                $($scope => Ok((view_source!(state $(, $mode: $($source).+)?),
                    indexed_query!($handler, $query, raw)?)),)+
                _ => unreachable!("native views use the same registration for lookup and dispatch"),
            }
        }

        impl NativeView<'_> {
            async fn snapshot(&self, after: Option<u64>, known: &ConfirmedObjects) -> ProtocolResult<Snapshot> {
                match self.scope {
                    $($scope => view_snapshot!($handler $(: $output)?, $query, self, $key, rows!($($rows)?), after, known),)+
                    _ => unreachable!("native views use the same registration for lookup and dispatch"),
                }
            }
        }
    };
}
genehub_proto::native_sync_views!(handlers);

pub(crate) async fn serve(
    stream: &mut ServerStream,
    services: &PeerServices,
    caller: &Principal,
    request: &SyncRead,
    view: &ViewRegistration,
) -> anyhow::Result<()> {
    let state = &services.state;
    let query = request.query.as_ref().unwrap_or(&Value::Null);
    let (registered_source, catalog_history) =
        require_request!(stream, registered_reader(state, view.scope, query), _ => INVALID_HINTS);
    if matches!(registered_source, ViewSource::Workspace) {
        return workspace_views::serve(stream, services, request, view).await;
    }
    if (matches!(registered_source, ViewSource::Processes(_))
        && request.watch
        && request.query.is_some())
        || (!view.indexed && request.known_items.is_some())
    {
        return stream.bad_request(INVALID_HINTS).await;
    }
    if request.known_items.as_ref().is_some_and(|known| {
        known.len() > 16_096
            || known
                .iter()
                .any(|(key, version)| key.len() > 900 || version.len() > 66)
    }) {
        return stream.bad_request("invalid cached read set").await;
    }

    let mut binding = None;
    let _processes;
    let source = match registered_source {
        ViewSource::Session if request.watch => {
            let query = require_request!(stream, SessionQuery::deserialize(query), _ => "invalid view query");
            binding = match state.sessions.session_source(&query.session_id).await {
                Ok(owner) => Some(owner),
                Err(error) => return stream.send_error(ErrorCode::NotFound, error.to_string()).await,
            };
            binding.as_ref().map(|(_, source)| source)
        }
        ViewSource::Processes(source) => {
            if request.known.is_some() || !request.watch || !source.has_watchers() {
                source.invalidate();
            }
            _processes = state.processes.observation.open(
                &state.processes, &state.paths.root.join("service-previews"),
            );
            Some(source)
        }
        ViewSource::Observed(source) => Some(source),
        _ => None,
    };
    let key = request
        .query
        .as_ref()
        .filter(|_| source.is_some() && binding.is_none() && !view.indexed)
        .map(|query| format!("{}:{query}", view.scope));
    let native = NativeView {
        services,
        caller,
        scope: view.scope,
        query,
        catalog_history,
        bound: binding.as_ref().map(|(key, _)| key),
    };
    let policy = key
        .as_deref()
        .map_or(ReadPolicy::Cached, |key| ReadPolicy::Query(Some(key)));
    let native = &native;
    let read_view =
        |after, known: Arc<ConfirmedObjects>| async move { native.snapshot(after, &known).await };
    publish_view(stream, services, source, request, view, policy, read_view).await
}

async fn read_directory(
    state: &Shared,
    history: Option<bool>,
    after: Option<u64>,
    known: &ConfirmedObjects,
) -> anyhow::Result<Snapshot> {
    state
        .sessions
        .summary_source()
        .query_source(&state.machine, None, |read| async move {
            let mut snapshot = state
                .sessions
                .query_directory(&read, known, after, history)
                .await?;
            snapshot.include(state.workspaces.summary_objects().await?.as_ref());
            Ok(snapshot)
        })
        .await
}

pub(crate) fn reply_body(reply: impl serde::Serialize) -> ProtocolResult<Vec<u8>> {
    serde_json::to_vec(&reply).map_err(|error| protocol_failure(error.into()))
}

pub(crate) fn action_body(data: impl serde::Serialize) -> ProtocolResult<Vec<u8>> {
    #[derive(serde::Serialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum Reply<T> {
        Action { data: T },
    }
    reply_body(Reply::Action { data })
}

macro_rules! scoped_peer {
    (preview, $caller:expr) => {
        matches!($caller, Principal::PreviewShare { .. })
    };
}

macro_rules! action_handlers {
    ($($name:literal => ($variant:ident, $args:ty, (($($parameter:pat),+) $body:block), $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? => $output:ty);)+) => {
        pub(crate) async fn execute_action(
            state: &Shared, caller: &Principal, transport: genehub_proto::TransportKind,
            action: genehub_proto::registry::NativeAction,
            peer: Option<&crate::dataplane::endpoint::PeerAccess>,
        ) -> ProtocolResult<Vec<u8>> {
            let name = action.name();
            let result = match action {
                $(genehub_proto::registry::NativeAction::$variant(args) => {
                    if !caller.is_full() $(&& !scoped_peer!($scope, caller))? {
                        return super::rejected(ErrorCode::Forbidden, "this connection does not permit this operation");
                    }
                    $(if transport != genehub_proto::TransportKind::$transport {
                        super::rejected(ErrorCode::Forbidden, $denial)
                    } else)?
                    {
                        let reply: ProtocolResult<_> = async {
                            let ($($parameter),+) = (state, caller, args, peer);
                            $body
                        }.await;
                        reply.and_then(action_body)
                    }
                },)+
            };
            if !matches!(name, "client.debug" | "preview.feedback.write") { super::record_operation(state, name, &result); }
            result
        }
    };
}
genehub_proto::native_sync_actions!(action_handlers);

async fn devices(state: &Shared) -> DeviceInventory {
    DeviceInventory {
        devices: state.devices.list(),
        remote: super::remote_status(state).await,
    }
}

async fn provider_receipt(
    state: &Shared,
    caller: &Principal,
    query: ProviderReceiptQuery,
) -> ProtocolResult<ProviderOperationReceipt> {
    super::require_own_session(caller, &query.session_id, super::PROVIDER_SESSION_DENIED)?;
    crate::provider_control::receipt(state, &query.session_id, &query.action_id)
        .await
        .map_err(super::provider_operation_failure)
}

async fn session_creation_receipt(
    state: &Shared,
    args: SessionCreateArgs,
) -> anyhow::Result<Option<SessionCreationReceipt>> {
    let Some(id) = args.creation_id.as_deref() else {
        return super::reject(
            ErrorCode::BadRequest,
            "creationId is required to look up a creation receipt",
        );
    };
    let parameters = super::session_creation_parameters(&args);
    let receipt = state
        .sessions
        .creation_receipt(&args.workspace_id, id, &parameters)
        .await?;
    Ok(receipt.map(|summary| SessionCreationReceipt {
        workspace_id: summary.workspace_id,
        session_id: summary.id,
    }))
}

async fn session_read(
    state: &Shared,
    query: HistoryQuery,
    bound: Option<&CatalogSessionRef>,
) -> anyhow::Result<(HistoryRead, Option<Value>)> {
    if !query.timeline() {
        let history = state.sessions.read_history(query, bound).await?;
        return Ok((history, None));
    }
    let (revision, history) = state
        .sessions
        .summary_source()
        .confirmed_read(|_| async { state.sessions.read_history(query.clone(), bound).await })
        .await;
    stamp_catalog(revision, history?, |history| match history {
        HistoryRead::Timeline(snapshot) => &snapshot.summary,
        _ => unreachable!("timeline query returned a different history projection"),
    })
}

fn stamp_catalog<T>(
    revision: u64,
    value: T,
    summary: fn(&T) -> &genehub_proto::SessionSummary,
) -> anyhow::Result<(T, Option<Value>)> {
    let (_, version) = crate::session::manager::summary_version(summary(&value))?;
    Ok((value, Some(serde_json::json!([revision, version]))))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrunksQuery {
    session_id: String,
    refs: Vec<genehub_proto::TrunkLocator>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportQuery {
    workspace_id: String,
    limit: Option<u32>,
}

async fn session_import_candidates(
    state: &Shared,
    query: ImportQuery,
) -> anyhow::Result<genehub_proto::SessionImportListing> {
    let workspace = state.workspaces.get(&query.workspace_id).await?;
    state
        .sessions
        .list_imports(&query.workspace_id, workspace.root, query.limit)
        .await
}

async fn session_pages(
    state: &Shared,
    SessionPagesQuery {
        requests,
        include_archived,
    }: SessionPagesQuery,
) -> anyhow::Result<Vec<genehub_proto::SessionPageResult>> {
    let mut scopes = std::collections::HashSet::new();
    if requests.is_empty()
        || requests.len() > 10
        || requests
            .iter()
            .any(|r| r.limit == 0 || r.limit > 100 || !scopes.insert(r.workspace_id.as_deref()))
        || requests.iter().map(|r| r.limit as u64).sum::<u64>() > 100
        || (requests.len() > 1 && requests.iter().any(|r| r.workspace_id.is_none()))
    {
        return super::reject(
            ErrorCode::BadRequest,
            "page requests must be unique, bounded to 100 rows, and global scope must be alone",
        );
    }
    let key = serde_json::to_string(&(&requests, include_archived))?;
    let requests = &requests;
    state
        .sessions
        .summary_source()
        .query_source(&state.machine, Some(&key), |read| async move {
            let mut pages = Vec::with_capacity(requests.len());
            for request in requests {
                let result = crate::diagnostics::read::observe(
                    "session_page",
                    request.workspace_id.as_deref(),
                    None,
                    state.sessions.read_page(&read, request, include_archived),
                )
                .await;
                pages.push(
                    result.unwrap_or_else(|error| genehub_proto::SessionPageResult {
                        workspace_id: request.workspace_id.clone(),
                        error: Some(format!("{error:#}")),
                        ..Default::default()
                    }),
                );
            }
            Ok(pages)
        })
        .await
}

async fn session_changes(
    state: &Shared,
    query: SessionChangesQuery,
) -> anyhow::Result<genehub_proto::SessionChangesResult> {
    let workspaces: std::collections::HashSet<_> =
        query.workspace_ids.iter().map(String::as_str).collect();
    if !(1..=100).contains(&workspaces.len())
        || workspaces.len() != query.workspace_ids.len()
        || !(1..=500).contains(&query.limit)
    {
        return super::reject(
            ErrorCode::BadRequest,
            "session changes need 1..100 distinct projects and a limit of 1..500",
        );
    }
    let key = serde_json::to_string(&query)?;
    let (workspaces, query) = (&workspaces, &query);
    state
        .sessions
        .summary_source()
        .query_source(&state.machine, Some(&key), |read| async move {
            state.sessions.changes(&read, workspaces, query).await
        })
        .await
}

async fn hub_machines(state: &Shared) -> anyhow::Result<Vec<HubMachine>> {
    match state.link.get() {
        Some(link) => link.machines().await,
        None => Ok(Vec::new()),
    }
}

async fn processes(
    state: &Shared,
    caller: &Principal,
    query: Option<WorkspaceQuery>,
) -> ProtocolResult<Vec<BackgroundProcess>> {
    let workspace = query.as_ref().map(|query| query.workspace_id.as_str());
    let rows = crate::dataplane::service_preview::process_snapshot(state, caller, workspace)
        .await
        .map_err(protocol_failure)?;
    if workspace.is_none() {
        state.processes.observation.published(&rows);
    }
    Ok(rows)
}

async fn agent_space_change_plan(
    state: &Shared,
    query: AgentSpacePlanQuery,
) -> ProtocolResult<AgentSpaceChangePlan> {
    let plan_digest = super::checked_space_plan(state, &query)
        .await
        .map_err(|error| wire_error(ErrorCode::Conflict, format!("{error:#}")))?;
    Ok(AgentSpaceChangePlan {
        schema: "genehub.agent-space-change-plan.v1".into(),
        plan_digest,
        query,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentLogQuery {
    agent_id: String,
    lines: Option<u32>,
}

async fn agent_logs(state: &Shared, query: AgentLogQuery) -> ProtocolResult<Vec<String>> {
    state
        .registry
        .logs(
            &query.agent_id,
            query.lines.unwrap_or(200).clamp(1, 500) as usize,
        )
        .map_err(|error| agent_error(state, &query.agent_id, error))
}

async fn diagnostics(state: &Shared) -> SupportDiagnostics {
    state.diagnostics.snapshot(
        &state.version,
        &hub_status(state).await,
        &remote_status(state).await,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogQuery {
    name: Option<String>,
}

async fn log_tail(state: &Shared, query: LogQuery) -> ProtocolResult<LogTail> {
    let dir = state.paths.logs_dir();
    let name = query.name.unwrap_or_else(|| "daemon.log".to_string());
    let text = crate::logs::tail(&dir, &name, crate::logs::DEFAULT_TAIL_BYTES)
        .map_err(protocol_failure)?;
    Ok(LogTail {
        path: dir.join(&name).display().to_string(),
        name,
        text,
        files: crate::logs::list(&dir)
            .into_iter()
            .map(|(name, bytes)| LogEntry { name, bytes })
            .collect(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryQuery {
    path: Option<String>,
}

async fn directory_list(state: &Shared, query: DirectoryQuery) -> ProtocolResult<DirectoryListing> {
    let result = crate::workspace::list_directory(query.path.as_deref().map(Path::new))
        .map_err(protocol_failure);
    record_operation(state, "directory.list", &result);
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpeechContextQuery {
    workspace_id: String,
    session_id: Option<String>,
    draft: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use genehub_proto::{registry::NativeAction, SpeechRuntimeChange, TransportKind};

    #[tokio::test]
    async fn speech_adapter_registration_requires_local_transport() {
        let root = tempfile::tempdir().unwrap();
        let state = crate::AppState::build(crate::config::Paths::new(root.path()))
            .await
            .unwrap();
        let change = || {
            NativeAction::SpeechRuntimeConfigure(SpeechRuntimeChange {
                command: None,
                args: None,
            })
        };
        let denied = Box::pin(execute_action(
            &state,
            &Principal::LocalUser,
            TransportKind::Forwarded,
            change(),
            None,
        ))
        .await
        .unwrap_err();
        assert_eq!(denied.code, ErrorCode::Forbidden);
        assert_eq!(
            denied.message,
            "语音 runtime 只能由这台电脑上的本地用户注册或移除"
        );
        Box::pin(execute_action(
            &state,
            &Principal::LocalUser,
            TransportKind::Loopback,
            change(),
            None,
        ))
        .await
        .expect("a local caller can unregister the speech adapter");
    }
}
