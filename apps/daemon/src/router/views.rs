use std::path::Path;

use genehub_proto::{
    AgentSpaceChangePlan, AgentSpacePlanQuery, AgentSpaceReceiptQuery, BackgroundProcess,
    CatalogSessionRef, DeviceInventory, DirectoryListing, ErrorCode, FileAccessInfo, HubMachine,
    HubStatus, LogEntry, LogTail, PreviewDraftQuery, PreviewFeedbackDraft, PreviewFeedbackRecord,
    PreviewFeedbackSummary, PreviewReceiptQuery, PreviewReviewDraft, PreviewSourceInfo,
    PreviewSourceQuery, ProtocolError, ProviderReceiptQuery, SessionChangesQuery,
    SessionCreateArgs, SessionCreationReceipt, SessionPagesQuery, SessionQuery, SessionSummary,
    SupportDiagnostics, WorkspaceInfo, WorkspaceQuery,
};
use serde::Deserialize;
use serde_json::Value;

use super::{agent_error, hub_status, protocol_failure, record_operation, rejected, remote_status};
use crate::{
    authz::Principal,
    dataplane::{
        endpoint::PeerAccess,
        sync::{ConfirmedObjects, Snapshot},
    },
    session::manager::{HistoryQuery, HistoryRead},
    state::Shared,
};

macro_rules! projection {
    ($state:ident) => { None };
    ($state:ident, $mode:ident: workspace_view) => { None };
    ($state:ident, SessionWatch: $view:ident) => { None };
    ($state:ident, NativeWatch: session_catalog) => { Some($state.sessions.summary_source()) };
    ($state:ident, $mode:ident: $($source:ident).+) => { Some(&$state.$($source).+) };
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

macro_rules! owner_call {
    ($owner:expr, $method:ident, $input:expr, $($field:ident $(.$convert:ident)?),+) => {{
        let input = $input;
        ($owner).$method($(input.$field$(.$convert())?),+).await
    }};
    ($owner:expr, $method:ident, $input:expr) => {{
        let () = $input;
        ($owner).$method().await
    }};
}

macro_rules! view_value {
    ((observed $handler:tt $(, $field:ident)?), $state:ident, $caller:ident, $query:ident, $bound:ident, $peer:ident) => {{
        let (revision, value) = $state.sessions.summary_source().confirmed_read(|_| async {
            let (value, _): (_, Option<Value>) = view_value!($handler, $state, $caller, $query.clone(), $bound, $peer);
            Ok::<_, ProtocolError>(value)
        }).await;
        let value = value?;
        let (_, version) = crate::session::manager::summary_version(&value$(.$field)?).map_err(protocol_failure)?;
        (value, Some(serde_json::json!([revision, version])))
    }};
    ((with_observation $handler:ident), $state:ident, $caller:ident, $query:ident, $bound:ident, $peer:ident) => {
        $handler($state, $caller, $query, $bound).await?
    };
    ((session $reader:ident $(, $field:ident $(.$convert:ident)?)*), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{
        let input = $query;
        ($state.sessions.$reader(input.session_id.as_str(), $bound $(, input.$field$(.$convert())?)*).await.map_err(protocol_failure)?, None)
    }};
    ((config $module:ident::$reader:ident), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {
        { let () = $query; (crate::$module::$reader(&*$state.config.read().await), None) }
    };
    (($owner:ident $method:ident, $($fields:tt)+), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {
        (owner_call!($state.$owner, $method, $query, $($fields)+).map_err(protocol_failure)?, None)
    };
    ((read $($method:ident).+), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{
        let () = $query;
        ($state.$($method).+().await.map_err(protocol_failure)?, None)
    }};
    ((query $reader:path, $($field:ident.$convert:ident),+), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {
        ($reader($state, $(( $query ).$field.$convert()),+).await.map_err(protocol_failure)?, None)
    };
    ((caller $method:ident), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{ let () = $query; ($caller.$method(), None) }};
    ((await $($method:ident).+), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{ let () = $query; ($state.$($method).+().await, None) }};
    ((await $reader:path), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{ let () = $query; ($reader($state).await, None) }};
    (($($method:ident).+), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {{ let () = $query; ($state.$($method).+(), None) }};
    ((with_peer $handler:path), $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => {
        ($handler($state, $caller, $query, $peer).await.map_err(super::bad_request)?, None)
    };
    ($handler:ident, $state:ident, $caller:ident, $query:expr, $bound:ident, $peer:ident) => { ($handler($state, $caller, $query).await?, None) };
}

macro_rules! view_snapshot {
    ((workspace_view) $(: $output:ty)?, $state:ident, $caller:ident, $query:ident, $key:literal, $rows:expr, $after:ident, $known:ident, $bound:ident, $peer:ident) => {{
        let () = $query;
        unreachable!("workspace views are read by their observed workspace owner")
    }};
    ((indexed $handler:ident) $(: $output:ty)?, $state:ident, $caller:ident, $query:ident, $key:literal, $rows:expr, $after:ident, $known:ident, $bound:ident, $peer:ident) => {
        $handler($state, $query, $after, $known).await.map_err(protocol_failure)
    };
    ($handler:tt $(: $output:ty)?, $state:ident, $caller:ident, $query:ident, $key:literal, $rows:expr, $after:ident, $known:ident, $bound:ident, $peer:ident) => {{
        let (value, observation) $(: ($output, Option<Value>))? = view_value!($handler, $state, $caller, $query, $bound, $peer);
        let mut value = serde_json::to_value(value).map_err(|error| protocol_failure(error.into()))?;
        let mut objects = genehub_proto::session_views::project_rows(&mut value, $rows);
        objects.extend(observation.map(|revision| ("catalog.revision".into(), revision)));
        objects.insert($key.into(), value);
        Snapshot::new(objects).map_err(protocol_failure)
    }};
}

macro_rules! handlers {
    ($($scope:literal => ($query:ty, $handler:tt $(=> $output:ty)?, $key:literal, $bulk:literal $(# $preview_share:literal)? $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)? $(, debounce: $debounce:literal)?);)+) => {
        pub(crate) fn registered_projection<'a>(
            state: &'a Shared, scope: &str,
        ) -> Option<&'a crate::dataplane::sync::Projection> {
            match scope {
                $($scope => projection!(state $(, $mode: $($source).+)?),)+
                _ => None,
            }
        }
        pub(crate) fn valid_query(scope: &str, query: Option<&Value>) -> bool {
            let query = query.unwrap_or(&Value::Null);
            match scope {
                $($scope => <$query>::deserialize(query).is_ok(),)+
                _ => false,
            }
        }

        pub(crate) async fn snapshot(
            state: &Shared, caller: &Principal, scope: &str, query: Option<&Value>,
            after: Option<u64>, known: &ConfirmedObjects,
            bound: Option<&CatalogSessionRef>, peer: &PeerAccess,
        ) -> Result<Snapshot, ProtocolError> {
            let query = query.unwrap_or(&Value::Null);
            match scope {
                $($scope => {
                    let query: $query = <$query>::deserialize(query).map_err(|_| ProtocolError {
                        code: ErrorCode::BadRequest,
                        message: "invalid view query".into(),
                    })?;
                    view_snapshot!($handler $(: $output)?, state, caller, query, $key, rows!($($rows)?), after, known, bound, peer)
                },)+
                _ => unreachable!("native views use the same registration for lookup and dispatch"),
            }
        }
    };
}
genehub_proto::native_sync_views!(handlers);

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

pub(crate) fn reply_body(reply: impl serde::Serialize) -> Result<Vec<u8>, ProtocolError> {
    serde_json::to_vec(&reply).map_err(|error| protocol_failure(error.into()))
}

pub(crate) fn action_body<T: serde::Serialize>(data: T) -> Result<Vec<u8>, ProtocolError> {
    #[derive(serde::Serialize)]
    struct ActionReply<T> {
        #[serde(rename = "type")]
        kind: &'static str,
        data: T,
    }
    reply_body(ActionReply {
        kind: "action",
        data,
    })
}

use genehub_proto::{
    AccessSetupResult, AgentTestResult, ClientDebugValue, DeviceCredential, DeviceInvite,
    HubClaimResult, HubTicket, PreviewFeedbackResponse, ProviderOperationReceipt,
    SessionArtifactBundle, SessionArtifactUpload, SpeechCapabilities, SpeechFeedbackReceipt,
    UpdateStatus,
};

macro_rules! scoped_peer {
    (preview, $caller:expr) => {
        matches!($caller, Principal::PreviewShare { .. })
    };
}

macro_rules! peer_arg {
    (preview, $peer:expr) => {
        $peer
    };
}

// The registry can call an owner directly when an action needs no other
// product decisions. These handlers still pass the common admission checks.
macro_rules! action_value {
    ((artifact $method:ident, $($field:ident $(.$convert:ident)?),+), $state:ident, $caller:ident, $args:ident) => {
        $state.sessions.artifact_storage(&$args.session_id).await
            .and_then(|storage| storage.$method($($args.$field$(.$convert())?),+))
            .map_err(protocol_failure)
    };
    ((write $method:ident), $state:ident, $caller:ident, $args:ident) => {
        $state.$method($args).await.map_err(protocol_failure)
    };
    ((delegate $method:path => $map:path, $($field:ident $(.$convert:ident)?),+), $state:ident, $caller:ident, $args:ident) => {
        $method($state, $($args.$field$(.$convert())?),+).await.map_err($map)
    };
    ((ready $receiver:path => $method:ident, $map:path $(, $field:ident $(.$convert:ident)?)*), $state:ident, $caller:ident, $args:ident) => {
        match $receiver($state) {
            Ok(owner) => owner_call!(owner, $method, $args $(, $field$(.$convert)?)*).map_err($map),
            Err(error) => Err(error),
        }
    };
    ((agent $method:ident, $($fields:tt)+), $state:ident, $caller:ident, $args:ident) => {
        owner_call!($state.registry, $method, &$args, agent_id.as_str, $($fields)+)
            .map_err(|error| agent_error($state, &$args.agent_id, error))
    };
    (($owner:ident $method:ident @ $map:ident, $($fields:tt)+), $state:ident, $caller:ident, $args:ident) => {
        owner_call!($state.$owner, $method, $args, $($fields)+).map_err(super::$map)
    };
    (($owner:ident $method:ident, $($fields:tt)+), $state:ident, $caller:ident, $args:ident) => {
        owner_call!($state.$owner, $method, $args, $($fields)+).map_err(protocol_failure)
    };
    ($handler:ident, $state:ident, $caller:ident, $args:ident $(, $peer:expr)?) => {
        super::$handler($state, $caller, $args $(, $peer)?).await
    };
}

macro_rules! action_handlers {
    ($($name:literal => ($variant:ident, $args:ty, $handler:tt, $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? => $output:ty);)+) => {
        pub(crate) async fn execute_action(
            state: &Shared, caller: &Principal, transport: genehub_proto::TransportKind,
            action: genehub_proto::registry::NativeAction,
            peer: Option<&crate::dataplane::endpoint::PeerAccess>,
        ) -> Result<Vec<u8>, ProtocolError> {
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
                        let reply: Result<$output, ProtocolError> = action_value!($handler, state, caller, args $(, peer_arg!($scope, peer))?);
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

async fn devices(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<genehub_proto::DeviceInventory, ProtocolError> {
    Ok(genehub_proto::DeviceInventory {
        devices: state.devices.list(),
        remote: super::remote_status(state).await,
    })
}

async fn provider_receipt(
    state: &Shared,
    caller: &Principal,
    query: ProviderReceiptQuery,
) -> Result<ProviderOperationReceipt, ProtocolError> {
    super::provider_session(caller, &query.session_id)?;
    crate::provider_control::receipt(state, &query.session_id, &query.action_id)
        .await
        .map_err(super::provider_operation_failure)
}

async fn session_creation_receipt(
    state: &Shared,
    _: &Principal,
    args: SessionCreateArgs,
) -> Result<Option<SessionCreationReceipt>, ProtocolError> {
    let operation = args.creation_id.as_deref().ok_or_else(|| ProtocolError {
        code: ErrorCode::BadRequest,
        message: "creationId is required to look up a creation receipt".into(),
    })?;
    state
        .sessions
        .creation_receipt(
            &args.workspace_id,
            operation,
            &super::session_creation_parameters(&args),
        )
        .await
        .map(|summary| {
            summary.map(|summary| SessionCreationReceipt {
                workspace_id: summary.workspace_id,
                session_id: summary.id,
            })
        })
        .map_err(protocol_failure)
}

async fn session_read(
    state: &Shared,
    _caller: &Principal,
    query: HistoryQuery,
    bound: Option<&CatalogSessionRef>,
) -> Result<(HistoryRead, Option<Value>), ProtocolError> {
    if !query.timeline() {
        let history = state
            .sessions
            .read_history(query, bound)
            .await
            .map_err(protocol_failure)?;
        return Ok((history, None));
    }
    let (revision, history) = state
        .sessions
        .summary_source()
        .confirmed_read(|_| async { state.sessions.read_history(query.clone(), bound).await })
        .await;
    let history = history.map_err(protocol_failure)?;
    let HistoryRead::Timeline(snapshot) = &history else {
        unreachable!("timeline query returned a different history projection");
    };
    let (_, version) =
        crate::session::manager::summary_version(&snapshot.summary).map_err(protocol_failure)?;
    Ok((history, Some(serde_json::json!([revision, version]))))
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
    _: &Principal,
    query: ImportQuery,
) -> Result<genehub_proto::SessionImportListing, ProtocolError> {
    let workspace = state
        .workspaces
        .get(&query.workspace_id)
        .await
        .map_err(protocol_failure)?;
    state
        .sessions
        .list_imports(&query.workspace_id, workspace.root, query.limit)
        .await
        .map_err(protocol_failure)
}

async fn session_pages(
    state: &Shared,
    _: &Principal,
    SessionPagesQuery {
        requests,
        include_archived,
    }: SessionPagesQuery,
) -> Result<Vec<genehub_proto::SessionPageResult>, ProtocolError> {
    let mut scopes = std::collections::HashSet::new();
    if requests.is_empty()
        || requests.len() > 10
        || requests
            .iter()
            .any(|r| r.limit == 0 || r.limit > 100 || !scopes.insert(r.workspace_id.as_deref()))
        || requests.iter().map(|r| r.limit as u64).sum::<u64>() > 100
        || (requests.len() > 1 && requests.iter().any(|r| r.workspace_id.is_none()))
    {
        return rejected(
            ErrorCode::BadRequest,
            "page requests must be unique, bounded to 100 rows, and global scope must be alone",
        );
    }
    let key = serde_json::to_string(&(&requests, include_archived))
        .map_err(|error| protocol_failure(error.into()))?;
    state
        .sessions
        .summary_source()
        .query_source(&state.machine, Some(&key), |read| {
            let requests = &requests;
            async move {
                let mut pages = Vec::with_capacity(requests.len());
                for request in requests {
                    let page = crate::diagnostics::read::observe(
                        "session_page",
                        request.workspace_id.as_deref(),
                        None,
                        state.sessions.read_page(&read, request, include_archived),
                    )
                    .await;
                    pages.push(
                        page.unwrap_or_else(|error| genehub_proto::SessionPageResult {
                            workspace_id: request.workspace_id.clone(),
                            error: Some(format!("{error:#}")),
                            ..Default::default()
                        }),
                    );
                }
                Ok(pages)
            }
        })
        .await
        .map_err(protocol_failure)
}

async fn session_changes(
    state: &Shared,
    _: &Principal,
    query: SessionChangesQuery,
) -> Result<genehub_proto::SessionChangesResult, ProtocolError> {
    let workspaces: std::collections::HashSet<_> =
        query.workspace_ids.iter().map(String::as_str).collect();
    if !(1..=100).contains(&workspaces.len())
        || workspaces.len() != query.workspace_ids.len()
        || !(1..=500).contains(&query.limit)
    {
        return rejected(
            ErrorCode::BadRequest,
            "session changes need 1..100 distinct projects and a limit of 1..500",
        );
    }
    let key = serde_json::to_string(&query).map_err(|error| protocol_failure(error.into()))?;
    state
        .sessions
        .summary_source()
        .query_source(&state.machine, Some(&key), |read| {
            let (workspaces, query) = (&workspaces, &query);
            async move { state.sessions.changes(&read, workspaces, query).await }
        })
        .await
        .map_err(protocol_failure)
}

async fn hub_machines(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<Vec<HubMachine>, ProtocolError> {
    match state.link.get() {
        Some(link) => link.machines().await.map_err(protocol_failure),
        None => Ok(Vec::new()),
    }
}

async fn processes(
    state: &Shared,
    caller: &Principal,
    query: Option<WorkspaceQuery>,
) -> Result<Vec<BackgroundProcess>, ProtocolError> {
    let workspace = query.as_ref().map(|query| query.workspace_id.as_str());
    let rows = crate::dataplane::service_preview::process_snapshot(state, caller, workspace)
        .await
        .map_err(protocol_failure)?;
    if workspace.is_none() {
        state.processes.observation.published(&rows);
    }
    Ok(rows)
}

async fn space_children(
    state: &Shared,
    _: &Principal,
    query: WorkspaceQuery,
) -> Result<Vec<WorkspaceInfo>, ProtocolError> {
    let result = state
        .workspaces
        .schedulable_children(&query.workspace_id)
        .await
        .map_err(super::bad_request);
    record_operation(state, "agentSpace.children", &result);
    result
}

async fn agent_space_change_plan(
    state: &Shared,
    _: &Principal,
    query: AgentSpacePlanQuery,
) -> Result<AgentSpaceChangePlan, ProtocolError> {
    let plan_digest = super::checked_space_plan(state, &query)
        .await
        .map_err(|error| ProtocolError {
            code: ErrorCode::Conflict,
            message: format!("{error:#}"),
        })?;
    Ok(AgentSpaceChangePlan {
        schema: "genehub.agent-space-change-plan.v1".into(),
        plan_digest,
        query,
    })
}

async fn agent_space_receipt(
    state: &Shared,
    _: &Principal,
    query: AgentSpaceReceiptQuery,
) -> Result<Option<WorkspaceInfo>, ProtocolError> {
    Ok(state
        .config
        .read()
        .await
        .agent_space_receipt(&query.workspace_id, &query.action_id)
        .map(|entry| entry.workspace.clone()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentLogQuery {
    agent_id: String,
    lines: Option<u32>,
}

async fn agent_logs(
    state: &Shared,
    _caller: &Principal,
    query: AgentLogQuery,
) -> Result<Vec<String>, ProtocolError> {
    state
        .registry
        .logs(
            &query.agent_id,
            query.lines.unwrap_or(200).clamp(1, 500) as usize,
        )
        .map_err(|error| agent_error(state, &query.agent_id, error))
}

async fn diagnostics(
    state: &Shared,
    _caller: &Principal,
    (): (),
) -> Result<SupportDiagnostics, ProtocolError> {
    Ok(state.diagnostics.snapshot(
        &state.version,
        &hub_status(state).await,
        &remote_status(state).await,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogQuery {
    name: Option<String>,
}

async fn log_tail(
    state: &Shared,
    _caller: &Principal,
    query: LogQuery,
) -> Result<LogTail, ProtocolError> {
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

async fn directory_list(
    state: &Shared,
    _caller: &Principal,
    query: DirectoryQuery,
) -> Result<DirectoryListing, ProtocolError> {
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
