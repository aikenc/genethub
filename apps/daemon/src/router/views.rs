use std::path::Path;

use genehub_proto::{
    AccessReport, AgentSpaceChangePlan, AgentSpacePlanQuery, CallerAuthority, DeviceInventory,
    DirectoryListing, ErrorCode, FileAccessInfo, HubMachine, LogEntry, LogTail, ProtocolError,
    SessionChangesQuery, SessionCreateArgs, SessionCreationReceipt, SessionPagesQuery,
    SpeechContextPack, SupportDiagnostics, WorkspaceInfo,
};
use serde::Deserialize;
use serde_json::Value;

use super::{agent_error, hub_status, protocol_failure, record_operation, remote_status};
use crate::{authz::Principal, state::Shared};
use std::collections::BTreeMap;

macro_rules! projection {
    ($state:ident) => { None };
    ($state:ident, SessionWatch: $view:ident) => { None };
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

macro_rules! view_value {
    ((await $($method:ident).+), $state:ident, $caller:ident, $query:expr) => {{ let () = $query; $state.$($method).+().await }};
    (($($method:ident).+), $state:ident, $caller:ident, $query:expr) => {{ let () = $query; $state.$($method).+() }};
    ($handler:ident, $state:ident, $caller:ident, $query:expr) => { $handler($state, $caller, $query).await? };
}

macro_rules! handlers {
    ($($scope:literal => ($query:ty, $handler:tt $(=> $output:ty)?, $key:literal, $bulk:literal $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)?);)+) => {
        pub(crate) fn registered_projection<'a>(
            state: &'a Shared, scope: &str,
        ) -> Option<&'a crate::dataplane::sync::Projection> {
            match scope {
                $($scope => projection!(state $(, $mode: $($source).+)?),)+
                _ => None,
            }
        }
        pub(crate) async fn snapshot(
            state: &Shared, caller: &Principal, scope: &str, query: Option<Value>,
        ) -> Result<BTreeMap<String, Value>, ProtocolError> {
            let query = query.unwrap_or_default();
            let (key, result, rows): (_, _, &[(&str, &[&str])]) = match scope {
                $($scope => {
                    let query: $query = serde_json::from_value(query).map_err(|_| ProtocolError {
                        code: ErrorCode::BadRequest,
                        message: "invalid view query".into(),
                    })?;
                    let value $( : $output )? = view_value!($handler, state, caller, query);
                    ($key, serde_json::to_value(value), rows!($($rows)?))
                },)+
                _ => unreachable!("native views use the same registration for lookup and dispatch"),
            };
            let mut result = result.map_err(|error| ProtocolError {
                code: ErrorCode::Internal, message: error.to_string(),
            })?;
            let mut objects = genehub_proto::session_views::project_rows(&mut result, rows);
            objects.insert(key.into(), result);
            Ok(objects)
        }
    };
}
genehub_proto::native_sync_views!(handlers);

pub(crate) fn reply_body(reply: impl serde::Serialize) -> Result<Vec<u8>, ProtocolError> {
    serde_json::to_vec(&reply).map_err(|error| ProtocolError {
        code: ErrorCode::Internal,
        message: error.to_string(),
    })
}

pub(crate) fn action_body<T: serde::Serialize>(data: T) -> Result<Vec<u8>, ProtocolError> {
    #[derive(serde::Serialize)]
    struct ActionReply<T> {
        #[serde(rename = "type")]
        kind: &'static str,
        data: T,
    }
    reply_body(ActionReply { kind: "action", data })
}

macro_rules! action_response {
    ($result:expr) => { $result.and_then(reply_body) };
    ($result:expr, $output:ty) => { $result.and_then(|value: $output| action_body(value)) };
}

use genehub_proto::{DeviceCredential, DeviceInvite, ProviderOperationReceipt, UpdateDownload, UpdateStatus};

macro_rules! action_handlers {
    ($($name:literal => ($variant:ident, $args:ty, $handler:ident, $receipt:literal, $guard:literal $(=> $output:ty)?);)+) => {
        pub(crate) async fn execute_action(
            state: &Shared, caller: &Principal, action: genehub_proto::registry::NativeAction,
        ) -> Result<Vec<u8>, ProtocolError> {
            if !caller.is_full() {
                return super::rejected(ErrorCode::Forbidden, "this connection does not permit this operation").and_then(reply_body);
            }
            let name = action.name();
            let result = match action {
                $(genehub_proto::registry::NativeAction::$variant(args) => action_response!(super::$handler(state, caller, args).await $(, $output)?),)+
            };
            super::record_operation(state, name, &result);
            result
        }
    };
}
genehub_proto::native_sync_actions!(action_handlers);

async fn agents(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<Vec<genehub_proto::AgentInfo>, ProtocolError> {
    Ok(super::agent_infos(state).await)
}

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

async fn hub_status_view(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<genehub_proto::HubStatus, ProtocolError> {
    Ok(hub_status(state).await)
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryQuery {
    session_id: String,
    through_round_id: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
    item_id: Option<String>,
    token_budget: Option<u64>,
}

async fn history_components(
    state: &Shared,
    _: &Principal,
    query: HistoryQuery,
) -> Result<Vec<genehub_proto::ComponentInstanceInfo>, ProtocolError> {
    super::session_components(state, &query.session_id)
        .await
        .map_err(protocol_failure)
}

async fn history_inspect(
    state: &Shared,
    _: &Principal,
    query: HistoryQuery,
) -> Result<genehub_proto::SessionInspection, ProtocolError> {
    state
        .sessions
        .inspect(&query.session_id, query.through_round_id.as_deref())
        .await
        .map_err(protocol_failure)
}

async fn history_narrative(
    state: &Shared,
    _: &Principal,
    query: HistoryQuery,
) -> Result<genehub_proto::SessionNarrativePage, ProtocolError> {
    state
        .sessions
        .narrative_page(
            &query.session_id,
            query.through_round_id.as_deref(),
            query.item_id.as_deref(),
            query.cursor.as_deref(),
            query.limit,
        )
        .await
        .map_err(protocol_failure)
}

async fn history_rounds(
    state: &Shared,
    _: &Principal,
    query: HistoryQuery,
) -> Result<genehub_proto::SessionRoundPage, ProtocolError> {
    state
        .sessions
        .round_page(
            &query.session_id,
            query.through_round_id.as_deref(),
            query.cursor.as_deref(),
            query.limit,
        )
        .await
        .map_err(protocol_failure)
}

async fn history_context(
    state: &Shared,
    _: &Principal,
    query: HistoryQuery,
) -> Result<genehub_proto::SessionContext, ProtocolError> {
    state
        .sessions
        .session_context(
            &query.session_id,
            query.through_round_id.as_deref(),
            query.token_budget,
        )
        .await
        .map_err(protocol_failure)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrunksQuery {
    session_id: String,
    refs: Vec<genehub_proto::TrunkLocator>,
}

async fn round_trunks(
    state: &Shared,
    _: &Principal,
    query: TrunksQuery,
) -> Result<Vec<genehub_proto::RoundTrunk>, ProtocolError> {
    state
        .sessions
        .round_trunks(&query.session_id, &query.refs)
        .await
        .map_err(protocol_failure)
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

async fn session_counts(
    state: &Shared,
    _: &Principal,
    query: WorkspaceQuery,
) -> Result<genehub_proto::SessionCounts, ProtocolError> {
    state
        .sessions
        .session_counts(&query.workspace_id)
        .await
        .map_err(protocol_failure)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionQuery {
    pub(crate) session_id: String,
}

async fn session_drafts(
    state: &Shared,
    _: &Principal,
    query: SessionQuery,
) -> Result<Vec<genehub_proto::SessionDraft>, ProtocolError> {
    state
        .sessions
        .drafts(&query.session_id)
        .await
        .map_err(protocol_failure)
}

async fn preview_annotations(
    state: &Shared,
    _: &Principal,
    query: SessionQuery,
) -> Result<genehub_proto::PreviewReviewDraft, ProtocolError> {
    state
        .sessions
        .preview_annotations(&query.session_id)
        .await
        .map_err(protocol_failure)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoundLayerQuery {
    session_id: String,
    round_id: String,
    cursor: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SnapshotQuery {
    session_id: String,
    recent_rounds: Option<u32>,
    before_item_id: Option<String>,
}

async fn session_summary(
    state: &Shared,
    _: &Principal,
    query: SessionQuery,
) -> Result<genehub_proto::SessionSummary, ProtocolError> {
    state
        .sessions
        .metadata_summary(&query.session_id)
        .await
        .map_err(protocol_failure)
}

async fn session_snapshot(
    state: &Shared,
    _: &Principal,
    query: SnapshotQuery,
) -> Result<genehub_proto::SessionSnapshot, ProtocolError> {
    match query.recent_rounds {
        Some(limit) => {
            state
                .sessions
                .history_snapshot(&query.session_id, limit, query.before_item_id.as_deref())
                .await
        }
        None => state.sessions.snapshot(&query.session_id).await,
    }
    .map_err(protocol_failure)
}

async fn round_layer(
    state: &Shared,
    _: &Principal,
    query: RoundLayerQuery,
) -> Result<genehub_proto::RoundLayer, ProtocolError> {
    state
        .sessions
        .round_layer(
            &query.session_id,
            &query.round_id,
            query.cursor.as_deref(),
            query.limit,
        )
        .await
        .map_err(protocol_failure)
}

async fn latest_round(
    state: &Shared,
    _: &Principal,
    query: SessionQuery,
) -> Result<Option<genehub_proto::RoundLayer>, ProtocolError> {
    state
        .sessions
        .observed_latest_round(&query.session_id)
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
            .any(|r| r.limit == 0 || r.limit > 100 || !scopes.insert(r.workspace_id.clone()))
        || requests.iter().map(|r| r.limit as u64).sum::<u64>() > 100
        || (requests.len() > 1 && requests.iter().any(|r| r.workspace_id.is_none()))
    {
        return Err(ProtocolError {
            code: ErrorCode::BadRequest,
            message:
                "page requests must be unique, bounded to 100 rows, and global scope must be alone"
                    .into(),
        });
    }
    use crate::dataplane::sync::{SourceTokens, FOREIGN_CURSOR};
    let tokens = SourceTokens::new(&state.machine);
    let mut pages = Vec::with_capacity(requests.len());
    for mut request in requests {
        let page = async {
            if let Some(raw) = request.cursor.take() {
                request.cursor = Some(tokens.decode(&raw).ok_or_else(|| anyhow::anyhow!(FOREIGN_CURSOR))?);
            }
            state.sessions.page(&request, include_archived).await
        }.await;
        match page {
            Ok(mut page) => {
                page.next_cursor = page.next_cursor.as_deref().map(|cursor| tokens.encode(cursor));
                pages.push(page);
            }
            Err(error) => pages.push(genehub_proto::SessionPageResult {
                workspace_id: request.workspace_id,
                error: Some(format!("{error:#}")),
                ..Default::default()
            }),
        }
    }
    Ok(pages)
}

async fn session_changes(
    state: &Shared,
    _: &Principal,
    SessionChangesQuery {
        workspace_ids,
        since,
        include_archived,
        lean,
        limit,
    }: SessionChangesQuery,
) -> Result<genehub_proto::SessionChangesResult, ProtocolError> {
    let unique: std::collections::HashSet<_> = workspace_ids.iter().collect();
    if !(1..=100).contains(&workspace_ids.len())
        || unique.len() != workspace_ids.len()
        || !(1..=500).contains(&limit)
    {
        return Err(ProtocolError {
            code: ErrorCode::BadRequest,
            message: "session changes need 1..100 distinct projects and a limit of 1..500".into(),
        });
    }
    let tokens = crate::dataplane::sync::SourceTokens::new(&state.machine);
    let resumed = since.as_deref().and_then(|cursor| tokens.decode(cursor));
    let mut changes = state.sessions
        .changes(&workspace_ids, resumed.as_deref(), include_archived, lean, limit)
        .await
        .map_err(protocol_failure)?;
    changes.cursor = tokens.encode(&changes.cursor);
    changes.reset |= since.is_some() && resumed.is_none();
    Ok(changes)
}

async fn access(state: &Shared, _: &Principal, (): ()) -> Result<AccessReport, ProtocolError> {
    Ok(crate::access::report(state).await)
}

async fn file_access(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<FileAccessInfo, ProtocolError> {
    Ok(crate::file_access::info(&*state.config.read().await))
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkspaceQuery {
    workspace_id: String,
}

async fn processes(
    state: &Shared,
    caller: &Principal,
    query: Option<WorkspaceQuery>,
) -> Result<Vec<genehub_proto::BackgroundProcess>, ProtocolError> {
    let workspace = query.as_ref().map(|query| query.workspace_id.as_str());
    let rows = crate::dataplane::service_preview::process_snapshot(state, caller, workspace)
        .await
        .map_err(protocol_failure)?;
    if workspace.is_none() {
        state
            .processes
            .observation
            .published(caller.is_full(), &rows);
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
        .map_err(|error| ProtocolError {
            code: ErrorCode::BadRequest,
            message: format!("{error:#}"),
        });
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentSpaceReceiptQuery {
    workspace_id: String,
    action_id: String,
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

async fn speech_runtime_probe(
    state: &Shared,
    _: &Principal,
    (): (),
) -> Result<genehub_proto::SpeechRuntimeStatus, ProtocolError> {
    Ok(state.probe_speech_runtime().await)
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

async fn caller_authority(
    _state: &Shared,
    caller: &Principal,
    (): (),
) -> Result<CallerAuthority, ProtocolError> {
    Ok(caller.authority())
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

async fn speech_context(
    state: &Shared,
    _caller: &Principal,
    query: SpeechContextQuery,
) -> Result<SpeechContextPack, ProtocolError> {
    crate::speech::compile_context_for_state(
        state,
        &query.workspace_id,
        query.session_id.as_deref(),
        query.draft.as_deref(),
    )
    .await
    .map_err(protocol_failure)
}
