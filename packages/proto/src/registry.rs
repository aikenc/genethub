//! Wire names and dispatch modes owned by the sync protocol.

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ViewMode {
    FileTree,
    Git,
    NativeRead,
    NativeWatch,
    SessionWatch,
    Processes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewSemantics {
    PersistentView,
    OneShot,
}

pub struct ViewRegistration {
    pub scope: &'static str,
    pub mode: ViewMode,
    pub object: Option<(&'static str, bool)>,
    pub indexed: bool,
    pub human_only: bool,
    pub preview_share: bool,
    pub debounce_ms: u64,
}

use ViewMode::*;

/// One registration supplies the query type, data source and wire object key.
#[macro_export]
macro_rules! native_sync_views {
    ($register:ident) => {
        $register! {
            "file-tree" => ((), (workspace_view) => (), "", false, FileTree: workspace_view);
            "git-status" => ((), (workspace_view) => (), "", false, Git: workspace_view);
            "directory" => (Option<bool>, (indexed read_directory) => (), "", false, NativeWatch: session_catalog);
            "agents" => ((), ((state, _, _, _, _) { (super::agent_infos(state).await, None) }) => Vec<$crate::AgentInfo>, "agents", false, NativeWatch: registry.projection.view; &[("", &["/id"])], debounce: 150);
            "agent-requests" => ((), ((state, _, _, _, _) { (state.registry.requests(), None) }) => Vec<$crate::AgentUserRequest>, "requests", false, NativeWatch: registry.projection.view @ true; &[("", &["/agentId", "/id"])]);
            "devices" => ((), ((state, _, _, _, _) { (devices(state).await, None) }) => DeviceInventory, "inventory", false, NativeWatch: devices.projection; &[("devices", &["/id"])]);
            "processes" => (Option<WorkspaceQuery>, ((state, caller, input, _, _) { (processes(state, caller, input).await?, None) }) => Vec<BackgroundProcess>, "processes", false, Processes: processes.projection; PROCESS_ROWS);
            "access" => ((), ((state, _, _, _, _) { (crate::access::report(state).await, None) }), "access", false);
            "file-access" => ((), ((state, _, _, _, _) { (crate::file_access::info(&*state.config.read().await), None) }) => FileAccessInfo, "fileAccess", false, NativeWatch: workspaces.projection);
            "hub-status" => ((), ((state, _, _, _, _) { (super::hub_status(state).await, None) }) => HubStatus, "status", false, NativeWatch: hub_sync);
            "settings" => ((), ((state, _, _, _, _) { (state.settings().await, None) }) => $crate::Settings, "settings", false, NativeWatch: settings_sync);
            "hub-machines" => ((), ((state, _, _, _, _) { (hub_machines(state).await.map_err(protocol_failure)?, None) }), "machines", false);
            "providers" => ((), ((state, _, _, _, _) { (state.configured_providers().await, None) }), "providers", false);
            "provider.receipt" => (ProviderReceiptQuery, ((state, caller, input, _, _) { (provider_receipt(state, caller, input).await?, None) }) => ProviderOperationReceipt, "receipt", false);
            "preview.feedback.source" => (PreviewSourceQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_source(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewSourceInfo, "source", false # true);
            "preview.feedback.draft" => (PreviewDraftQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_draft(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewFeedbackDraft, "draft", false # true);
            "preview.feedback.list" => (PreviewSourceQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_list(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => Vec<PreviewFeedbackSummary>, "feedback", false, NativeWatch: preview_feedback_sync; &[("", &["/id"])]);
            "preview.feedback.receipt" => (PreviewReceiptQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_receipt(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewFeedbackRecord, "feedback", false);
            "session.creationReceipt" => (SessionCreateArgs, ((state, _, input, _, _) { (session_creation_receipt(state, input).await.map_err(protocol_failure)?, None) }), "receipt", false);
            "workspace-list" => ((), ((state, _, _, _, _) { (state.workspaces.confirmed_list().await.map_err(protocol_failure)?, None) }), "workspaces", false; &[("", &["/id"])]);
            "session.summary" => (SessionQuery, ((state, _, input, bound, _) {
                let (revision, summary) = state.sessions.summary_source().confirmed_read(|_| {
                    state.sessions.metadata_summary(&input.session_id, bound)
                }).await;
                stamp_catalog(revision, summary.map_err(protocol_failure)?, |summary| summary).map_err(protocol_failure)?
            }) => SessionSummary, "summary", false, SessionWatch: session);
            "session.history" => (HistoryQuery, ((state, _, input, bound, _) { session_read(state, input, bound).await.map_err(protocol_failure)? }), "snapshot", true; &[("items", &["/id"]), ("rounds", &["/roundId"])]);
            "session.components" => (SessionQuery, ((state, _, input, _, _) { (super::session_components(state, input.session_id.as_str()).await.map_err(protocol_failure)?, None) }), "components", true);
            "round.trunk.read" => (TrunksQuery, ((state, _, input, _, _) { (state.sessions.round_trunks(input.session_id.as_str(), input.refs.as_slice()).await.map_err(protocol_failure)?, None) }), "trunks", true; &[("", &["/summary/index"])]);
            "session.importList" => (ImportQuery, ((state, _, input, _, _) { (session_import_candidates(state, input).await.map_err(protocol_failure)?, None) }), "listing", true; &[("sources", &["/agentId"])]);
            "workspace.sessionCounts" => (WorkspaceQuery, ((state, _, input, _, _) { (state.sessions.session_counts(input.workspace_id.as_str()).await.map_err(protocol_failure)?, None) }) => $crate::SessionCounts, "counts", false, NativeWatch: session_catalog);
            "session.drafts" => (SessionQuery, ((state, _, input, bound, _) { (state.sessions.drafts(&input.session_id, bound).await.map_err(protocol_failure)?, None) }) => Vec<$crate::SessionDraftRow>, "drafts", true, SessionWatch: session; &[("", &["/id"])]);
            "session.previewAnnotations.get" => (SessionQuery, ((state, _, input, bound, _) { (state.sessions.preview_annotations(&input.session_id, bound).await.map_err(protocol_failure)?, None) }) => PreviewReviewDraft, "review", true, SessionWatch: session; &[("annotations", &["/id"])]);
            "round.trunk.list" => ($crate::RoundLayerQuery, ((state, _, input, bound, _) { (state.sessions.read_round_layer(&input.session_id, bound, input.round_id.as_deref(), input.cursor.as_deref(), input.limit).await.map_err(protocol_failure)?, None) }) => Option<$crate::RoundLayer>, "layer", true, SessionWatch: session; &[("trunks", &["/index"])], debounce: 125);
            "session.page" => (SessionPagesQuery, ((state, _, input, _, _) { (session_pages(state, input).await.map_err(protocol_failure)?, None) }), "pages", false);
            "session.changes" => (SessionChangesQuery, ((state, _, input, _, _) { (session_changes(state, input).await.map_err(protocol_failure)?, None) }), "changes", false);
            "space-children" => (WorkspaceQuery, ((state, _, input, _, _) { (space_children(state, input).await?, None) }), "children", false);
            "agentSpace.changePlan" => (AgentSpacePlanQuery, ((state, _, input, _, _) { (agent_space_change_plan(state, input).await?, None) }), "plan", false);
            "agentSpace.receipt" => (AgentSpaceReceiptQuery, ((state, _, input, _, _) { (agent_space_receipt(state, input).await, None) }) => Option<WorkspaceInfo>, "receipt", false);
            "speech.runtime.probe" => ((), ((state, _, _, _, _) { (state.probe_speech_runtime().await, None) }), "status", false);
            "speech-capabilities" => ((), ((state, _, _, _, _) { (state.speech_capabilities().await, None) }), "capabilities", false);
            "agent-logs" => (AgentLogQuery, ((state, _, input, _, _) { (agent_logs(state, input).await?, None) }), "lines", true);
            "caller.authority" => ((), ((_, caller, _, _, _) { (caller.authority(), None) }), "authority", false);
            "diagnostics.snapshot" => ((), ((state, _, _, _, _) { (diagnostics(state).await, None) }) => SupportDiagnostics, "diagnostics", false);
            "log.tail" => (LogQuery, ((state, _, input, _, _) { (log_tail(state, input).await?, None) }), "log", false);
            "directory.list" => (DirectoryQuery, ((state, _, input, _, _) { (directory_list(state, input).await?, None) }), "directory", false);
            "speech.context.preview" => (SpeechContextQuery, ((state, _, input, _, _) { (crate::speech::compile_context_for_state(state, input.workspace_id.as_str(), input.session_id.as_deref(), input.draft.as_deref()).await.map_err(protocol_failure)?, None) }), "context", false);
        }
    };
}

macro_rules! native_mode {
    () => {
        NativeRead
    };
    ($mode:ident: $($source:ident).+) => {
        $mode
    };
}

macro_rules! indexed_view {
    ((indexed $reader:ident)) => {
        true
    };
    ($handler:tt) => {
        false
    };
}

macro_rules! registrations {
    ($($scope:literal => ($query:ty, $handler:tt $(=> $output:ty)?, $key:literal, $bulk:literal $(# $preview_share:literal)? $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)? $(, debounce: $debounce:literal)?);)+) => {
        const VIEWS: &[ViewRegistration] = &[$(ViewRegistration {
            scope: $scope, mode: native_mode!($($mode: $($source).+)?), object: if $key.is_empty() { None } else { Some(($key, $bulk)) }, human_only: false $(|| $human)?,
            indexed: indexed_view!($handler), debounce_ms: 0 $(+ $debounce)?, preview_share: false $(|| $preview_share)?,
        },)+];
    };
}
native_sync_views!(registrations);

pub fn view_registration(scope: &str) -> Option<&'static ViewRegistration> {
    VIEWS.iter().find(|view| view.scope == scope)
}

impl ViewRegistration {
    pub const fn semantics(&self) -> ViewSemantics {
        match self.mode {
            ViewMode::NativeRead => ViewSemantics::OneShot,
            _ => ViewSemantics::PersistentView,
        }
    }

    pub fn bulk_read(&self) -> bool {
        self.object.is_some_and(|(_, bulk)| bulk)
    }
}

/// Registration owns the wire name, typed arguments, handler and durable id.
#[macro_export]
macro_rules! native_sync_actions {
    ($register:ident) => {
        $register! {
            "agentSpace.configure" => (AgentSpaceConfigure, AgentSpaceConfigureArgs, ((state, _, args, _) { super::configure_agent_space(state, args).await }), "actionId", true => WorkspaceInfo);
            "session.create" => (SessionCreate, Box<SessionCreateArgs>, ((state, caller, args, _) { super::create_session(state, caller, args).await.map_err(protocol_failure) }), "creationId", false => SessionSummary);
            "device.invite" => (DeviceInvite, Option<serde_json::Value>, ((state, _, args, _) { super::device_invite(state, args).await }), "", false => DeviceInvite);
            "device.claim" => (DeviceClaim, DeviceClaimArgs, ((_, _, args, _) { super::device_claim(args).await }), "", false => DeviceCredential);
            "device.revoke" => (DeviceRevoke, DeviceRevokeArgs, ((state, _, args, _) { state.devices.revoke(args.device_id.as_str()).map(|_| ()).map_err(protocol_failure) }), "", false => ());
            "fileAccess.configure" => (FileAccessConfigure, FileAccessConfigureArgs, ((state, _, args, _) { super::configure_file_access(state, args).await }), "", true => FileAccessInfo);
            "client.debug" => (ClientDebug, ClientDebugRequest, ((state, caller, args, _) { super::debug_client(state, caller, args).await }), "", false => ClientDebugValue);
            "access.request" => (AccessRequest, AccessRequestArgs, ((state, caller, args, _) { super::request_access(state, caller, args).await }), "", false => AccessSetupResult);
            "device.remote" => (DeviceRemote, DeviceRemoteChange, ((state, _, args, _) { super::device_remote(state, args).await }), "", false => ());
            "provider.operation" => (ProviderOperation, ProviderOperationArgs, ((state, caller, args, _) { super::provider_operation(state, caller, args).await }), "actionId", false => ProviderOperationReceipt);
            "settings.provider" => (SettingsProvider, ProviderSettingsChange, ((state, caller, args, _) { super::settings_provider(state, caller, args).await }), "", false => ());
            "settings.setAgentPreferences" => (SettingsSetAgentPreferences, AgentSelectionPreferences, ((state, _, args, _) { state.set_agent_preferences(args).await.map_err(protocol_failure) }), "", false => ());
            "update.check" => (UpdateCheck, UpdateComponent, ((state, _, args, _) { super::check_update(state, args).await }), "", false => UpdateStatus);
            "update.download" => (UpdateDownload, (), ((state, _, _, _) { super::apply_update(state).await }), "", false => ());
            "hub.pair" => (HubPair, HubEnrollment, ((state, _, args, _) { super::ready_hub(state)?.pair(args.hub_url.as_str(), args.display_name).await.map_err(super::enrollment_error) }), "", false => HubStatus);
            "hub.trial" => (HubTrial, HubEnrollment, ((state, _, args, _) { super::ready_hub(state)?.trial(args.hub_url.as_str(), args.display_name).await.map_err(super::enrollment_error) }), "", false => HubClaimResult);
            "hub.claimLink" => (HubClaimLink, (), ((state, _, (), _) { super::ready_hub(state)?.claim_link().await.map_err(protocol_failure) }), "", false => HubClaimResult);
            "hub.connect" => (HubConnect, HubConnectionTarget, ((state, _, args, _) { super::ready_hub(state)?.connect(args.machine_id.as_str()).await.map_err(protocol_failure) }), "", false => HubTicket);
            "hub.unpair" => (HubUnpair, (), ((state, _, _, _) { super::unpair_hub(state).await }), "", false => HubStatus);
            "process.serviceStop" => (ProcessServiceStop, ProcessServiceStopArgs, ((state, _, args, _) { crate::dataplane::service_preview::stop_registered(state, args.workspace_id.as_str(), args.entry_path.as_str(), args.run_id.as_str()).await.map_err(protocol_failure) }), "", false => ());
            "process.stop" => (ProcessStop, ProcessStopArgs, ((state, caller, args, _) { super::stop_process(state, caller, args).await.map_err(protocol_failure) }), "", false => ());
            "session.interrupt" => (SessionInterrupt, SessionQuery, ((state, _, args, _) { state.sessions.interrupt(args.session_id.as_str()).await.map_err(protocol_failure) }), "", false => ());
            "session.fork" => (SessionFork, Box<ForkArgs>, ((state, _, args, _) { super::fork_session(state, args.source, args.destination).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "session.import" => (SessionImport, SessionImportArgs, ((state, _, args, _) { super::import_session(state, args).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "session.close" => (SessionClose, SessionQuery, ((state, _, args, _) { state.sessions.close(args.session_id.as_str()).await.map_err(protocol_failure) }), "", false => ());
            "session.delete" => (SessionDelete, SessionQuery, ((state, _, args, _) { state.sessions.delete(args.session_id.as_str()).await.map_err(protocol_failure) }), "", false => ());
            "session.drafts.edit" => (SessionDraftsEdit, SessionDraftsArgs, ((state, _, args, _) { state.sessions.edit_drafts(args.session_id.as_str(), args.change).await.map_err(protocol_failure) }), "", false => ());
            "preview.feedback.write" => (PreviewFeedback, Box<PreviewFeedbackRequest>, ((state, caller, args, peer) { super::preview_feedback(state, caller, args, peer).await }), "", false [preview] => PreviewFeedbackResponse);
            "session.previewAnnotations.edit" => (SessionPreviewAnnotationsEdit, SessionPreviewEditArgs, ((state, _, args, _) { state.sessions.edit_preview_annotations(Some(&state.workspaces), args.session_id.as_str(), args.change).await.map_err(protocol_failure) }), "", true => ());
            "session.artifact.begin" => (SessionArtifactBegin, SessionArtifactBegin, ((state, _, args, _) { state.sessions.artifact_storage(&args.session_id).await.and_then(|storage| storage.begin_artifact(args.files, args.metadata)).map_err(protocol_failure) }), "", false => SessionArtifactUpload);
            "session.artifact.finish" => (SessionArtifactFinish, SessionArtifactKey, ((state, _, args, _) { state.sessions.artifact_storage(&args.session_id).await.and_then(|storage| storage.finish_artifact(args.upload_id.as_str())).map_err(protocol_failure) }), "", false => SessionArtifactBundle);
            "session.artifact.abort" => (SessionArtifactAbort, SessionArtifactKey, ((state, _, args, _) { state.sessions.artifact_storage(&args.session_id).await.and_then(|storage| storage.abort_artifact(args.upload_id.as_str())).map_err(protocol_failure) }), "", false => ());
            "session.configure" => (SessionConfigure, SessionRuntimeArgs, ((state, _, args, _) { super::configure_session_runtime(state, args).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "session.route" => (SessionRoute, SessionRouteArgs, ((state, _, args, _) { super::route_session(state, args).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "session.switchAgent" => (SessionSwitchAgent, SessionSwitchAgentArgs, ((state, _, args, _) { super::switch_agent(state, args.session_id.as_str(), args.target, args.next_turn).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "session.updateMeta" => (SessionUpdateMeta, SessionMetaUpdateArgs, ((state, _, args, _) { state.sessions.update_meta(args.session_id.as_str(), args.change).await.map_err(protocol_failure) }), "", false => SessionSummary);
            "workspace.open" => (WorkspaceOpen, WorkspaceOpenArgs, ((state, _, args, _) { state.workspaces.open_with_children(args.root.as_ref()).await.map_err(protocol_failure) }), "", false => WorkspaceInfo);
            "workspace.addRoot" => (WorkspaceAddRoot, WorkspaceAddRootArgs, ((state, _, args, _) { state.workspaces.add_root(args.workspace_id.as_str(), args.root.as_ref()).await.map_err(protocol_failure) }), "", false => WorkspaceInfo);
            "workspace.rename" => (WorkspaceRename, WorkspaceRenameArgs, ((state, _, args, _) { state.workspaces.rename(args.workspace_id.as_str(), args.name.as_str()).await.map_err(super::bad_request) }), "", false => WorkspaceInfo);
            "workspace.lifecycle" => (WorkspaceLifecycle, WorkspaceLifecycleArgs, ((state, caller, args, _) { super::workspace_lifecycle(state, caller, args).await.map_err(protocol_failure) }), "", false => Vec<String>);
            "agent.refresh" => (AgentRefresh, (), ((state, _, _, _) { state.registry.refresh(|| state.providers()).await; Ok(()) }), "", false => ());
            "agent.action" => (AgentAction, AgentActionArgs, ((state, _, args, _) { state.registry.run_action(args.agent_id.as_str(), args.action_id.as_str()).await.map_err(|error| agent_error(state, &args.agent_id, error)) }), "", false => ());
            "agent.restart" => (AgentRestart, AgentRestartArgs, ((state, _, args, _) { super::restart_agent(state, args).await }), "", false => ());
            "agent.test" => (AgentTest, AgentTestArgs, ((state, _, args, _) { state.registry.test(args.agent_id.as_str(), args.live).await.map_err(|error| agent_error(state, &args.agent_id, error)) }), "", false => AgentTestResult);
            "agent.requestAnswer" => (AgentRequestAnswer, AgentRequestAnswerArgs, ((state, caller, args, _) { super::answer_agent_request(state, caller, args).await }), "", false => ());
            "session.ask" => (SessionAsk, SessionQuestionArgs, ((state, caller, args, _) { super::ask_session_question(state, caller, args).await }), "", false => ());
            "session.respondPermission" => (SessionRespondPermission, PermissionAnswerArgs, ((state, caller, args, _) { super::answer_session_permission(state, caller, args).await.map_err(protocol_failure) }), "", false => ());
            "session.send" => (SessionSend, Box<SessionSendArgs>, ((state, caller, args, _) { super::send_session_input(state, caller, args).await.map_err(protocol_failure) }), "messageId", false => ());
            "file.edit" => (FileEdit, FileMutationArgs, ((state, _, args, _) { super::edit_workspace_files(state, args).await.map_err(protocol_failure) }), "", false => ());
            "git.commit" => (GitCommit, GitCommitArgs, ((state, _, args, _) { super::commit_workspace(state, args).await.map_err(protocol_failure) }), "", false => String);
            "directory.mkdir" => (DirectoryMkdir, DirectoryMkdirArgs, ((_, _, args, _) { super::create_directory(args).await }), "", false => ());
            "speech.settings.setQwen3" => (SpeechPreferences, SpeechPreferences, ((state, _, args, _) { state.set_qwen3_speech(args).await.map_err(protocol_failure) }), "", false => ());
            "speech.runtime.configure" => (SpeechRuntimeConfigure, SpeechRuntimeChange, ((state, _, args, _) { state.configure_speech_runtime(args).await.map_err(protocol_failure) }), "", false, Loopback "语音 runtime 只能由这台电脑上的本地用户注册或移除" => SpeechCapabilities);
            "speech.feedback.record" => (SpeechFeedbackRecord, Box<SpeechSelection>, ((state, _, args, _) { crate::speech::record_feedback_for_state(state, *args).await.map_err(protocol_failure) }), "", false => SpeechFeedbackReceipt);
        }
    };
}

macro_rules! register_actions {
    ($($name:literal => ($variant:ident, $args:ty, $handler:tt, $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? => $output:ty);)+) => {
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
        #[serde(tag = "type", content = "payload")]
        #[ts(export, export_to = "index.ts")]
        pub enum NativeAction {
            $(#[serde(rename = $name)] $variant($args),)+
        }

        impl NativeAction {
            pub fn name(&self) -> &'static str {
                match self { $(Self::$variant(..) => $name,)+ }
            }
        }

        const NATIVE_ACTIONS: &[(&str, &str, bool)] = &[$(($name, $receipt, $guard),)+];
    }
}
use crate::{
    AccessRequestArgs, AgentActionArgs, AgentRequestAnswerArgs, AgentRestartArgs,
    AgentSelectionPreferences, AgentSpaceConfigureArgs, AgentTestArgs, ClientDebugRequest,
    DeviceClaimArgs, DeviceRemoteChange, DeviceRevokeArgs, DirectoryMkdirArgs,
    FileAccessConfigureArgs, FileMutationArgs, ForkArgs, GitCommitArgs, HubConnectionTarget,
    HubEnrollment, PermissionAnswerArgs, PreviewFeedbackRequest, ProcessServiceStopArgs,
    ProcessStopArgs, ProviderOperationArgs, ProviderSettingsChange, SessionArtifactBegin,
    SessionArtifactKey, SessionCreateArgs, SessionDraftsArgs, SessionImportArgs,
    SessionMetaUpdateArgs, SessionPreviewEditArgs, SessionQuery, SessionQuestionArgs,
    SessionRouteArgs, SessionRuntimeArgs, SessionSendArgs, SessionSwitchAgentArgs,
    SpeechPreferences, SpeechRuntimeChange, SpeechSelection, UpdateComponent, WorkspaceAddRootArgs,
    WorkspaceLifecycleArgs, WorkspaceOpenArgs, WorkspaceRenameArgs,
};
native_sync_actions!(register_actions);

pub(crate) fn native_action(name: &str) -> Option<(&'static str, bool)> {
    NATIVE_ACTIONS
        .iter()
        .find_map(|&(action, receipt, guard)| (action == name).then_some((receipt, guard)))
}

pub(crate) const CALL_SUBJECTS: &[(&str, &str)] = &[
    ("sessionId", "session"),
    ("workspaceId", "workspace"),
    ("agentId", "agent"),
    ("deviceId", "device"),
    ("ptyId", "pty"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, path::PathBuf};

    fn binding_dir() -> PathBuf {
        let dir = std::env::var_os("TS_RS_EXPORT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bindings"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn export_bindings_stream_wire() {
        use crate::*;
        use std::fmt::Write;

        let mut content = String::from("// Generated by genehub-proto. Do not edit.\n");
        for (name, value) in [
            ("DATA_PLANE_VERSION", DATA_PLANE_VERSION as usize),
            ("DATA_FRAME_HEADER_BYTES", DATA_FRAME_HEADER_BYTES),
            ("SECURE_RECORD_HEADER_BYTES", SECURE_RECORD_HEADER_BYTES),
            ("SECURE_RECORD_TAG_BYTES", SECURE_RECORD_TAG_BYTES),
            ("MAX_DATA_FRAME_BYTES", MAX_DATA_FRAME_BYTES),
            ("MAX_DATA_PAYLOAD_BYTES", MAX_DATA_PAYLOAD_BYTES),
            (
                "MAX_FINITE_EXCHANGE_BODY_BYTES",
                MAX_FINITE_EXCHANGE_BODY_BYTES,
            ),
            ("SPEECH_FRAME_VERSION", SPEECH_FRAME_VERSION as usize),
            ("SPEECH_FRAME_HEADER_BYTES", SPEECH_FRAME_HEADER_BYTES),
            (
                "MAX_SPEECH_FRAME_PAYLOAD_BYTES",
                MAX_SPEECH_FRAME_PAYLOAD_BYTES,
            ),
        ] {
            writeln!(content, "export const {name} = {value};").unwrap();
        }
        for (name, codes) in [
            ("DataKind", DataFrameKind::OPCODES),
            ("SpeechFrameKind", SpeechFrameKind::OPCODES),
        ] {
            writeln!(content, "export const {name} = {{").unwrap();
            for (kind, code) in codes {
                writeln!(content, "  {kind}: {code},").unwrap();
            }
            writeln!(content, "}} as const;").unwrap();
        }
        std::fs::write(binding_dir().join("stream-wire.ts"), content).unwrap();
    }

    #[test]
    fn export_bindings_registered_types() {
        use crate::*;
        use ts_rs::{TypeVisitor, TS};

        #[derive(Default)]
        struct Types(std::collections::BTreeSet<String>);
        impl TypeVisitor for Types {
            fn visit<T: TS + 'static + ?Sized>(&mut self) {
                if T::output_path().is_some() {
                    self.0.insert(T::name());
                } else {
                    T::visit_generics(self);
                }
            }
        }
        let mut types = Types::default();
        macro_rules! views {
            ($($scope:literal => ($query:ty, $handler:tt $(=> $value:ty)?, $key:literal, $bulk:literal $($rest:tt)*);)+) => {
                vec![$($({
                    if $key.is_empty() {
                        None
                    } else {
                    types.visit::<$query>();
                    types.visit::<$value>();
                    Some(format!("  {scope:?}: {{ query: {query}; value: {value} }};", scope = $scope,
                        query = <$query as TS>::name(), value = <$value as TS>::name()))
                    }
                },)?)+].into_iter().flatten().collect::<Vec<_>>()
            };
        }
        macro_rules! actions {
            ($($name:literal => ($variant:ident, $args:ty, $handler:tt, $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? => $output:ty);)+) => {
                vec![$({
                    types.visit::<$output>();
                    format!("  {:?}: {};", $name, <$output as TS>::name())
                },)+]
            };
        }
        let views = native_sync_views!(views).join("\n");
        let results = native_sync_actions!(actions).join("\n");
        let raw_scopes = VIEWS
            .iter()
            .filter(|view| view.object.is_none())
            .map(|view| format!("{:?}", view.scope))
            .collect::<Vec<_>>()
            .join(" | ");
        let names = types.0.into_iter().collect::<Vec<_>>().join(", ");
        let content = format!(
            "// Generated by genehub-proto's registry test.\nimport type {{ {names} }} from './index.js';\n\nexport interface RegisteredViews {{\n{views}\n}}\n\nexport type RegisteredRawScope = {raw_scopes};\n\nexport interface RegisteredActionResults {{\n{results}\n}}\n"
        );
        std::fs::write(binding_dir().join("sync-types.ts"), content).unwrap();
    }

    #[test]
    fn export_bindings_sync_registry() {
        let mut bulk_reads = Vec::new();
        let mut native_keys = BTreeMap::new();
        let mut scopes = std::collections::BTreeSet::new();
        for view in VIEWS {
            assert!(scopes.insert(view.scope), "duplicate scope {}", view.scope);
            assert!(!view.indexed || (view.object.is_none() && view.mode == ViewMode::NativeWatch));
            if let Some((key, _)) = view.object {
                native_keys.insert(view.scope, key);
            }
            if view.bulk_read() {
                bulk_reads.push(view.scope);
            }
        }
        assert_eq!(view_registration("agents").unwrap().debounce_ms, 150);
        assert_eq!(
            view_registration("round.trunk.list").unwrap().debounce_ms,
            125
        );
        assert!(view_registration("directory").unwrap().indexed);
        for scope in [
            "agents",
            "settings",
            "session.drafts",
            "round.trunk.list",
            "preview.feedback.list",
        ] {
            assert_eq!(
                view_registration(scope).unwrap().semantics(),
                ViewSemantics::PersistentView,
                "{scope} must remain a persistent view"
            );
        }
        for scope in [
            "session.page",
            "session.changes",
            "speech.runtime.probe",
            "diagnostics.snapshot",
            "log.tail",
            "directory.list",
        ] {
            assert_eq!(
                view_registration(scope).unwrap().semantics(),
                ViewSemantics::OneShot,
                "{scope} must not be treated as a persistent view"
            );
        }
        let routes = serde_json::json!({
            "webProtocol": crate::WEB_PROTOCOL_VERSION,
            "scopes": scopes, "bulkReads": bulk_reads, "nativeKeys": native_keys,
            "call": {
                "subjects": CALL_SUBJECTS,
                "guards": NATIVE_ACTIONS.iter().filter_map(|&(name, _, guard)| guard.then_some(name)).collect::<Vec<_>>(),
                "receipts": NATIVE_ACTIONS.iter().filter_map(|&(name, receipt, _)| (!receipt.is_empty()).then_some((name, receipt))).collect::<BTreeMap<_, _>>(),
                "nativeActions": NATIVE_ACTIONS.iter().map(|(name, _, _)| *name).collect::<Vec<_>>(),
            },
        });
        let dir = binding_dir();
        let mut wire = serde_json::to_string_pretty(&routes).unwrap();
        wire.push('\n');
        std::fs::write(dir.join("sync-registry.json"), wire).unwrap();
    }
}
