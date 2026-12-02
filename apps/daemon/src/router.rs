//! Registered actions and product error mapping.
//!
//! Kept free of transport concerns so the same routing serves loopback and
//! forwarded connections without duplication. Legacy LAN is rejected at bind.

use std::path::Path;
use std::sync::Arc;

use genehub_proto::{ErrorCode, ProtocolError, SessionAgentTarget, TransportKind};

pub(crate) mod views;

use crate::session::{manager::CreationContext, store::SESSION_STARTED_LABEL};
use crate::state::Shared;
use crate::{files, git};

use crate::access::request as request_access;

fn rejected<T>(code: ErrorCode, message: impl Into<String>) -> Result<T, ProtocolError> {
    Err(ProtocolError {
        code,
        message: message.into(),
    })
}

pub(crate) fn protocol_failure(error: anyhow::Error) -> ProtocolError {
    let message = format!("{error:#}");
    // Typed errors classify by type so a user-facing message (any language)
    // can change without breaking the wire code; string matching below is the
    // fallback for errors that cross module boundaries as plain anyhow text.
    use crate::session::manager::{DraftConflict, ProjectTerminated, SessionMissing};
    use ErrorCode::*;

    const BAD_INPUT: &[&str] = &[
        "invalid session artifact",
        "session artifact chunk",
        "session artifact metadata",
        "session artifact exceeds",
        "artifact upload incomplete",
        "invalid session label",
    ];
    // First match wins. Specific admission errors precede general wording.
    const FALLBACK: &[(&str, ErrorCode)] = &[
        ("artifact upload conflict", Conflict),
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
    // Default filter is info; warn keeps the sentence the client already saw in
    // daemon.log so a feedback pull of log.tail can explain the same failure.
    tracing::warn!(?code, error = %message, "rpc failed");
    ProtocolError { code, message }
}

fn bad_request(error: anyhow::Error) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::BadRequest,
        message: format!("{error:#}"),
    }
}

async fn preview_feedback(
    state: &Shared,
    caller: &crate::authz::Principal,
    mut request: Box<genehub_proto::PreviewFeedbackRequest>,
    peer: Option<&crate::dataplane::endpoint::PeerAccess>,
) -> Result<genehub_proto::PreviewFeedbackResponse, ProtocolError> {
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
    result: &Result<T, ProtocolError>,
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
    caller: &crate::authz::Principal,
    summary: genehub_proto::SessionSummary,
) -> genehub_proto::SessionSummary {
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
            genehub_proto::SessionMetaPatch {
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
    source: genehub_proto::ForkSource,
    destination: genehub_proto::ForkDestination,
) -> anyhow::Result<genehub_proto::SessionSummary> {
    use genehub_proto::{ForkDestination, ForkSource, ForkTarget};
    let (workspace_id, target, tags) = match destination {
        ForkDestination::Explicit { target } => {
            let workspace_id = target
                .as_ref()
                .and_then(|target| target.workspace_id.clone());
            let Some(workspace_id) = workspace_id else {
                let ForkSource::Local(local) = source else {
                    anyhow::bail!("directed fork requires workspaceId");
                };
                let (workspace_id, cwd) = state
                    .sessions
                    .fork_source_location(&local.session_id)
                    .await?;
                let workspace = state.workspaces.get(&workspace_id).await?;
                state.workspaces.execution_cwd(&workspace, Some(&cwd))?;
                let providers = state.providers().await;
                return state
                    .sessions
                    .fork(&local.session_id, &local.turn_id, target, &providers)
                    .await;
            };
            (workspace_id, target, None)
        }
        ForkDestination::Tags { workspace_id, tags } => (workspace_id, None, Some(tags)),
    };
    let workspace = state.workspaces.get(&workspace_id).await?;
    let (transfer, local) = match source {
        ForkSource::Local(ref local) => (
            state
                .sessions
                .fork_export(&local.session_id, &local.turn_id)
                .await?,
            Some(local),
        ),
        ForkSource::Transfer(transfer) => (*transfer, None),
    };
    let inherited = if let Some(local) = local {
        let (source_workspace, cwd) = state
            .sessions
            .fork_source_location(&local.session_id)
            .await?;
        (source_workspace == workspace_id).then_some(cwd)
    } else {
        None
    };
    let cwd = state
        .workspaces
        .execution_cwd(&workspace, inherited.as_deref())?;
    let (target, providers, routing) = if let Some(tags) = tags {
        use crate::agent_routing::*;
        let routing_tags = validate_selected_tags(tags)?;
        let media_tags = media_tags_for_timeline(&transfer.items);
        let required = normalize_tags(routing_tags.iter().chain(media_tags.iter()).cloned());
        let (route, providers) = resolve_live_route(state, &required).await?;
        let mut target = ForkTarget {
            workspace_id: Some(workspace_id.clone()),
            runtime: route,
        };
        let routing = Some((routing_tags, media_tags));
        if let Some(local) = local.filter(|_| inherited.is_some()) {
            target.workspace_id = None;
            return state
                .sessions
                .fork_with_routing(
                    &local.session_id,
                    &local.turn_id,
                    Some(target),
                    &providers,
                    routing,
                )
                .await;
        }
        (target, providers, routing)
    } else {
        (
            target.expect("explicit fork target for workspace"),
            state.providers().await,
            None,
        )
    };
    state
        .sessions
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

async fn checked_space_plan(
    state: &Shared,
    query: &genehub_proto::AgentSpacePlanQuery,
) -> anyhow::Result<String> {
    let workspace_id = &query.workspace_id;
    let workspace = state.workspaces.get(workspace_id).await?;
    let revision = state.workspaces.agent_space(workspace_id).await?.revision;
    if revision != query.expected_revision {
        anyhow::bail!(
            "revisionConflict: AgentSpace {workspace_id} is at revision {revision}, not {}",
            query.expected_revision
        );
    }
    let root = workspace.root.canonicalize()?;
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(workspace_id.as_bytes());
    hash.update([0]);
    hash.update(root.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(revision.to_le_bytes());
    hash.update([0]);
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
) -> anyhow::Result<Vec<genehub_proto::ComponentInstanceInfo>> {
    let (workspace_id, space_home, session_dir) =
        state.sessions.component_scope(session_id).await?;
    let space = state.workspaces.agent_space(&workspace_id).await?;
    let instances =
        crate::session::components::resolve(&space_home, &session_dir, &space.components)?;
    Ok(instances
        .into_iter()
        .map(|instance| genehub_proto::ComponentInstanceInfo {
            component_id: instance.component_id,
            role: instance.role,
            space_dir: instance.space_dir.display().to_string(),
            session_dir: instance.session_dir.display().to_string(),
        })
        .collect())
}

fn session_creation_parameters(input: &genehub_proto::SessionCreateArgs) -> serde_json::Value {
    use genehub_proto::SessionCreationRoute;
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
    caller: &crate::authz::Principal,
    args: Box<genehub_proto::SessionCreateArgs>,
) -> Result<genehub_proto::SessionSummary, ProtocolError> {
    use crate::agent_routing::*;
    use genehub_proto::SessionCreationRoute;
    let parameters = session_creation_parameters(&args);
    let genehub_proto::SessionCreateArgs {
        creation_id,
        workspace_id,
        route,
        title,
        cwd,
    } = *args;
    let workspace = state
        .workspaces
        .get(&workspace_id)
        .await
        .map_err(protocol_failure)?;
    if let Some(operation) = creation_id.as_deref() {
        if let Some(summary) = state
            .sessions
            .creation_receipt(&workspace_id, operation, &parameters)
            .await
            .map_err(protocol_failure)?
        {
            return Ok(repair_session_origin_label(state, caller, summary).await);
        }
    }
    let start_in = state
        .workspaces
        .create_cwd(&workspace, cwd.as_deref())
        .map_err(|error| ProtocolError {
            code: ErrorCode::BadRequest,
            message: error.to_string(),
        })?;
    let (target, tags) = match route {
        SessionCreationRoute::Concrete {
            agent_id,
            model_id,
            effort_id,
            fast,
            mode_id,
            runtime_values,
        } => {
            let model_id = ensure_concrete_route_allowed(state, &agent_id, model_id)
                .await
                .map_err(protocol_failure)?;
            (
                SessionAgentTarget {
                    agent_id,
                    model_id,
                    effort_id,
                    fast,
                    mode_id,
                    runtime_values: runtime_values.unwrap_or_default(),
                },
                None,
            )
        }
        SessionCreationRoute::Tags { tags, media_tags } => {
            let routing_tags = validate_selected_tags(tags).map_err(protocol_failure)?;
            let media_tags = validate_media_tags(media_tags).map_err(protocol_failure)?;
            let required = normalize_tags(routing_tags.iter().chain(media_tags.iter()).cloned());
            let (route, _) = resolve_live_route(state, &required)
                .await
                .map_err(protocol_failure)?;
            (route, Some((routing_tags, media_tags)))
        }
    };
    let summary = state
        .sessions
        .create_durable(
            &workspace_id,
            start_in,
            target,
            title,
            tags,
            CreationContext {
                receipt: creation_id.as_deref().map(|id| (id, &parameters)),
                started_by_session: caller.session_controller_id().is_some(),
            },
        )
        .await
        .map_err(protocol_failure)?;
    Ok(repair_session_origin_label(state, caller, summary).await)
}

pub(crate) async fn configure_agent_space(
    state: &Shared,
    _: &crate::authz::Principal,
    genehub_proto::AgentSpaceConfigureArgs {
        query,
        plan_digest,
        action_id,
    }: genehub_proto::AgentSpaceConfigureArgs,
) -> Result<genehub_proto::WorkspaceInfo, ProtocolError> {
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
    let action = match action_id
        .map(|id| AgentSpaceAction::new(id, expected_revision, operation, plan_digest.as_deref()))
        .transpose()
    {
        Ok(action) => action,
        Err(error) => return rejected(ErrorCode::BadRequest, error.to_string()),
    };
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
    match state
        .workspaces
        .configure_agent_space(workspace_id, expected_revision, operation, action, guard)
        .await
    {
        Ok(workspace) => Ok(workspace),
        Err(error) if error.is::<AgentSpaceConflict>() => {
            rejected(ErrorCode::Conflict, error.to_string())
        }
        Err(error) => rejected(ErrorCode::BadRequest, format!("{error:#}")),
    }
}

async fn guard_agent_space_mutation(
    state: &Shared,
    workspace_id: &str,
    operation: &genehub_proto::AgentSpaceOperation,
) -> anyhow::Result<()> {
    let current = state.workspaces.agent_space(workspace_id).await?;
    let proposed = crate::agent_space::apply(&current, operation)?;
    if proposed == current {
        return Ok(());
    }

    let destructive = match operation {
        genehub_proto::AgentSpaceOperation::SetComponent {
            component_id,
            enabled,
            role,
        } => current
            .components
            .iter()
            .find(|component| component.component_id == *component_id)
            .is_some_and(|component| {
                (component.enabled && !enabled) || component.role.as_deref() != role.as_deref()
            }),
        genehub_proto::AgentSpaceOperation::RemoveComponent { .. }
        | genehub_proto::AgentSpaceOperation::SetParent { .. }
        | genehub_proto::AgentSpaceOperation::SetLifecycle { .. } => true,
    };
    if !destructive {
        return Ok(());
    }

    // A waiting Human question can outlive the component that asked it.
    let active_sessions: Vec<_> = state
        .sessions
        .live_session_refs(&[genehub_proto::SessionStatus::Running])
        .await
        .into_iter()
        .filter_map(|session| (session.workspace_id == workspace_id).then_some(session.id))
        .collect();
    if !active_sessions.is_empty() {
        anyhow::bail!(
            "activeSessionConflict: stop these running Sessions before changing AgentSpace {workspace_id}: {}",
            active_sessions.join(", ")
        );
    }

    let removes_executor = matches!(operation,
        genehub_proto::AgentSpaceOperation::RemoveComponent { component_id }
        | genehub_proto::AgentSpaceOperation::SetComponent { component_id, enabled: false, .. }
        if component_id == crate::agent_space::COMPONENT_EXECUTOR);
    let moves_subtree = matches!(
        operation,
        genehub_proto::AgentSpaceOperation::SetParent { .. }
    );
    if removes_executor || moves_subtree {
        let config = state.config.read().await;
        let children = config
            .agent_spaces
            .iter()
            .filter(|space| {
                space.parent_workspace_id.as_deref() == Some(workspace_id)
                    && config
                        .workspaces
                        .iter()
                        .any(|entry| entry.id == space.workspace_id && !entry.removed)
            })
            .map(|space| space.workspace_id.as_str())
            .collect::<Vec<_>>();
        if !children.is_empty() {
            anyhow::bail!(
                "childSpaceConflict: detach or reparent these direct child AgentSpaces first: {}",
                children.join(", ")
            );
        }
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

async fn refresh_agents(
    state: &Shared,
    _: &crate::authz::Principal,
    (): (),
) -> Result<(), ProtocolError> {
    state.registry.refresh(|| state.providers()).await;
    Ok(())
}

// A restart continues when the client disconnects or its deadline expires.
async fn restart_agent(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::AgentRestartArgs,
) -> Result<(), ProtocolError> {
    let registry = state.registry.clone();
    let id = args.agent_id.clone();
    tokio::spawn(async move {
        if args.reset {
            registry.reset(&id).await
        } else {
            registry.reload(&id).await
        }
    })
    .await
    .map_err(|error| ProtocolError {
        code: ErrorCode::Internal,
        message: error.to_string(),
    })?
    .map_err(|error| agent_error(state, &args.agent_id, error))?;
    Ok(())
}

async fn answer_agent_request(
    state: &Shared,
    caller: &crate::authz::Principal,
    args: genehub_proto::AgentRequestAnswerArgs,
) -> Result<(), ProtocolError> {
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
pub(crate) async fn agent_infos(state: &Shared) -> Vec<genehub_proto::AgentInfo> {
    let (_, mut agents) = state.registry.list(|| state.providers()).await;
    let preferences = state.agent_preferences().await;
    for agent in &mut agents {
        if matches!(agent.probe, genehub_proto::ProbeState::Ready) {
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
    genehub_proto::SPEECH_FEATURE_TRANSCRIBE,
    genehub_proto::SPEECH_FEATURE_PARTIAL,
    genehub_proto::SPEECH_FEATURE_CONTEXT_PREVIEW,
    genehub_proto::SPEECH_FEATURE_FEEDBACK,
];
const PEER_FEATURES_MACHINE_FILES: &[&str] = &["asset.preview.machine-file.v1"];
const PEER_FEATURES_INDEPENDENT: &[&str] = &[
    "asset.preview.independent.v1",
    "asset.preview.independent.service.v1",
    "asset.preview.independent.review.v1",
    "asset.preview.independent.storage.v1",
];

fn peer_features() -> Vec<String> {
    [
        (true, PEER_FEATURES_BASE),
        (
            crate::file_access::machine_files_supported(),
            PEER_FEATURES_MACHINE_FILES,
        ),
        (crate::static_preview::enabled(), PEER_FEATURES_INDEPENDENT),
    ]
    .into_iter()
    .filter(|(enabled, _)| *enabled)
    .flat_map(|(_, names)| names.iter().copied())
    .map(str::to_owned)
    .collect()
}

pub(crate) async fn peer_identity(
    state: &Shared,
    transport: TransportKind,
) -> genehub_proto::HelloResult {
    genehub_proto::HelloResult {
        data_channel_url: match state.remote.get() {
            Some(remote) => remote
                .status()
                .await
                .channels
                .and_then(|lanes| lanes.into_iter().find(|lane| lane.id == 1))
                .map(|lane| lane.url),
            None => None,
        },
        daemon_version: state.version.clone(),
        daemon_instance_id: state.instance_id.clone(),
        web_protocol: genehub_proto::WEB_PROTOCOL_VERSION,
        machine_id: state.machine.machine_id.clone(),
        fingerprint: state.machine.fingerprint(),
        transport,
        machine_name: crate::link::default_display_name(),
        rtc_supported: crate::dataplane::rtc::SUPPORTED,
        features: Some(peer_features()),
        isolation: Some(crate::isolation::report()),
    }
}

async fn ask_session_question(
    state: &Shared,
    caller: &crate::authz::Principal,
    args: genehub_proto::SessionQuestionArgs,
) -> Result<(), ProtocolError> {
    let genehub_proto::SessionQuestionArgs {
        session_id,
        request_id,
        title,
        questions,
    } = args;
    if caller
        .session_controller_id()
        .is_some_and(|id| id != session_id)
    {
        return rejected(ErrorCode::Forbidden, "会话里的 Agent 只能为自己的会话提问");
    }
    let request = genehub_proto::PermissionRequest {
        id: request_id,
        title,
        kind: genehub_proto::PermissionRequestKind::Question,
        detail: None,
        tool_call_id: None,
        options: vec![],
        questions: Some(questions),
    };
    let owned = state.clone();
    // The saved obligation and its cleanup outlive the calling CLI connection.
    tokio::spawn(async move {
        owned
            .sessions
            .request_conversation_question(&session_id, request)
            .await
    })
    .await
    .map_err(|_| ProtocolError {
        code: ErrorCode::Internal,
        message: "提问操作意外中止".into(),
    })?
    .map_err(protocol_failure)
}

async fn answer_session_permission(
    state: &Shared,
    caller: &crate::authz::Principal,
    args: genehub_proto::PermissionAnswerArgs,
) -> Result<(), ProtocolError> {
    use genehub_proto::PermissionRequestKind::*;
    let genehub_proto::PermissionAnswerArgs {
        session_id,
        request_id,
        outcome,
    } = args;
    let kind = state
        .sessions
        .pending_permission_kind(&session_id, &request_id)
        .await
        .map_err(protocol_failure)?;
    let agent = caller.session_controller_id();
    let denied = match kind {
        Some(ProviderConfiguration) if agent.is_some() || !matches!(outcome, genehub_proto::PermissionOutcome::Canceled) =>
            Some("provider 配置须由 Human 通过专用提交入口确认；普通会话答案不能保存密钥或授予配置权限"),
        Some(Permission) if agent.is_some() => Some("Agent/CLI 不能替用户批准工具权限"),
        Some(PlanApproval) if agent.is_some() => Some("Agent/CLI 不能替用户回答问题或确认计划"),
        Some(Question) if agent == Some(session_id.as_str()) => Some("Agent/CLI 不能替用户回答问题或确认计划"),
        _ => None,
    };
    if let Some(message) = denied {
        return rejected(ErrorCode::Forbidden, message);
    }
    let providers = state.providers().await;
    state
        .sessions
        .respond_permission(&session_id, &request_id, outcome, &providers)
        .await
        .map_err(protocol_failure)
}

async fn send_session_input(
    state: &Shared,
    caller: &crate::authz::Principal,
    args: Box<genehub_proto::SessionSendArgs>,
) -> Result<(), ProtocolError> {
    let genehub_proto::SessionSendArgs {
        message_id,
        task_run_id,
        session_id,
        text,
        mut attachments,
        continues_round,
        origin,
    } = *args;
    if text.trim().is_empty() && attachments.is_empty() {
        return rejected(ErrorCode::BadRequest, "there is nothing to send");
    }
    if matches!(state.sessions.metadata_summary(&session_id, None).await, Ok(summary) if summary.history_only == Some(true))
    {
        return rejected(
            ErrorCode::BadRequest,
            "this is retired execution history; fork to continue",
        );
    }
    // A stored file may only name this session's own upload. This also
    // fills `bytes` from the filesystem before the message is logged.
    state
        .sessions
        .validate_user_attachments(&session_id, &mut attachments)
        .await
        .map_err(protocol_failure)?;
    let system = origin.as_ref().is_some_and(|o| o.session_id == "system");
    // A system notice is durable or it is nothing: the sender retries
    // it, and only a stable messageId makes a retry safe. It is not a
    // Run's notice either, so it carries no task.
    if system && message_id.is_none() {
        return rejected(
            ErrorCode::BadRequest,
            "a system notice requires a stable messageId",
        );
    }
    if system && task_run_id.is_some() {
        return rejected(
            ErrorCode::BadRequest,
            "a system notice cannot carry a taskRunId",
        );
    }
    // A local Agent caller is attributed by its verified identity, not
    // by what it declares. Any other caller already acts as the owner,
    // so a declared origin can only mark its text as Agent-written.
    let author = if system {
        Some("system")
    } else {
        caller.session_controller_id()
    };
    let origin = author
        .map(|session_id| genehub_proto::InputOrigin {
            machine_id: state.machine.machine_id.clone(),
            machine_name: Some(crate::link::default_display_name()),
            session_id: session_id.into(),
        })
        .or(origin);
    if let Some(message_id) = message_id {
        // The inbox commits an identical retry once and routes attachments
        // when the queue can deliver, independently of the running Agent.
        let source = if system {
            "system"
        } else if origin.is_some() {
            "agent"
        } else {
            "user"
        };
        return state
            .sessions
            .accept_input(
                &session_id,
                message_id,
                text,
                attachments,
                task_run_id,
                source,
                origin,
            )
            .await
            .map_err(protocol_failure);
    }
    if task_run_id.is_some() {
        return rejected(
            ErrorCode::BadRequest,
            "taskRunId requires a stable messageId",
        );
    }
    let media_tags = crate::agent_routing::media_tags_for_mimes(
        attachments
            .iter()
            .map(|attachment| attachment.mime.as_str()),
    );
    crate::agent_routing::route_session(state, &session_id, None, media_tags)
        .await
        .map_err(protocol_failure)?;
    let providers = state.providers().await;
    state
        .sessions
        .send(
            &session_id,
            text,
            attachments,
            &providers,
            continues_round,
            None,
            origin,
        )
        .await
        .map(|_| ())
        .map_err(protocol_failure)
}

async fn edit_workspace_files(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::FileMutationArgs,
) -> Result<(), ProtocolError> {
    let genehub_proto::FileMutationArgs { workspace_id, edit } = args;
    use genehub_proto::FileEdit::*;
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
    result.map_err(protocol_failure)
}

async fn commit_workspace(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::GitCommitArgs,
) -> Result<String, ProtocolError> {
    let workspace = state
        .workspaces
        .get(&args.workspace_id)
        .await
        .map_err(protocol_failure)?;
    let commit = git::commit(&workspace.root, &args.message, &args.paths)
        .await
        .map_err(protocol_failure)?;
    state.workspaces.views.files_changed(&args.workspace_id);
    Ok(commit)
}

async fn configure_file_access(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::FileAccessConfigureArgs,
) -> Result<genehub_proto::FileAccessInfo, ProtocolError> {
    match crate::file_access::configure(state, &args.expected_revision, args.additional_directories)
        .await
    {
        Ok(receipt) => Ok(receipt),
        Err(error) if error.to_string().contains("revision conflict") => {
            rejected(ErrorCode::Conflict, error.to_string())
        }
        Err(error) => rejected(ErrorCode::BadRequest, error.to_string()),
    }
}

async fn edit_preview_annotations(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::SessionPreviewEditArgs,
) -> Result<(), ProtocolError> {
    state
        .sessions
        .edit_preview_annotations(Some(&state.workspaces), &args.session_id, args.change)
        .await
        .map_err(protocol_failure)
}

async fn configure_session_runtime(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::SessionRuntimeArgs,
) -> Result<Option<genehub_proto::SessionSummary>, ProtocolError> {
    let genehub_proto::SessionRuntimeArgs { session_id, change } = args;
    if let genehub_proto::SessionRuntimeChange::Model { model_id } = &change {
        let summary = state
            .sessions
            .metadata_summary(&session_id, None)
            .await
            .map_err(protocol_failure)?;
        let owner =
            crate::agent_routing::agent_offering_model(state, model_id, &summary.agent_id).await;
        if let Some(agent_id) = owner.filter(|owner| owner != &summary.agent_id) {
            return switch_agent(
                state,
                &session_id,
                SessionAgentTarget {
                    agent_id,
                    model_id: Some(model_id.clone()),
                    mode_id: None,
                    effort_id: None,
                    fast: None,
                    runtime_values: Default::default(),
                },
            )
            .await
            .map(Some);
        }
        crate::agent_routing::ensure_concrete_route_allowed(
            state,
            &summary.agent_id,
            Some(model_id.clone()),
        )
        .await
        .map_err(protocol_failure)?;
    }
    state
        .sessions
        .configure_runtime(&session_id, change, &state.providers().await)
        .await
        .map(Some)
        .map_err(protocol_failure)
}

async fn switch_agent(
    state: &Shared,
    session_id: &str,
    mut target: SessionAgentTarget,
) -> Result<genehub_proto::SessionSummary, ProtocolError> {
    target.model_id = crate::agent_routing::ensure_concrete_route_allowed(
        state,
        &target.agent_id,
        target.model_id,
    )
    .await
    .map_err(protocol_failure)?;
    state
        .sessions
        .switch_agent(session_id, target, &state.providers().await)
        .await
        .map_err(protocol_failure)
}

async fn route_session(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::SessionRouteArgs,
) -> Result<genehub_proto::SessionSummary, ProtocolError> {
    let tags = crate::agent_routing::validate_selected_tags(args.tags).map_err(protocol_failure)?;
    let media_tags =
        crate::agent_routing::validate_media_tags(args.media_tags).map_err(protocol_failure)?;
    crate::agent_routing::route_session(state, &args.session_id, Some(tags), media_tags)
        .await
        .map_err(protocol_failure)
}

use crate::client_debug::debug_client;

async fn import_session(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::SessionImportArgs,
) -> Result<genehub_proto::SessionSummary, ProtocolError> {
    let workspace = state
        .workspaces
        .get(&args.workspace_id)
        .await
        .map_err(protocol_failure)?;
    state
        .sessions
        .import(&args.workspace_id, workspace.root, &args.candidate_id)
        .await
        .map_err(protocol_failure)
}

async fn record_speech_feedback(
    state: &Shared,
    _: &crate::authz::Principal,
    args: Box<genehub_proto::SpeechSelection>,
) -> Result<genehub_proto::SpeechFeedbackReceipt, ProtocolError> {
    crate::speech::record_feedback_for_state(
        state,
        crate::speech::FeedbackSubmission {
            workspace_id: args.workspace_id,
            request_id: args.request_id,
            selected_candidate_id: args.selected_candidate_id,
            rejected_candidate_id: args.rejected_candidate_id,
            scope: args.scope,
        },
    )
    .await
    .map_err(protocol_failure)
}

async fn workspace_lifecycle(
    state: &Shared,
    caller: &crate::authz::Principal,
    genehub_proto::WorkspaceLifecycleArgs {
        workspace_id,
        operation,
        stop,
    }: genehub_proto::WorkspaceLifecycleArgs,
) -> Result<Vec<String>, ProtocolError> {
    use genehub_proto::WorkspaceLifecycle::*;
    let planned = match operation {
        Remove => state.workspaces.removal_plan(&workspace_id).await,
        Terminate | Resume => {
            state
                .workspaces
                .set_terminated(&workspace_id, operation == Terminate)
                .await
        }
    }
    .map_err(bad_request)?;
    let stop = operation == Terminate || operation == Remove && stop == Some(true);
    if stop {
        state.hooks.stop(&planned);
        if let Err(error) = state.sessions.stop_workspaces(&planned).await {
            let message = if operation == Terminate {
                format!("项目已终止，但有会话未能完全停下（{error:#}）；可再次终止以重试。")
            } else {
                format!("有会话未能停下（{error:#}），暂未移除；请稍后重试移除。")
            };
            return rejected(ErrorCode::Conflict, message);
        }
    }
    tracing::info!(workspace = %workspace_id, ?caller, ?operation, members = planned.len(), stop, "workspace.lifecycle");
    if operation != Remove {
        return Ok(planned);
    }
    if state
        .sessions
        .has_blocking_workspace_sessions(&planned)
        .await
        .map_err(protocol_failure)?
    {
        let message = if stop {
            "项目里仍有会话在运行或等待交互（可能由另一个版本的 GeneHub 打开着），暂未移除；请在那边处理后再重试移除。"
        } else {
            "项目或成员仍有运行中、等待交互的会话，请先处理后再移除。"
        };
        return rejected(ErrorCode::Conflict, message);
    }
    let removed = state
        .workspaces
        .remove_planned(&workspace_id, &planned)
        .await
        .map_err(bad_request)?;
    if stop {
        state.hooks.stop(&planned);
    }
    Ok(removed)
}

async fn create_directory(
    _: &Shared,
    _: &crate::authz::Principal,
    genehub_proto::DirectoryMkdirArgs { parent, name }: genehub_proto::DirectoryMkdirArgs,
) -> Result<(), ProtocolError> {
    crate::workspace::mkdir_directory(Path::new(&parent), &name).map_err(protocol_failure)?;
    tracing::info!(%parent, %name, "directory.mkdir");
    Ok(())
}

fn ready_hub(state: &Shared) -> Result<&crate::link::SharedLink, ProtocolError> {
    state.link.get().ok_or_else(|| ProtocolError {
        code: ErrorCode::Internal,
        message: "the daemon is still starting up".into(),
    })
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

async fn unpair_hub(
    state: &Shared,
    _: &crate::authz::Principal,
    (): (),
) -> Result<genehub_proto::HubStatus, ProtocolError> {
    if let Some(link) = state.link.get() {
        link.unpair().await.map_err(protocol_failure)?;
    }
    Ok(genehub_proto::HubStatus::Unpaired)
}

async fn stop_process(
    state: &Shared,
    caller: &crate::authz::Principal,
    genehub_proto::ProcessStopArgs { session_id, pid }: genehub_proto::ProcessStopArgs,
) -> Result<(), ProtocolError> {
    let session_id = match (session_id, pid) {
        (Some(session_id), _) => session_id,
        (None, Some(pid)) => {
            crate::dataplane::service_preview::process_snapshot(state, caller, None)
                .await
                .map_err(protocol_failure)?
                .into_iter()
                .find(|row| row.pid == pid)
                .map(|row| row.session_id)
                .ok_or_else(|| ProtocolError {
                    code: ErrorCode::NotFound,
                    message: format!("no process {pid} is running for any session on this machine"),
                })?
        }
        (None, None) => {
            return rejected(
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
        crate::processes::Stopped::NotThisSession => rejected(
            ErrorCode::NotFound,
            format!("no process {pid} belongs to {session_id}"),
        ),
        crate::processes::Stopped::Unknown => rejected(
            ErrorCode::Internal,
            "this machine could not be asked what is running",
        ),
    }
}

/// Only operations useful during support triage enter the automatic record.
/// Payload values are deliberately ignored; names are compile-time constants.
async fn provider_operation(
    state: &Shared,
    caller: &crate::authz::Principal,
    genehub_proto::ProviderOperationArgs {
        session_id,
        operation,
    }: genehub_proto::ProviderOperationArgs,
) -> Result<genehub_proto::ProviderOperationReceipt, ProtocolError> {
    if caller.session_controller_id().is_some()
        && matches!(
            operation,
            genehub_proto::ProviderOperationCommand::Submit { .. }
        )
    {
        return provider_requires_human();
    }
    provider_session(caller, &session_id)?;
    // Preparing a card stops the initiating execution, so persistence is independent of the CLI call.
    let state = state.clone();
    match tokio::spawn(async move {
        crate::provider_control::execute(&state, &session_id, operation).await
    })
    .await
    {
        Ok(reply) => reply.map_err(provider_operation_failure),
        Err(_) => rejected(
            ErrorCode::Internal,
            "配置请求处理意外中止；请读取原操作回执",
        ),
    }
}

fn provider_session(
    caller: &crate::authz::Principal,
    session_id: &str,
) -> Result<(), ProtocolError> {
    if caller
        .session_controller_id()
        .is_some_and(|id| id != session_id)
    {
        return rejected(
            ErrorCode::Forbidden,
            "provider operation belongs to another Session",
        );
    }
    Ok(())
}

fn provider_operation_failure(error: anyhow::Error) -> ProtocolError {
    if error.is::<crate::session::manager::SessionMissing>() {
        return protocol_failure(error);
    }
    let root = error.root_cause();
    if root.is::<std::io::Error>() || root.is::<serde_json::Error>() {
        return ProtocolError {
            code: ErrorCode::Internal,
            message: "配置操作存储不可用；请检查原操作回执后重试，不会盲目重复保存".into(),
        };
    }
    ProtocolError {
        code: ErrorCode::BadRequest,
        message: error.to_string(),
    }
}

fn provider_requires_human<T>() -> Result<T, ProtocolError> {
    rejected(
        ErrorCode::Forbidden,
        "provider 配置须由 Human 确认；请用 provider configure 创建配置卡片",
    )
}

async fn settings_provider(
    state: &Shared,
    caller: &crate::authz::Principal,
    change: genehub_proto::ProviderSettingsChange,
) -> Result<(), ProtocolError> {
    if caller.session_controller_id().is_some() {
        return provider_requires_human();
    }
    state
        .change_provider(change)
        .await
        .map_err(protocol_failure)
}

async fn check_update(
    state: &Shared,
    _: &crate::authz::Principal,
    component: genehub_proto::UpdateComponent,
) -> Result<genehub_proto::UpdateStatus, ProtocolError> {
    match component {
        genehub_proto::UpdateComponent::Daemon => {
            crate::host_update::check().map_err(|message| ProtocolError {
                code: ErrorCode::Unsupported,
                message,
            })
        }
        genehub_proto::UpdateComponent::App => {
            let manifest_url = state.config.read().await.update_manifest_url.clone();
            Ok(crate::updates::check(&manifest_url, &crate::version::app_version()).await)
        }
    }
}

async fn apply_update(
    state: &Shared,
    _: &crate::authz::Principal,
    (): (),
) -> Result<(), ProtocolError> {
    crate::host_update::apply("web").map_err(|message| ProtocolError {
        code: ErrorCode::Unsupported,
        message,
    })?;
    state.reload.notify_waiters();
    Ok(())
}

async fn device_invite(
    state: &Shared,
    _: &crate::authz::Principal,
    scope: Option<serde_json::Value>,
) -> Result<genehub_proto::DeviceInvite, ProtocolError> {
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

async fn device_claim(
    _: &Shared,
    _: &crate::authz::Principal,
    _: genehub_proto::DeviceClaimArgs,
) -> Result<genehub_proto::DeviceCredential, ProtocolError> {
    rejected(
        ErrorCode::Unauthorized,
        "配对邀请只能在对应的加密引导连接中兑换",
    )
}

async fn device_revoke(
    state: &Shared,
    _: &crate::authz::Principal,
    args: genehub_proto::DeviceRevokeArgs,
) -> Result<(), ProtocolError> {
    state
        .devices
        .revoke(&args.device_id)
        .map(|_| ())
        .map_err(protocol_failure)
}

async fn device_remote(
    state: &Shared,
    _: &crate::authz::Principal,
    change: genehub_proto::DeviceRemoteChange,
) -> Result<(), ProtocolError> {
    use genehub_proto::DeviceRemoteChange::*;
    match (change, state.remote.get()) {
        (
            Attach {
                relay_url,
                join_token,
                channel_count,
            },
            Some(remote),
        ) => remote
            .set_channels(&relay_url, join_token, channel_count.unwrap_or(1))
            .await
            .map_err(bad_request),
        (Attach { .. }, None) => rejected(ErrorCode::Internal, "the daemon is still starting up"),
        (Detach, Some(remote)) => remote.clear().await.map_err(protocol_failure),
        (Detach, None) => Ok(()),
    }
}

/// The wire code for diagnostics and the published prefix for CLI error text.
pub(crate) fn error_code_names(code: ErrorCode) -> (&'static str, &'static str) {
    match code {
        ErrorCode::BadRequest => ("badRequest", "bad_request"),
        ErrorCode::Unauthorized => ("unauthorized", "unauthorized"),
        ErrorCode::NotFound => ("notFound", "not_found"),
        ErrorCode::Conflict => ("conflict", "conflict"),
        ErrorCode::Unsupported => ("unsupported", "unsupported"),
        ErrorCode::Forbidden => ("forbidden", "forbidden"),
        ErrorCode::Internal => ("internal", "internal"),
        ErrorCode::WebProtocol => ("webProtocol", "protocol_mismatch"),
    }
}

pub(crate) async fn hub_status(state: &Shared) -> genehub_proto::HubStatus {
    match state.link.get() {
        Some(link) => link.status().await,
        None => genehub_proto::HubStatus::Unpaired,
    }
}

async fn remote_status(state: &Shared) -> genehub_proto::RemoteAccess {
    match state.remote.get() {
        Some(remote) => remote.status().await,
        None => genehub_proto::RemoteAccess {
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
    fn artifact_input_failures_keep_their_client_visible_class() {
        for (message, expected) in [
            ("invalid session artifact file name", ErrorCode::BadRequest),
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
