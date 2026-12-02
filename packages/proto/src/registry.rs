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
            "devices" => ((), ((state, caller, input, _, _) { (devices(state, caller, input).await?, None) }) => DeviceInventory, "inventory", false, NativeWatch: devices.projection; &[("devices", &["/id"])]);
            "processes" => (Option<WorkspaceQuery>, ((state, caller, input, _, _) { (processes(state, caller, input).await?, None) }) => Vec<BackgroundProcess>, "processes", false, Processes: processes.projection; PROCESS_ROWS);
            "access" => ((), ((state, _, _, _, _) { (crate::access::report(state).await, None) }), "access", false);
            "file-access" => ((), ((state, _, _, _, _) { (crate::file_access::info(&*state.config.read().await), None) }) => FileAccessInfo, "fileAccess", false, NativeWatch: workspaces.projection);
            "hub-status" => ((), ((state, _, _, _, _) { (super::hub_status(state).await, None) }) => HubStatus, "status", false, NativeWatch: hub_sync);
            "settings" => ((), ((state, _, _, _, _) { (state.settings().await, None) }) => $crate::Settings, "settings", false, NativeWatch: settings_sync);
            "hub-machines" => ((), ((state, caller, input, _, _) { (hub_machines(state, caller, input).await?, None) }), "machines", false);
            "providers" => ((), ((state, _, _, _, _) { (state.configured_providers().await, None) }), "providers", false);
            "provider.receipt" => (ProviderReceiptQuery, ((state, caller, input, _, _) { (provider_receipt(state, caller, input).await?, None) }) => ProviderOperationReceipt, "receipt", false);
            "preview.feedback.source" => (PreviewSourceQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_source(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewSourceInfo, "source", false # true);
            "preview.feedback.draft" => (PreviewDraftQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_draft(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewFeedbackDraft, "draft", false # true);
            "preview.feedback.list" => (PreviewSourceQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_list(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => Vec<PreviewFeedbackSummary>, "feedback", false);
            "preview.feedback.receipt" => (PreviewReceiptQuery, ((state, caller, input, _, peer) { (crate::preview_feedback::read_receipt(state, caller, input, peer).await.map_err(super::bad_request)?, None) }) => PreviewFeedbackRecord, "feedback", false);
            "session.creationReceipt" => (SessionCreateArgs, ((state, caller, input, _, _) { (session_creation_receipt(state, caller, input).await?, None) }), "receipt", false);
            "workspace-list" => ((), ((state, _, _, _, _) { (state.workspaces.confirmed_list().await.map_err(protocol_failure)?, None) }), "workspaces", false; &[("", &["/id"])]);
            "session.summary" => (SessionQuery, ((state, _, input, bound, _) {
                let (revision, summary) = state.sessions.summary_source().confirmed_read(|_| {
                    state.sessions.metadata_summary(&input.session_id, bound)
                }).await;
                let summary = summary.map_err(protocol_failure)?;
                let (_, version) = crate::session::manager::summary_version(&summary).map_err(protocol_failure)?;
                (summary, Some(serde_json::json!([revision, version])))
            }) => SessionSummary, "summary", false, SessionWatch: session);
            "session.history" => (HistoryQuery, ((state, _, input, bound, _) { session_read(state, input, bound).await? }), "snapshot", true; &[("items", &["/id"]), ("rounds", &["/roundId"])]);
            "session.components" => (SessionQuery, ((state, _, input, _, _) { (super::session_components(state, input.session_id.as_str()).await.map_err(protocol_failure)?, None) }), "components", true);
            "round.trunk.read" => (TrunksQuery, ((state, _, input, _, _) { (state.sessions.round_trunks(input.session_id.as_str(), input.refs.as_slice()).await.map_err(protocol_failure)?, None) }), "trunks", true; &[("", &["/summary/index"])]);
            "session.importList" => (ImportQuery, ((state, caller, input, _, _) { (session_import_candidates(state, caller, input).await?, None) }), "listing", true; &[("sources", &["/agentId"])]);
            "workspace.sessionCounts" => (WorkspaceQuery, ((state, _, input, _, _) { (state.sessions.session_counts(input.workspace_id.as_str()).await.map_err(protocol_failure)?, None) }) => $crate::SessionCounts, "counts", false, NativeWatch: session_catalog);
            "session.drafts" => (SessionQuery, ((state, _, input, bound, _) { (state.sessions.drafts(&input.session_id, bound).await.map_err(protocol_failure)?, None) }) => Vec<$crate::SessionDraftRow>, "drafts", true, SessionWatch: session; &[("", &["/id"])]);
            "session.previewAnnotations.get" => (SessionQuery, ((state, _, input, bound, _) { (state.sessions.preview_annotations(&input.session_id, bound).await.map_err(protocol_failure)?, None) }) => PreviewReviewDraft, "review", true, SessionWatch: session; &[("annotations", &["/id"])]);
            "round.trunk.list" => ($crate::RoundLayerQuery, ((state, _, input, bound, _) { (state.sessions.read_round_layer(&input.session_id, bound, input.round_id.as_deref(), input.cursor.as_deref(), input.limit).await.map_err(protocol_failure)?, None) }) => Option<$crate::RoundLayer>, "layer", true, SessionWatch: session; &[("trunks", &["/index"])], debounce: 125);
            "session.page" => (SessionPagesQuery, ((state, caller, input, _, _) { (session_pages(state, caller, input).await?, None) }), "pages", false);
            "session.changes" => (SessionChangesQuery, ((state, caller, input, _, _) { (session_changes(state, caller, input).await?, None) }), "changes", false);
            "space-children" => (WorkspaceQuery, ((state, caller, input, _, _) { (space_children(state, caller, input).await?, None) }), "children", false);
            "agentSpace.changePlan" => (AgentSpacePlanQuery, ((state, caller, input, _, _) { (agent_space_change_plan(state, caller, input).await?, None) }), "plan", false);
            "agentSpace.receipt" => (AgentSpaceReceiptQuery, ((state, caller, input, _, _) { (agent_space_receipt(state, caller, input).await?, None) }) => Option<WorkspaceInfo>, "receipt", false);
            "speech.runtime.probe" => ((), ((state, _, _, _, _) { (state.probe_speech_runtime().await, None) }), "status", false);
            "speech-capabilities" => ((), ((state, _, _, _, _) { (state.speech_capabilities().await, None) }), "capabilities", false);
            "agent-logs" => (AgentLogQuery, ((state, caller, input, _, _) { (agent_logs(state, caller, input).await?, None) }), "lines", true);
            "caller.authority" => ((), ((_, caller, _, _, _) { (caller.authority(), None) }), "authority", false);
            "diagnostics.snapshot" => ((), ((state, caller, input, _, _) { (diagnostics(state, caller, input).await?, None) }) => SupportDiagnostics, "diagnostics", false);
            "log.tail" => (LogQuery, ((state, caller, input, _, _) { (log_tail(state, caller, input).await?, None) }), "log", false);
            "directory.list" => (DirectoryQuery, ((state, caller, input, _, _) { (directory_list(state, caller, input).await?, None) }), "directory", false);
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
            "agentSpace.configure" => (AgentSpaceConfigure, AgentSpaceConfigureArgs, configure_agent_space, "actionId", true => WorkspaceInfo);
            "session.create" => (SessionCreate, Box<SessionCreateArgs>, create_session, "creationId", false => SessionSummary);
            "device.invite" => (DeviceInvite, Option<serde_json::Value>, device_invite, "", false => DeviceInvite);
            "device.claim" => (DeviceClaim, DeviceClaimArgs, device_claim, "", false => DeviceCredential);
            "device.revoke" => (DeviceRevoke, DeviceRevokeArgs, device_revoke, "", false => ());
            "fileAccess.configure" => (FileAccessConfigure, FileAccessConfigureArgs, configure_file_access, "", true => FileAccessInfo);
            "client.debug" => (ClientDebug, ClientDebugRequest, debug_client, "", false => ClientDebugValue);
            "access.request" => (AccessRequest, AccessRequestArgs, request_access, "", false => AccessSetupResult);
            "device.remote" => (DeviceRemote, DeviceRemoteChange, device_remote, "", false => ());
            "provider.operation" => (ProviderOperation, ProviderOperationArgs, provider_operation, "actionId", false => ProviderOperationReceipt);
            "settings.provider" => (SettingsProvider, ProviderSettingsChange, settings_provider, "", false => ());
            "settings.setAgentPreferences" => (SettingsSetAgentPreferences, AgentSelectionPreferences, (write set_agent_preferences), "", false => ());
            "update.check" => (UpdateCheck, UpdateComponent, check_update, "", false => UpdateStatus);
            "update.download" => (UpdateDownload, (), apply_update, "", false => ());
            "hub.pair" => (HubPair, HubEnrollment, (ready super::ready_hub => pair, super::enrollment_error, hub_url.as_str, display_name), "", false => HubStatus);
            "hub.trial" => (HubTrial, HubEnrollment, (ready super::ready_hub => trial, super::enrollment_error, hub_url.as_str, display_name), "", false => HubClaimResult);
            "hub.claimLink" => (HubClaimLink, (), (ready super::ready_hub => claim_link, protocol_failure), "", false => HubClaimResult);
            "hub.connect" => (HubConnect, HubConnectionTarget, (ready super::ready_hub => connect, protocol_failure, machine_id.as_str), "", false => HubTicket);
            "hub.unpair" => (HubUnpair, (), unpair_hub, "", false => HubStatus);
            "process.serviceStop" => (ProcessServiceStop, ProcessServiceStopArgs, (delegate crate::dataplane::service_preview::stop_registered => protocol_failure, workspace_id.as_str, entry_path.as_str, run_id.as_str), "", false => ());
            "process.stop" => (ProcessStop, ProcessStopArgs, stop_process, "", false => ());
            "session.interrupt" => (SessionInterrupt, SessionQuery, (sessions interrupt, session_id.as_str), "", false => ());
            "session.fork" => (SessionFork, Box<ForkArgs>, (delegate super::fork_session => protocol_failure, source, destination), "", false => SessionSummary);
            "session.import" => (SessionImport, SessionImportArgs, import_session, "", false => SessionSummary);
            "session.close" => (SessionClose, SessionQuery, (sessions close, session_id.as_str), "", false => ());
            "session.delete" => (SessionDelete, SessionQuery, (sessions delete, session_id.as_str), "", false => ());
            "session.drafts.edit" => (SessionDraftsEdit, SessionDraftsArgs, (sessions edit_drafts, session_id.as_str, change), "", false => ());
            "preview.feedback.write" => (PreviewFeedback, Box<PreviewFeedbackRequest>, preview_feedback, "", false [preview] => PreviewFeedbackResponse);
            "session.previewAnnotations.edit" => (SessionPreviewAnnotationsEdit, SessionPreviewEditArgs, edit_preview_annotations, "", true => ());
            "session.artifact.begin" => (SessionArtifactBegin, SessionArtifactBegin, (artifact begin_artifact, files, metadata), "", false => SessionArtifactUpload);
            "session.artifact.finish" => (SessionArtifactFinish, SessionArtifactKey, (artifact finish_artifact, upload_id.as_str), "", false => SessionArtifactBundle);
            "session.artifact.abort" => (SessionArtifactAbort, SessionArtifactKey, (artifact abort_artifact, upload_id.as_str), "", false => ());
            "session.configure" => (SessionConfigure, SessionRuntimeArgs, configure_session_runtime, "", false => Option<SessionSummary>);
            "session.route" => (SessionRoute, SessionRouteArgs, route_session, "", false => SessionSummary);
            "session.switchAgent" => (SessionSwitchAgent, SessionSwitchAgentArgs, (delegate super::switch_agent => std::convert::identity, session_id.as_str, target), "", false => SessionSummary);
            "session.updateMeta" => (SessionUpdateMeta, SessionMetaUpdateArgs, (sessions update_meta, session_id.as_str, change), "", false => SessionSummary);
            "workspace.open" => (WorkspaceOpen, WorkspaceOpenArgs, (workspaces open_with_children, root.as_ref), "", false => WorkspaceInfo);
            "workspace.addRoot" => (WorkspaceAddRoot, WorkspaceAddRootArgs, (workspaces add_root, workspace_id.as_str, root.as_ref), "", false => WorkspaceInfo);
            "workspace.rename" => (WorkspaceRename, WorkspaceRenameArgs, (workspaces rename @ bad_request, workspace_id.as_str, name.as_str), "", false => WorkspaceInfo);
            "workspace.lifecycle" => (WorkspaceLifecycle, WorkspaceLifecycleArgs, workspace_lifecycle, "", false => Vec<String>);
            "agent.refresh" => (AgentRefresh, (), refresh_agents, "", false => ());
            "agent.action" => (AgentAction, AgentActionArgs, (agent run_action, action_id.as_str), "", false => ());
            "agent.restart" => (AgentRestart, AgentRestartArgs, restart_agent, "", false => ());
            "agent.test" => (AgentTest, AgentTestArgs, (agent test, live), "", false => AgentTestResult);
            "agent.requestAnswer" => (AgentRequestAnswer, AgentRequestAnswerArgs, answer_agent_request, "", false => ());
            "session.ask" => (SessionAsk, SessionQuestionArgs, ask_session_question, "", false => ());
            "session.respondPermission" => (SessionRespondPermission, PermissionAnswerArgs, answer_session_permission, "", false => ());
            "session.send" => (SessionSend, Box<SessionSendArgs>, send_session_input, "messageId", false => ());
            "file.edit" => (FileEdit, FileMutationArgs, edit_workspace_files, "", false => ());
            "git.commit" => (GitCommit, GitCommitArgs, commit_workspace, "", false => String);
            "directory.mkdir" => (DirectoryMkdir, DirectoryMkdirArgs, create_directory, "", false => ());
            "speech.settings.setQwen3" => (SpeechPreferences, SpeechPreferences, (write set_qwen3_speech), "", false => ());
            "speech.runtime.configure" => (SpeechRuntimeConfigure, SpeechRuntimeChange, (write configure_speech_runtime), "", false, Loopback "语音 runtime 只能由这台电脑上的本地用户注册或移除" => SpeechCapabilities);
            "speech.feedback.record" => (SpeechFeedbackRecord, Box<SpeechSelection>, record_speech_feedback, "", false => SpeechFeedbackReceipt);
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
        for scope in ["agents", "settings", "session.drafts", "round.trunk.list"] {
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
