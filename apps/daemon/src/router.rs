//! Registered actions shared by local and forwarded connections.

use std::path::Path;
use std::sync::Arc;

use genehub_proto::{
    AgentInfo, AgentRequestAnswerArgs, AgentRestartArgs, AgentSpaceConfigureArgs,
    AgentSpaceOperation, AgentSpacePlanQuery, AgentSpaceReceiptQuery, ComponentInstanceInfo,
    DeviceClaimArgs, DeviceCredential, DeviceInvite, DeviceRemoteChange, DirectoryMkdirArgs,
    ErrorCode, FileAccessConfigureArgs, FileAccessInfo, FileEdit, FileMutationArgs,
    ForkDestination, ForkSource, ForkTarget, GitCommitArgs, HelloResult, HubStatus,
    PermissionAnswerArgs, PermissionOutcome, PermissionRequest, PermissionRequestKind,
    PreviewFeedbackRequest, PreviewFeedbackResponse, ProbeState, ProcessStopArgs, ProtocolError,
    ProviderOperationArgs, ProviderOperationCommand, ProviderOperationReceipt,
    ProviderSettingsChange, RemoteAccess, SessionAgentTarget, SessionCreateArgs,
    SessionCreationRoute, SessionImportArgs, SessionMetaPatch, SessionQuestionArgs,
    SessionRouteArgs, SessionRuntimeArgs, SessionRuntimeChange, SessionSendArgs, SessionStatus,
    SessionSummary, TransportKind, UpdateComponent, UpdateStatus, WorkspaceInfo,
    WorkspaceLifecycle, WorkspaceLifecycleArgs, WorkspaceQuery, SPEECH_FEATURE_CONTEXT_PREVIEW,
    SPEECH_FEATURE_FEEDBACK, SPEECH_FEATURE_PARTIAL, SPEECH_FEATURE_TRANSCRIBE,
    WEB_PROTOCOL_VERSION,
};

use crate::authz::Principal;

pub(crate) mod views;

pub(crate) type ProtocolResult<T> = Result<T, ProtocolError>;

use crate::session::{manager::CreationContext, store::SESSION_STARTED_LABEL};
use crate::state::Shared;
use crate::{files, git};

use crate::access::request as request_access;

pub(crate) fn wire_error(code: ErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError {
        code,
        message: message.into(),
    }
}

fn rejected<T>(code: ErrorCode, message: impl Into<String>) -> ProtocolResult<T> {
    Err(wire_error(code, message))
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
struct Rejection(ProtocolError);

pub(crate) fn reject<T>(code: ErrorCode, message: impl Into<String>) -> anyhow::Result<T> {
    Err(Rejection(wire_error(code, message)).into())
}

pub(crate) fn protocol_failure(error: anyhow::Error) -> ProtocolError {
    let error = match error.downcast::<Rejection>() {
        Ok(rejection) => return rejection.0,
        Err(error) => error,
    };
    let message = format!("{error:#}");
    use crate::session::manager::{DraftConflict, ProjectTerminated, SessionMissing};
    use ErrorCode::*;

    // Admission errors retain their class even when they wrap a draft conflict.
    const BAD_INPUT: &[&str] = &[
        "invalid session artifact",
        "session artifact chunk",
        "session artifact metadata",
        "session artifact exceeds",
        "artifact upload incomplete",
        "invalid session label",
        "invalid session metadata patch",
    ];
    // First match wins. Specific admission errors precede general wording.
    const FALLBACK: &[(&str, ErrorCode)] = &[
        ("artifact upload conflict", Conflict),
        (
            "creationId already belongs to different parameters",
            Conflict,
        ),
        (
            "messageId already belongs to different content or a different target",
            Conflict,
        ),
        ("messageId collides with an existing chat item", Conflict),
        ("revision 冲突", Conflict),
        ("正在被另一个请求修改", Conflict),
        ("no such artifact upload", NotFound),
        ("artifact upload does not belong", Forbidden),
        ("Asset Preview base URL", BadRequest),
        ("escapes the workspace", Forbidden),
        ("not a member of this workspace", Forbidden),
        ("workspace path is not canonical", Forbidden),
        ("must name its root handle", Forbidden),
        ("already running", Conflict),
        ("no such", NotFound),
        ("does not exist", NotFound),
        ("workspace file", BadRequest),
        ("directed fork requires workspaceId", BadRequest),
        ("workspace folder", BadRequest),
        ("must stay inside the same workspace root", BadRequest),
        (".code-workspace", BadRequest),
        ("not a directory", BadRequest),
        ("是内置的", BadRequest),
        ("只能清空", BadRequest),
        ("this agent offers", BadRequest),
        ("unknown thinking level", BadRequest),
        ("does not", Unsupported),
        ("not supported", Unsupported),
    ];
    let code = if error.is::<SessionMissing>() {
        NotFound
    } else if error.is::<ProjectTerminated>() {
        Conflict
    } else if BAD_INPUT.iter().any(|&fragment| message.contains(fragment)) {
        BadRequest
    } else if error.is::<DraftConflict>() {
        Conflict
    } else {
        FALLBACK
            .iter()
            .find_map(|&(fragment, code)| message.contains(fragment).then_some(code))
            .unwrap_or(Internal)
    };
    tracing::warn!(?code, error = %message, "rpc failed");
    ProtocolError { code, message }
}

fn bad_request(error: anyhow::Error) -> ProtocolError {
    match error.downcast::<Rejection>() {
        Ok(rejection) => rejection.0,
        Err(error) => wire_error(ErrorCode::BadRequest, format!("{error:#}")),
    }
}

async fn preview_feedback(
    state: &Shared,
    caller: &Principal,
    mut request: Box<PreviewFeedbackRequest>,
    peer: Option<&crate::dataplane::endpoint::PeerAccess>,
) -> ProtocolResult<PreviewFeedbackResponse> {
    if let Some(local) = peer
        .filter(|access| {
            caller.is_full()
                && access.workspace_handle.as_deref() == Some(request.workspace_id.as_str())
        })
        .and_then(|access| access.workspace_id.as_ref())
    {
        request.workspace_id = local.clone();
    }
    Box::pin(crate::preview_feedback::handle(
        state, caller, peer, *request,
    ))
    .await
    .map_err(bad_request)
}

pub(crate) fn record_operation<T>(
    state: &Shared,
    operation: &'static str,
    result: &ProtocolResult<T>,
) {
    let code = result.as_ref().err().map(|error| {
        tracing::warn!(operation, code = ?error.code, "RPC operation failed");
        error_code_names(error.code).0
    });
    state.diagnostics.record(
        "rpc",
        operation,
        if code.is_some() { "error" } else { "ok" },
        code,
    );
}

/// Repair an earlier receipt whose source label was a separate write.
async fn repair_session_origin_label(
    state: &Shared,
    caller: &Principal,
    summary: SessionSummary,
) -> SessionSummary {
    if caller.session_controller_id().is_none()
        || summary
            .labels
            .iter()
            .any(|label| label == SESSION_STARTED_LABEL)
    {
        return summary;
    }
    match state
        .sessions
        .update_meta(
            &summary.id,
            SessionMetaPatch {
                add: Some(vec![SESSION_STARTED_LABEL.into()]),
                ..Default::default()
            },
        )
        .await
    {
        Ok(labelled) => labelled,
        Err(error) => {
            tracing::warn!(session = %summary.id, %error, "labelling a session started by a session failed");
            summary
        }
    }
}

async fn fork_session(
    state: &Shared,
    source: ForkSource,
    destination: ForkDestination,
) -> anyhow::Result<SessionSummary> {
    let sessions = &state.sessions;
    let workspaces = &state.workspaces;
    let (workspace_id, target, tags) = match destination {
        ForkDestination::Explicit { target } => {
            let Some(workspace_id) = target
                .as_ref()
                .and_then(|target| target.workspace_id.clone())
            else {
                let ForkSource::Local(local) = source else {
                    anyhow::bail!("directed fork requires workspaceId");
                };
                let (project, cwd) = sessions.fork_source_location(&local.session_id).await?;
                workspaces.execution_cwd(&workspaces.get(&project).await?, Some(&cwd))?;
                return sessions
                    .fork(
                        &local.session_id,
                        &local.turn_id,
                        target,
                        &state.providers().await,
                    )
                    .await;
            };
            (workspace_id, target, None)
        }
        ForkDestination::Tags { workspace_id, tags } => (workspace_id, None, Some(tags)),
    };
    let workspace = workspaces.get(&workspace_id).await?;
    let (transfer, local, inherited) = match source {
        ForkSource::Local(local) => {
            let transfer = sessions
                .fork_export(&local.session_id, &local.turn_id)
                .await?;
            let (source_workspace, cwd) = sessions.fork_source_location(&local.session_id).await?;
            (
                transfer,
                Some(local),
                (source_workspace == workspace_id).then_some(cwd),
            )
        }
        ForkSource::Transfer(transfer) => (*transfer, None, None),
    };
    let cwd = workspaces.execution_cwd(&workspace, inherited.as_deref())?;
    let (target, providers, routing) = match tags {
        None => (
            target.expect("explicit fork target for workspace"),
            state.providers().await,
            None,
        ),
        Some(tags) => {
            use crate::agent_routing::*;
            let routing_tags = validate_selected_tags(tags)?;
            let media_tags = media_tags_for_timeline(&transfer.items);
            let (runtime, providers) =
                resolve_live_route_with_media(state, &routing_tags, &media_tags).await?;
            (
                ForkTarget {
                    workspace_id: inherited.is_none().then(|| workspace_id.clone()),
                    runtime,
                },
                providers,
                Some((routing_tags, media_tags)),
            )
        }
    };
    if let Some(local) = local.as_ref().filter(|_| target.workspace_id.is_none()) {
        return sessions
            .fork_with_routing(
                &local.session_id,
                &local.turn_id,
                Some(target),
                &providers,
                routing,
            )
            .await;
    }
    sessions
        .fork_import_with_routing(
            &workspace_id,
            cwd,
            transfer,
            target,
            &providers,
            local.is_some(),
            routing,
        )
        .await
}

async fn space_children(
    state: &Shared,
    query: WorkspaceQuery,
) -> ProtocolResult<Vec<WorkspaceInfo>> {
    let result = state
        .workspaces
        .schedulable_children(&query.workspace_id)
        .await
        .map_err(bad_request);
    record_operation(state, "agentSpace.children", &result);
    result
}

async fn agent_space_receipt(
    state: &Shared,
    query: AgentSpaceReceiptQuery,
) -> Option<WorkspaceInfo> {
    state
        .config
        .read()
        .await
        .agent_space_receipt(&query.workspace_id, &query.action_id)
        .map(|entry| entry.workspace.clone())
}

async fn checked_space_plan(state: &Shared, query: &AgentSpacePlanQuery) -> anyhow::Result<String> {
    let workspace_id = &query.workspace_id;
    let workspace = state.workspaces.get(workspace_id).await?;
    let revision = state.workspaces.agent_space(workspace_id).await.revision;
    anyhow::ensure!(
        revision == query.expected_revision,
        "revisionConflict: AgentSpace {workspace_id} is at revision {revision}, not {}",
        query.expected_revision
    );
    let root = workspace.root.canonicalize()?;
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for field in [
        workspace_id.as_bytes(),
        root.to_string_lossy().as_bytes(),
        &revision.to_le_bytes(),
    ] {
        hash.update(field);
        hash.update([0]);
    }
    hash.update(serde_json::to_vec(&query.operation)?);
    Ok(format!("sha256:{:x}", hash.finalize()))
}

/// The responsibilities live in one Session.
///
/// Read from the Space's current composition rather than from anything stored
/// on the Session: a Session *is* the instance of its AgentSpace, so mounting
/// a component reaches the conversations already open on it. Nothing here can
/// change composition — that stays an operation on the Space.
async fn session_components(
    state: &Shared,
    session_id: &str,
) -> anyhow::Result<Vec<ComponentInstanceInfo>> {
    let (workspace_id, space_home, session_dir) =
        state.sessions.component_scope(session_id).await?;
    let space = state.workspaces.agent_space(&workspace_id).await;
    let instances =
        crate::session::components::resolve(&space_home, &session_dir, &space.components)?;
    Ok(instances
        .into_iter()
        .map(|instance| ComponentInstanceInfo {
            component_id: instance.component_id,
            role: instance.role,
            space_dir: instance.space_dir.display().to_string(),
            session_dir: instance.session_dir.display().to_string(),
        })
        .collect())
}

fn session_creation_parameters(input: &SessionCreateArgs) -> serde_json::Value {
    // Keep the exact receipt inputs used by earlier durable Sessions.
    match &input.route {
        SessionCreationRoute::Concrete {
            agent_id,
            model_id,
            effort_id,
            fast,
            mode_id,
            runtime_values,
        } => {
            serde_json::json!({"kind":"concrete","cwd":input.cwd,"agentId":agent_id,"modelId":model_id,"effortId":effort_id,"fast":fast,"modeId":mode_id,"runtime":runtime_values,"title":input.title})
        }
        SessionCreationRoute::Tags { tags, media_tags } => {
            serde_json::json!({"kind":"routed","cwd":input.cwd,"tags":tags,"mediaTags":media_tags,"title":input.title})
        }
    }
}

async fn create_session(
    state: &Shared,
    caller: &Principal,
    args: Box<SessionCreateArgs>,
) -> anyhow::Result<SessionSummary> {
    use crate::agent_routing::*;
    let workspace = state.workspaces.get(&args.workspace_id).await?;
    let receipt = if let Some(id) = args.creation_id.as_deref() {
        let parameters = session_creation_parameters(&args);
        if let Some(summary) = state
            .sessions
            .creation_receipt(&args.workspace_id, id, &parameters)
            .await?
        {
            return Ok(repair_session_origin_label(state, caller, summary).await);
        }
        Some((id, parameters))
    } else {
        None
    };
    let start_in = state
        .workspaces
        .create_cwd(&workspace, args.cwd.as_deref())
        .map_err(|error| Rejection(wire_error(ErrorCode::BadRequest, error.to_string())))?;
    let (target, tags) = match args.route {
        SessionCreationRoute::Concrete {
            agent_id,
            model_id,
            effort_id,
            fast,
            mode_id,
            runtime_values,
        } => {
            let target = SessionAgentTarget {
                agent_id,
                model_id,
                effort_id,
                fast,
                mode_id,
                runtime_values: runtime_values.unwrap_or_default(),
            };
            (allowed_target(state, target).await?, None)
        }
        SessionCreationRoute::Tags { tags, media_tags } => {
            let routing_tags = validate_selected_tags(tags)?;
            let media_tags = validate_media_tags(media_tags)?;
            let (route, _) =
                resolve_live_route_with_media(state, &routing_tags, &media_tags).await?;
            (route, Some((routing_tags, media_tags)))
        }
    };
    let summary = state
        .sessions
        .create_durable(
            &args.workspace_id,
            start_in,
            target,
            args.title,
            tags,
            CreationContext {
                receipt: receipt.as_ref().map(|(id, parameters)| (*id, parameters)),
                started_by_session: caller.session_controller_id().is_some(),
            },
        )
        .await?;
    Ok(repair_session_origin_label(state, caller, summary).await)
}

pub(crate) async fn configure_agent_space(
    state: &Shared,
    AgentSpaceConfigureArgs {
        query,
        plan_digest,
        action_id,
    }: AgentSpaceConfigureArgs,
) -> ProtocolResult<WorkspaceInfo> {
    let workspace_id = &query.workspace_id;
    let operation = &query.operation;
    let expected_revision = query.expected_revision;
    use crate::workspace::{AgentSpaceAction, AgentSpaceConflict};
    if plan_digest.is_some() && action_id.is_none() {
        return rejected(
            ErrorCode::BadRequest,
            "an AgentSpace plan requires an action id",
        );
    }
    let action = action_id
        .map(|id| AgentSpaceAction::new(id, expected_revision, operation, plan_digest.as_deref()))
        .transpose()
        .map_err(|error| wire_error(ErrorCode::BadRequest, error.to_string()))?;
    let guard = async {
        if let Some(digest) = plan_digest {
            let expected = checked_space_plan(state, &query)
                .await
                .map_err(|error| AgentSpaceConflict(error.to_string()))?;
            if expected != digest {
                return Err(AgentSpaceConflict(
                    "AgentSpace plan no longer matches this operation".into(),
                )
                .into());
            }
        }
        guard_agent_space_mutation(state, workspace_id, operation)
            .await
            .map_err(|error| AgentSpaceConflict(format!("{error:#}")).into())
    };
    state
        .workspaces
        .configure_agent_space(workspace_id, expected_revision, operation, action, guard)
        .await
        .map_err(|error| {
            let message = error.to_string();
            if error.is::<AgentSpaceConflict>()
                || message.starts_with(&format!("AgentSpace {workspace_id} is at revision "))
            {
                wire_error(ErrorCode::Conflict, message)
            } else {
                bad_request(error)
            }
        })
}

async fn guard_agent_space_mutation(
    state: &Shared,
    workspace_id: &str,
    operation: &AgentSpaceOperation,
) -> anyhow::Result<()> {
    let current = state.workspaces.agent_space(workspace_id).await;
    let proposed = crate::agent_space::apply(&current, operation)?;
    if proposed == current {
        return Ok(());
    }

    use crate::agent_space::COMPONENT_EXECUTOR;
    use AgentSpaceOperation::*;
    let (destructive, requires_detached_children) = match operation {
        SetComponent {
            component_id,
            enabled,
            role,
        } => {
            let stops_or_changes_role = current
                .components
                .iter()
                .find(|component| component.component_id == *component_id)
                .is_some_and(|component| {
                    (component.enabled && !enabled) || component.role != *role
                });
            (
                stops_or_changes_role,
                !enabled && component_id == COMPONENT_EXECUTOR,
            )
        }
        RemoveComponent { component_id } => (true, component_id == COMPONENT_EXECUTOR),
        SetParent { .. } => (true, true),
        SetLifecycle { .. } => (true, false),
    };
    if !destructive {
        return Ok(());
    }

    // A waiting Human question can outlive the component that asked it.
    let active_sessions: Vec<_> = state
        .sessions
        .live_session_refs(&[SessionStatus::Running])
        .await
        .into_iter()
        .filter_map(|session| (session.workspace_id == workspace_id).then_some(session.id))
        .collect();
    anyhow::ensure!(active_sessions.is_empty(), "activeSessionConflict: stop these running Sessions before changing AgentSpace {workspace_id}: {}",
            active_sessions.join(", "));

    if requires_detached_children {
        let config = state.config.read().await;
        let registered: std::collections::HashSet<_> = config
            .registered_workspaces()
            .map(|entry| entry.id.as_str())
            .collect();
        let children = config
            .agent_spaces
            .iter()
            .filter(|space| {
                space.parent_workspace_id.as_deref() == Some(workspace_id)
                    && registered.contains(space.workspace_id.as_str())
            })
            .map(|space| space.workspace_id.as_str())
            .collect::<Vec<_>>();
        anyhow::ensure!(
            children.is_empty(),
            "childSpaceConflict: detach or reparent these direct child AgentSpaces first: {}",
            children.join(", ")
        );
    }
    Ok(())
}

/// An id the registry has never heard of is `notFound`, so a caller can tell
/// a typo from an Agent that refused or failed.
fn agent_error(state: &Shared, agent_id: &str, error: anyhow::Error) -> ProtocolError {
    let (code, message) =
        if state.registry.get(agent_id).is_none() && state.registry.host(agent_id).is_none() {
            (ErrorCode::NotFound, format!("没有名为 {agent_id} 的 Agent"))
        } else {
            (ErrorCode::BadRequest, format!("{error:#}"))
        };
    ProtocolError { code, message }
}

// A restart continues when the client disconnects or its deadline expires.
async fn restart_agent(state: &Shared, args: AgentRestartArgs) -> ProtocolResult<()> {
    let registry = state.registry.clone();
    let AgentRestartArgs { agent_id, reset } = args;
    let id = agent_id.clone();
    tokio::spawn(async move {
        if reset {
            registry.reset(&id).await
        } else {
            registry.reload(&id).await
        }
    })
    .await
    .map_err(|error| wire_error(ErrorCode::Internal, error.to_string()))?
    .map_err(|error| agent_error(state, &agent_id, error))
}

async fn answer_agent_request(
    state: &Shared,
    caller: &Principal,
    args: AgentRequestAnswerArgs,
) -> ProtocolResult<()> {
    if caller.session_controller_id().is_some() {
        return rejected(ErrorCode::Forbidden, "Agent 级请求只能由人回答");
    }
    state
        .registry
        .answer(&args.agent_id, &args.request_id, args.outcome)
        .await
        .map_err(|error| agent_error(state, &args.agent_id, error))
}

/// Every Agent with its routes. Routes depend on the Human-edited tag/cost
/// configuration, so they are attached per call and never cached.
pub(crate) async fn agent_infos(state: &Shared) -> Vec<AgentInfo> {
    let (_, mut agents) = state.registry.list(|| state.providers()).await;
    let preferences = state.agent_preferences().await;
    for agent in &mut agents {
        if matches!(agent.probe, ProbeState::Ready) {
            agent.routes = Some(crate::agent_routing::route_infos(
                &preferences,
                agent,
                &state.registry,
            ));
        }
    }
    agents
}

const PEER_FEATURES_BASE: &[&str] = &[
    "fabric.channels.v1",
    "asset.preview.image.v1",
    "service.preview.v1",
    "session.input.v1",
    "session.create-id.v1",
    "session.prepare.v1",
    "session.file-upload.v1",
    "agent-tag-routing.v1",
    "session.next-agent-target.v1",
    SPEECH_FEATURE_TRANSCRIBE,
    SPEECH_FEATURE_PARTIAL,
    SPEECH_FEATURE_CONTEXT_PREVIEW,
    SPEECH_FEATURE_FEEDBACK,
];
const PEER_FEATURES_INDEPENDENT: &[&str] = &[
    "asset.preview.independent.v1",
    "asset.preview.independent.service.v1",
    "asset.preview.independent.review.v1",
    "asset.preview.independent.storage.v1",
    "preview.share.directories.v1",
];

fn peer_features(state: &Shared) -> Vec<String> {
    let machine_files =
        crate::file_access::machine_files_supported().then_some("asset.preview.machine-file.v1");
    let independent = crate::static_preview::enabled(state).then_some(PEER_FEATURES_INDEPENDENT);
    PEER_FEATURES_BASE
        .iter()
        .copied()
        .chain(machine_files)
        .chain(independent.into_iter().flatten().copied())
        .chain(crate::static_preview::automatic(state).then_some("asset.preview.automatic.v1"))
        .map(str::to_owned)
        .collect()
}

pub(crate) async fn peer_identity(state: &Shared, transport: TransportKind) -> HelloResult {
    HelloResult {
        data_channel_url: remote_status(state)
            .await
            .channels
            .and_then(|lanes| lanes.into_iter().find(|lane| lane.id == 1))
            .map(|lane| lane.url),
        daemon_version: state.version.clone(),
        daemon_instance_id: state.instance_id.clone(),
        web_protocol: WEB_PROTOCOL_VERSION,
        machine_id: state.machine.machine_id.clone(),
        fingerprint: state.machine.fingerprint(),
        transport,
        machine_name: crate::link::default_display_name(),
        rtc_supported: crate::dataplane::rtc::SUPPORTED,
        features: Some(peer_features(state)),
        isolation: Some(crate::isolation::report()),
    }
}

async fn ask_session_question(
    state: &Shared,
    caller: &Principal,
    args: SessionQuestionArgs,
) -> ProtocolResult<()> {
    let SessionQuestionArgs {
        session_id,
        request_id,
        title,
        questions,
    } = args;
    require_own_session(caller, &session_id, "会话里的 Agent 只能为自己的会话提问")?;
    let request = PermissionRequest {
        id: request_id,
        title,
        kind: PermissionRequestKind::Question,
        detail: None,
        tool_call_id: None,
        options: vec![],
        questions: Some(questions),
    };
    let state = state.clone();
    finish_durable_request("提问操作意外中止", protocol_failure, async move {
        state
            .sessions
            .request_conversation_question(&session_id, request)
            .await
    })
    .await
}

/// The durable operation and its cleanup outlive the initiating connection.
async fn finish_durable_request<T: Send + 'static>(
    interrupted: &'static str,
    failure: impl FnOnce(anyhow::Error) -> ProtocolError,
    request: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> ProtocolResult<T> {
    tokio::spawn(request)
        .await
        .map_err(|_| wire_error(ErrorCode::Internal, interrupted))?
        .map_err(failure)
}

async fn answer_session_permission(
    state: &Shared,
    caller: &Principal,
    args: PermissionAnswerArgs,
) -> anyhow::Result<()> {
    use PermissionRequestKind::*;
    let PermissionAnswerArgs {
        session_id,
        request_id,
        outcome,
    } = args;
    let kind = state
        .sessions
        .pending_permission_kind(&session_id, &request_id)
        .await?;
    let agent = caller.session_controller_id();
    let denied = match kind {
        Some(ProviderConfiguration) if agent.is_some() || !matches!(outcome, PermissionOutcome::Canceled) =>
            Some("provider 配置须由 Human 通过专用提交入口确认；普通会话答案不能保存密钥或授予配置权限"),
        Some(Permission) if agent.is_some() => Some("Agent/CLI 不能替用户批准工具权限"),
        Some(PlanApproval | Question)
            if agent.is_some() && (kind == Some(PlanApproval) || agent == Some(session_id.as_str())) =>
            Some("Agent/CLI 不能替用户回答问题或确认计划"),
        _ => None,
    };
    if let Some(message) = denied {
        return reject(ErrorCode::Forbidden, message);
    }
    let providers = state.providers().await;
    state
        .sessions
        .respond_permission(&session_id, &request_id, outcome, &providers)
        .await
}

async fn send_session_input(
    state: &Shared,
    caller: &Principal,
    mut args: Box<SessionSendArgs>,
) -> anyhow::Result<()> {
    let sessions = &state.sessions;
    if args.text.trim().is_empty() && args.attachments.is_empty() {
        return reject(ErrorCode::BadRequest, "there is nothing to send");
    }
    if matches!(sessions.metadata_summary(&args.session_id, None).await, Ok(summary) if summary.history_only == Some(true))
    {
        return reject(
            ErrorCode::BadRequest,
            "this is retired execution history; fork to continue",
        );
    }
    // Resolve and size the session’s own uploads before logging the message.
    sessions
        .validate_user_attachments(&args.session_id, &mut args.attachments)
        .await?;
    let system = args
        .origin
        .as_ref()
        .is_some_and(|origin| origin.session_id == "system");
    // System notices are durable, independent of task runs.
    let invalid = match (system, &args.message_id, &args.task_run_id) {
        (true, None, _) => Some("a system notice requires a stable messageId"),
        (true, _, Some(_)) => Some("a system notice cannot carry a taskRunId"),
        (false, None, Some(_)) => Some("taskRunId requires a stable messageId"),
        _ => None,
    };
    if let Some(message) = invalid {
        return reject(ErrorCode::BadRequest, message);
    }
    // A verified Session controller supplies its own origin.
    let origin = system
        .then_some("system")
        .or(caller.session_controller_id())
        .map(|session_id| state.input_origin(session_id))
        .or(args.origin);
    if let Some(message_id) = args.message_id {
        // The inbox commits an identical retry once and routes attachments
        // when the queue can deliver, independently of the running Agent.
        let source = match (system, &origin) {
            (true, _) => "system",
            (false, Some(_)) => "agent",
            _ => "user",
        };
        return sessions
            .accept_input(
                &args.session_id,
                message_id,
                args.text,
                args.attachments,
                args.task_run_id,
                args.continues_round,
                source,
                origin,
            )
            .await;
    }
    let media_tags = crate::agent_routing::media_tags_for_mimes(
        args.attachments
            .iter()
            .map(|attachment| attachment.mime.as_str()),
    );
    crate::agent_routing::route_session(state, &args.session_id, None, media_tags).await?;
    let providers = state.providers().await;
    sessions
        .send(
            &args.session_id,
            args.text,
            args.attachments,
            &providers,
            args.continues_round,
            None,
            origin,
        )
        .await
        .map(|_| ())
}

async fn edit_workspace_files(state: &Shared, args: FileMutationArgs) -> anyhow::Result<()> {
    let FileMutationArgs { workspace_id, edit } = args;
    use FileEdit::*;
    let resolve = async |path: &str| state.workspaces.resolve(&workspace_id, path).await;
    let result: anyhow::Result<()> = async {
        match edit {
            Folder { path } => {
                let target = resolve(&path).await?;
                files::mkdir(&target.root, &target.absolute)?;
            }
            Transfer {
                from,
                to,
                move_source,
            } => {
                let source = resolve(&from).await?;
                let destination = resolve(&to).await?;
                anyhow::ensure!(
                    source.root_handle == destination.root_handle,
                    "transfer must stay inside the same workspace root"
                );
                files::transfer_path(
                    &source.root,
                    &source.absolute,
                    &destination.absolute,
                    move_source.unwrap_or(false),
                )?;
            }
            Remove { paths } => {
                for path in &paths {
                    let target = resolve(path).await?;
                    files::delete_path(&target.root, &target.absolute)?;
                }
            }
        }
        Ok(())
    }
    .await;
    // Deletion or a failed transfer can have changed part of the tree.
    state.workspaces.views.files_changed(&workspace_id);
    result
}

async fn commit_workspace(state: &Shared, args: GitCommitArgs) -> anyhow::Result<String> {
    let workspace = state.workspaces.get(&args.workspace_id).await?;
    let commit = git::commit(&workspace.root, &args.message, &args.paths).await?;
    state.workspaces.views.files_changed(&args.workspace_id);
    Ok(commit)
}

async fn configure_file_access(
    state: &Shared,
    args: FileAccessConfigureArgs,
) -> ProtocolResult<FileAccessInfo> {
    crate::file_access::configure(state, &args.expected_revision, args.additional_directories)
        .await
        .map_err(|error| {
            let message = error.to_string();
            let code = if message.contains("revision conflict") {
                ErrorCode::Conflict
            } else {
                ErrorCode::BadRequest
            };
            wire_error(code, message)
        })
}

async fn configure_session_runtime(
    state: &Shared,
    args: SessionRuntimeArgs,
) -> anyhow::Result<SessionSummary> {
    let SessionRuntimeArgs { session_id, change } = args;
    if let SessionRuntimeChange::Model { model_id } = &change {
        let summary = state.sessions.metadata_summary(&session_id, None).await?;
        let owner =
            crate::agent_routing::agent_offering_model(state, model_id, &summary.agent_id).await;
        if let Some(agent_id) = owner.filter(|owner| owner != &summary.agent_id) {
            let target = crate::agent_routing::target_with_model(agent_id, Some(model_id.clone()));
            return switch_agent(state, &session_id, target, None).await;
        }
        crate::agent_routing::ensure_concrete_route_allowed(
            state,
            &summary.agent_id,
            Some(model_id.clone()),
        )
        .await?;
    }
    state
        .sessions
        .configure_runtime(&session_id, change, &state.providers().await)
        .await
}

async fn allowed_target(
    state: &Shared,
    mut target: SessionAgentTarget,
) -> anyhow::Result<SessionAgentTarget> {
    use crate::agent_routing::ensure_concrete_route_allowed;
    target.model_id =
        ensure_concrete_route_allowed(state, &target.agent_id, target.model_id).await?;
    Ok(target)
}

async fn switch_agent(
    state: &Shared,
    session_id: &str,
    target: SessionAgentTarget,
    next_turn: Option<bool>,
) -> anyhow::Result<SessionSummary> {
    let target = allowed_target(state, target).await?;
    if next_turn == Some(true) {
        return state
            .sessions
            .schedule_agent_target(session_id, target)
            .await;
    }
    state
        .sessions
        .switch_agent(session_id, target, &state.providers().await)
        .await
}

async fn route_session(state: &Shared, args: SessionRouteArgs) -> anyhow::Result<SessionSummary> {
    let tags = crate::agent_routing::validate_selected_tags(args.tags)?;
    let media_tags = crate::agent_routing::validate_media_tags(args.media_tags)?;
    crate::agent_routing::route_session(state, &args.session_id, Some(tags), media_tags).await
}

use crate::client_debug::debug_client;

async fn import_session(state: &Shared, args: SessionImportArgs) -> anyhow::Result<SessionSummary> {
    let workspace = state.workspaces.get(&args.workspace_id).await?;
    state
        .sessions
        .import(&args.workspace_id, workspace.root, &args.candidate_id)
        .await
}

async fn workspace_lifecycle(
    state: &Shared,
    caller: &Principal,
    WorkspaceLifecycleArgs {
        workspace_id,
        operation,
        stop,
    }: WorkspaceLifecycleArgs,
) -> anyhow::Result<Vec<String>> {
    use WorkspaceLifecycle::*;
    let workspace_error = |error| Rejection(bad_request(error));
    let planned = match operation {
        Remove => state.workspaces.removal_plan(&workspace_id).await,
        Terminate | Resume => {
            state
                .workspaces
                .set_terminated(&workspace_id, operation == Terminate)
                .await
        }
    }
    .map_err(workspace_error)?;
    let stop = operation == Terminate || operation == Remove && stop == Some(true);
    if stop {
        state.hooks.stop(&planned);
        state
            .sessions
            .stop_workspaces(&planned)
            .await
            .map_err(|error| {
                let message = if operation == Terminate {
                    format!("项目已终止，但有会话未能完全停下（{error:#}）；可再次终止以重试。")
                } else {
                    format!("有会话未能停下（{error:#}），暂未移除；请稍后重试移除。")
                };
                Rejection(wire_error(ErrorCode::Conflict, message))
            })?;
    }
    tracing::info!(workspace = %workspace_id, ?caller, ?operation, members = planned.len(), stop, "workspace.lifecycle");
    if operation != Remove {
        return Ok(planned);
    }
    if state
        .sessions
        .has_blocking_workspace_sessions(&planned)
        .await?
    {
        let message = if stop {
            "项目里仍有会话在运行或等待交互（可能由另一个版本的 GeneHub 打开着），暂未移除；请在那边处理后再重试移除。"
        } else {
            "项目或成员仍有运行中、等待交互的会话，请先处理后再移除。"
        };
        return reject(ErrorCode::Conflict, message);
    }
    let removed = state
        .workspaces
        .remove_planned(&workspace_id, &planned)
        .await
        .map_err(workspace_error)?;
    if stop {
        state.hooks.stop(&planned);
    }
    Ok(removed)
}

async fn create_directory(
    DirectoryMkdirArgs { parent, name }: DirectoryMkdirArgs,
) -> ProtocolResult<()> {
    crate::workspace::mkdir_directory(Path::new(&parent), &name).map_err(protocol_failure)?;
    tracing::info!(%parent, %name, "directory.mkdir");
    Ok(())
}

fn ready_hub(state: &Shared) -> ProtocolResult<&crate::link::SharedLink> {
    state
        .link
        .get()
        .ok_or_else(|| wire_error(ErrorCode::Internal, "the daemon is still starting up"))
}

fn enrollment_error(error: anyhow::Error) -> ProtocolError {
    let message = format!("{error:#}");
    let code = if message.contains("already paired") {
        ErrorCode::Conflict
    } else {
        ErrorCode::Internal
    };
    ProtocolError { code, message }
}

async fn unpair_hub(state: &Shared) -> ProtocolResult<HubStatus> {
    if let Some(link) = state.link.get() {
        link.unpair().await.map_err(protocol_failure)?;
    }
    Ok(HubStatus::Unpaired)
}

async fn stop_process(
    state: &Shared,
    caller: &Principal,
    ProcessStopArgs { session_id, pid }: ProcessStopArgs,
) -> anyhow::Result<()> {
    let session_id = match (session_id, pid) {
        (Some(session_id), _) => session_id,
        (None, Some(pid)) => {
            crate::dataplane::service_preview::process_snapshot(state, caller, None)
                .await?
                .into_iter()
                .find(|row| row.pid == pid)
                .map(|row| row.session_id)
                .ok_or_else(|| {
                    Rejection(wire_error(
                        ErrorCode::NotFound,
                        format!("no process {pid} is running for any session on this machine"),
                    ))
                })?
        }
        (None, None) => {
            return reject(
                ErrorCode::BadRequest,
                "provide a process id or an exact session id",
            )
        }
    };
    let Some(pid) = pid else {
        state.processes.stop_all(&session_id).await;
        return Ok(());
    };
    match state.processes.stop(&session_id, pid).await {
        crate::processes::Stopped::Yes => Ok(()),
        crate::processes::Stopped::NotThisSession => reject(
            ErrorCode::NotFound,
            format!("no process {pid} belongs to {session_id}"),
        ),
        crate::processes::Stopped::Unknown => reject(
            ErrorCode::Internal,
            "this machine could not be asked what is running",
        ),
    }
}

/// Only operations useful during support triage enter the automatic record.
/// Payload values are deliberately ignored; names are compile-time constants.
async fn provider_operation(
    state: &Shared,
    caller: &Principal,
    ProviderOperationArgs {
        session_id,
        operation,
    }: ProviderOperationArgs,
) -> ProtocolResult<ProviderOperationReceipt> {
    if caller.session_controller_id().is_some()
        && matches!(operation, ProviderOperationCommand::Submit { .. })
    {
        return provider_requires_human();
    }
    require_own_session(caller, &session_id, PROVIDER_SESSION_DENIED)?;
    // Preparing a card stops the initiating execution, so persistence is independent of the CLI call.
    let state = state.clone();
    finish_durable_request(
        "配置请求处理意外中止；请读取原操作回执",
        provider_operation_failure,
        async move { crate::provider_control::execute(&state, &session_id, operation).await },
    )
    .await
}

const PROVIDER_SESSION_DENIED: &str = "provider operation belongs to another Session";

fn require_own_session(caller: &Principal, session_id: &str, message: &str) -> ProtocolResult<()> {
    caller
        .session_controller_id()
        .filter(|id| *id != session_id)
        .map_or(Ok(()), |_| rejected(ErrorCode::Forbidden, message))
}

fn provider_operation_failure(error: anyhow::Error) -> ProtocolError {
    if error.is::<crate::session::manager::SessionMissing>() {
        return protocol_failure(error);
    }
    let root = error.root_cause();
    if root.is::<std::io::Error>() || root.is::<serde_json::Error>() {
        return wire_error(
            ErrorCode::Internal,
            "配置操作存储不可用；请检查原操作回执后重试，不会盲目重复保存",
        );
    }
    wire_error(ErrorCode::BadRequest, error.to_string())
}

fn provider_requires_human<T>() -> ProtocolResult<T> {
    rejected(
        ErrorCode::Forbidden,
        "provider 配置须由 Human 确认；请用 provider configure 创建配置卡片",
    )
}

async fn settings_provider(
    state: &Shared,
    caller: &Principal,
    change: ProviderSettingsChange,
) -> ProtocolResult<()> {
    if caller.session_controller_id().is_some() {
        return provider_requires_human();
    }
    state
        .change_provider(change)
        .await
        .map_err(protocol_failure)
}

async fn check_update(state: &Shared, component: UpdateComponent) -> ProtocolResult<UpdateStatus> {
    match component {
        UpdateComponent::Daemon => crate::host_update::check()
            .map_err(|message| wire_error(ErrorCode::Unsupported, message)),
        UpdateComponent::App => {
            let manifest_url = state.config.read().await.update_manifest_url.clone();
            Ok(crate::updates::check(&manifest_url, &crate::version::app_version()).await)
        }
    }
}

async fn apply_update(state: &Shared) -> ProtocolResult<()> {
    crate::host_update::apply("web")
        .map_err(|message| wire_error(ErrorCode::Unsupported, message))?;
    state.reload.notify_waiters();
    Ok(())
}

async fn device_invite(
    state: &Shared,
    scope: Option<serde_json::Value>,
) -> ProtocolResult<DeviceInvite> {
    if scope.is_some() {
        return rejected(
            ErrorCode::BadRequest,
            "restricted invitations are no longer supported; \
             pair for full machine access or use a preview share",
        );
    }
    let mut invite = state.devices.invite();
    invite.rendezvous_url = remote_status(state).await.rendezvous_url;
    Ok(invite)
}

async fn device_claim(_: DeviceClaimArgs) -> ProtocolResult<DeviceCredential> {
    rejected(
        ErrorCode::Unauthorized,
        "配对邀请只能在对应的加密引导连接中兑换",
    )
}

async fn device_remote(state: &Shared, change: DeviceRemoteChange) -> ProtocolResult<()> {
    use DeviceRemoteChange::*;
    let remote = state.remote.get();
    match change {
        Attach {
            relay_url,
            join_token,
            channel_count,
        } => remote
            .ok_or_else(|| wire_error(ErrorCode::Internal, "the daemon is still starting up"))?
            .set_channels(&relay_url, join_token, channel_count.unwrap_or(1))
            .await
            .map_err(bad_request),
        Detach => match remote {
            Some(remote) => remote.clear().await.map_err(protocol_failure),
            None => Ok(()),
        },
    }
}

/// The wire code for diagnostics and the published prefix for CLI error text.
pub(crate) fn error_code_names(code: ErrorCode) -> (&'static str, &'static str) {
    let (_, wire, cli) = error_response(code);
    (wire, cli)
}

pub(crate) fn error_response(code: ErrorCode) -> (u16, &'static str, &'static str) {
    match code {
        ErrorCode::BadRequest => (400, "badRequest", "bad_request"),
        ErrorCode::Unauthorized => (401, "unauthorized", "unauthorized"),
        ErrorCode::NotFound => (404, "notFound", "not_found"),
        ErrorCode::Conflict => (409, "conflict", "conflict"),
        ErrorCode::Unsupported => (422, "unsupported", "unsupported"),
        ErrorCode::Forbidden => (403, "forbidden", "forbidden"),
        ErrorCode::Internal => (500, "internal", "internal"),
        ErrorCode::WebProtocol => (426, "webProtocol", "protocol_mismatch"),
    }
}

pub(crate) async fn hub_status(state: &Shared) -> HubStatus {
    match state.link.get() {
        Some(link) => link.status().await,
        None => HubStatus::Unpaired,
    }
}

async fn remote_status(state: &Shared) -> RemoteAccess {
    match state.remote.get() {
        Some(remote) => remote.status().await,
        None => RemoteAccess {
            relay_url: None,
            rendezvous_url: None,
            channels: None,
            online: false,
        },
    }
}

pub fn transport_for(remote: Option<std::net::IpAddr>) -> TransportKind {
    match remote {
        Some(ip) if ip.is_loopback() => TransportKind::Loopback,
        Some(_) => TransportKind::Lan,
        None => TransportKind::Forwarded,
    }
}

pub type SharedState = Arc<crate::state::AppState>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn loopback_and_lan_addresses_are_distinguished() {
        assert_eq!(
            transport_for(Some(IpAddr::V4(Ipv4Addr::LOCALHOST))),
            TransportKind::Loopback
        );
        assert_eq!(
            transport_for(Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)))),
            TransportKind::Lan
        );
        assert_eq!(transport_for(None), TransportKind::Forwarded);
    }

    #[test]
    fn workspace_escapes_are_reported_as_forbidden_not_internal() {
        for message in [
            "path escapes the workspace",
            "root handle is not a member of this workspace",
            "a workspace resource path must name its root handle",
        ] {
            let handled = protocol_failure(anyhow::anyhow!(message));
            assert_eq!(handled.code, ErrorCode::Forbidden);
        }
    }

    #[test]
    fn a_missing_entity_is_reported_as_not_found() {
        let handled = protocol_failure(anyhow::anyhow!("no such session: s1"));
        assert_eq!(handled.code, ErrorCode::NotFound);
    }

    #[test]
    fn a_missing_session_classifies_by_type_not_by_wording() {
        let handled =
            protocol_failure(crate::session::manager::SessionMissing("s1".to_string()).into());
        assert_eq!(handled.code, ErrorCode::NotFound);
        assert_eq!(handled.message, "会话不存在：s1");
    }

    #[test]
    fn input_failures_keep_their_client_visible_class() {
        for (message, expected) in [
            ("invalid session artifact file name", ErrorCode::BadRequest),
            ("creationId already belongs to different parameters", ErrorCode::Conflict),
            ("messageId already belongs to different content or a different target", ErrorCode::Conflict),
            ("messageId collides with an existing chat item", ErrorCode::Conflict),
            (
                "artifact upload conflict: wrong offset",
                ErrorCode::Conflict,
            ),
            ("no such artifact upload: u_1", ErrorCode::NotFound),
            ("workspace path is not canonical: file does not exist", ErrorCode::Forbidden),
            ("workspace file does not exist", ErrorCode::NotFound),
            (
                "artifact upload does not belong to this session",
                ErrorCode::Forbidden,
            ),
            (
                "'not-a-model-this-cli-has' is not a model this agent offers (default, opus, sonnet, haiku)",
                ErrorCode::BadRequest,
            ),
        ] {
            let handled = protocol_failure(anyhow::anyhow!(message));
            assert_eq!(handled.code, expected, "{message}");
        }
        let error = anyhow::Error::new(crate::session::manager::DraftConflict);
        assert_eq!(
            protocol_failure(error.context("invalid session label")).code,
            ErrorCode::BadRequest
        );
        let error = anyhow::Error::new(crate::session::manager::DraftConflict);
        assert_eq!(
            protocol_failure(error.context("the draft does not exist")).code,
            ErrorCode::Conflict
        );
    }

    #[test]
    fn native_update_entry_points_fail_closed() {
        let check = crate::host_update::check().expect_err("native check must refuse");
        assert!(check.contains("手动下载"), "{check}");
        assert!(check.contains("SHA256SUMS"), "{check}");
        let apply = crate::host_update::apply("web").expect_err("native apply must refuse");
        assert!(apply.contains("手动下载"), "{apply}");
    }
}
