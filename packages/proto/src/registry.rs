//! Wire names and dispatch modes owned by the sync protocol.

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, serde::Serialize)]
pub enum ObservedSessionView {
    Drafts,
    Annotations,
    LatestRound,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ViewMode {
    FileTree,
    Git,
    Directory,
    NativeRead,
    NativeWatch,
    SessionWatch(ObservedSessionView),
    Processes,
}

pub struct ViewRegistration {
    pub scope: &'static str,
    pub mode: ViewMode,
    pub object: Option<(&'static str, bool)>,
    pub human_only: bool,
}

macro_rules! view {
    ($scope:literal, $mode:expr) => {
        ViewRegistration {
            scope: $scope,
            mode: $mode,
            object: None,
            human_only: false,
        }
    };
}

use ViewMode::*;
const VIEWS: &[ViewRegistration] = &[
    view!("file-tree", FileTree),
    view!("git-status", Git),
    view!("directory", Directory),
];

/// One registration supplies the query type, data source and wire object key.
#[macro_export]
macro_rules! native_sync_views {
    ($register:ident) => {
        $register! {
            "agents" => ((), agents => Vec<$crate::AgentInfo>, "agents", false, NativeWatch: agent_sync; &[("", &["/id"])]);
            "agent-requests" => ((), (registry.requests) => Vec<$crate::AgentUserRequest>, "requests", false, NativeWatch: registry.request_sync.view @ true; &[("", &["/agentId", "/id"])]);
            "devices" => ((), devices => DeviceInventory, "inventory", false, NativeWatch: devices.projection; &[("devices", &["/id"])]);
            "processes" => (Option<WorkspaceQuery>, processes => Vec<BackgroundProcess>, "processes", false, Processes: processes.projection; PROCESS_ROWS);
            "access" => ((), access, "access", false);
            "file-access" => ((), (config file_access::info) => FileAccessInfo, "fileAccess", false, NativeWatch: workspaces.projection);
            "hub-status" => ((), hub_status_view => HubStatus, "status", false, NativeWatch: hub_sync);
            "settings" => ((), (await settings) => $crate::Settings, "settings", false, NativeWatch: settings_sync);
            "update" => ((), (updates.state) => UpdateDownload, "download", false, NativeWatch: updates.projection);
            "hub-machines" => ((), hub_machines, "machines", false);
            "providers" => ((), (await configured_providers), "providers", false);
            "session.creationReceipt" => (SessionCreateArgs, session_creation_receipt, "receipt", false);
            "workspace-list" => ((), (await workspaces.list), "workspaces", false; &[("", &["/id"])]);
            "session.summary" => (SessionQuery, (session metadata_summary), "summary", false);
            "session.history" => (SnapshotQuery, session_snapshot, "snapshot", true; &[("items", &["/id"]), ("rounds", &["/roundId"])]);
            "session.components" => (HistoryQuery, history_components, "components", true);
            "session.inspect" => (HistoryQuery, history_inspect, "inspection", true);
            "session.narrative" => (HistoryQuery, history_narrative, "page", true; &[("items", &["/id"])]);
            "session.rounds" => (HistoryQuery, history_rounds, "page", true; &[("rounds", &["/roundId"])]);
            "session.context" => (HistoryQuery, history_context, "context", true);
            "round.trunk.read" => (TrunksQuery, round_trunks, "trunks", true; &[("", &["/summary/index"])]);
            "session.importList" => (ImportQuery, session_import_candidates, "listing", true; &[("sources", &["/agentId"])]);
            "workspace.sessionCounts" => (WorkspaceQuery, session_counts, "counts", false);
            "session.drafts" => (SessionQuery, (session drafts) => Vec<SessionDraft>, "drafts", true, SessionWatch: Drafts; &[("", &["/id"])]);
            "session.previewAnnotations.get" => (SessionQuery, (session preview_annotations) => PreviewReviewDraft, "review", true, SessionWatch: Annotations; &[("annotations", &["/id"])]);
            "round.trunk.list" => (RoundLayerQuery, round_layer, "layer", true; &[("trunks", &["/index"])]);
            "round.latest" => (SessionQuery, (session observed_latest_round) => Option<$crate::RoundLayer>, "layer", true, SessionWatch: LatestRound; &[("trunks", &["/index"])]);
            "session.page" => (SessionPagesQuery, session_pages, "pages", false);
            "session.changes" => (SessionChangesQuery, session_changes, "changes", false);
            "space-children" => (WorkspaceQuery, space_children, "children", false);
            "agentSpace.changePlan" => (AgentSpacePlanQuery, agent_space_change_plan, "plan", false);
            "agentSpace.receipt" => (AgentSpaceReceiptQuery, agent_space_receipt => Option<WorkspaceInfo>, "receipt", false);
            "speech.runtime.probe" => ((), speech_runtime_probe, "status", false);
            "speech-capabilities" => ((), (await speech_capabilities), "capabilities", false);
            "agent-logs" => (AgentLogQuery, agent_logs, "lines", true);
            "caller.authority" => ((), caller_authority, "authority", false);
            "diagnostics.snapshot" => ((), diagnostics => SupportDiagnostics, "diagnostics", false);
            "log.tail" => (LogQuery, log_tail, "log", false);
            "directory.list" => (DirectoryQuery, directory_list, "directory", false);
            "speech.context.preview" => (SpeechContextQuery, speech_context, "context", false);
        }
    };
}

macro_rules! native_mode {
    () => {
        NativeRead
    };
    (SessionWatch: $view:ident) => {
        SessionWatch(ObservedSessionView::$view)
    };
    ($mode:ident: $($source:ident).+) => {
        $mode
    };
}

macro_rules! registrations {
    ($($scope:literal => ($query:ty, $handler:tt $(=> $output:ty)?, $key:literal, $bulk:literal $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)?);)+) => {
        const NATIVE_READS: &[ViewRegistration] = &[$(ViewRegistration {
            scope: $scope, mode: native_mode!($($mode: $($source).+)?), object: Some(($key, $bulk)), human_only: false $(|| $human)?,
        },)+];
    };
}
native_sync_views!(registrations);

pub fn view_registration(scope: &str) -> Option<&'static ViewRegistration> {
    VIEWS
        .iter()
        .chain(NATIVE_READS)
        .find(|view| view.scope == scope)
}

impl ViewRegistration {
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
            "session.create" => (SessionCreate, Box<SessionCreateArgs>, create_session, "creationId", false);
            "device.invite" => (DeviceInvite, Option<serde_json::Value>, device_invite, "", false => DeviceInvite);
            "device.claim" => (DeviceClaim, DeviceClaimArgs, device_claim, "", false => DeviceCredential);
            "device.revoke" => (DeviceRevoke, DeviceRevokeArgs, device_revoke, "", false => ());
            "fileAccess.configure" => (FileAccessConfigure, FileAccessConfigureArgs, configure_file_access, "", true => ());
            "client.debug" => (ClientDebug, ClientDebugRequest, debug_client, "", false => ClientDebugValue);
            "access.request" => (AccessRequest, AccessRequestArgs, request_access, "", false => AccessSetupResult);
            "device.remote" => (DeviceRemote, DeviceRemoteChange, device_remote, "", false => ());
            "provider.operation" => (ProviderOperation, ProviderOperationArgs, provider_operation, "actionId", false => ProviderOperationReceipt);
            "settings.provider" => (SettingsProvider, ProviderSettingsChange, settings_provider, "", false => ());
            "settings.setAgentPreferences" => (SettingsSetAgentPreferences, AgentSelectionPreferences, set_agent_preferences, "", false => ());
            "update.check" => (UpdateCheck, UpdateComponent, check_update, "", false => UpdateStatus);
            "update.download" => (UpdateDownload, (), apply_update, "", false => ());
            "update.dismiss" => (UpdateDismiss, (), dismiss_update, "", false => ());
            "hub.pair" => (HubPair, HubEnrollment, pair_hub, "", false => HubStatus);
            "hub.trial" => (HubTrial, HubEnrollment, trial_hub, "", false => HubClaimResult);
            "hub.claimLink" => (HubClaimLink, (), hub_claim_link, "", false => HubClaimResult);
            "hub.connect" => (HubConnect, HubConnectionTarget, connect_hub, "", false => HubTicket);
            "hub.unpair" => (HubUnpair, (), unpair_hub, "", false => HubStatus);
            "process.serviceStop" => (ProcessServiceStop, ProcessServiceStopArgs, stop_service, "", false => ());
            "process.stop" => (ProcessStop, ProcessStopArgs, stop_process, "", false => ());
            "session.interrupt" => (SessionInterrupt, SessionQuery, interrupt_session, "", false => ());
            "session.fork" => (SessionFork, Box<ForkArgs>, fork_from_source, "", false => SessionSummary);
            "session.import" => (SessionImport, SessionImportArgs, import_session, "", false => SessionSummary);
            "session.close" => (SessionClose, SessionQuery, close_session, "", false => ());
            "session.delete" => (SessionDelete, SessionQuery, delete_session, "", false => ());
            "session.drafts.replace" => (SessionDraftsReplace, SessionDraftsArgs, replace_session_drafts, "", false => ());
            "preview.feedback" => (PreviewFeedback, Box<PreviewFeedbackRequest>, preview_feedback, "", false [preview] => PreviewFeedbackResponse);
            "session.previewAnnotations.edit" => (SessionPreviewAnnotationsEdit, SessionPreviewEditArgs, edit_preview_annotations, "", true => ());
            "session.artifact.begin" => (SessionArtifactBegin, SessionArtifactBegin, begin_artifact, "", false => SessionArtifactUpload);
            "session.artifact.finish" => (SessionArtifactFinish, SessionArtifactKey, finish_artifact, "", false => SessionArtifactBundle);
            "session.artifact.abort" => (SessionArtifactAbort, SessionArtifactKey, abort_artifact, "", false => ());
            "session.configure" => (SessionConfigure, SessionRuntimeArgs, configure_session_runtime, "", false => Option<SessionSummary>);
            "session.route" => (SessionRoute, SessionRouteArgs, route_session, "", false => SessionSummary);
            "session.switchAgent" => (SessionSwitchAgent, SessionSwitchAgentArgs, switch_session_agent, "", false => SessionSummary);
            "session.updateMeta" => (SessionUpdateMeta, SessionMetaUpdateArgs, update_session_meta, "", false => SessionSummary);
            "workspace.open" => (WorkspaceOpen, WorkspaceOpenArgs, open_workspace, "", false => WorkspaceInfo);
            "workspace.addRoot" => (WorkspaceAddRoot, WorkspaceAddRootArgs, add_workspace_root, "", false => WorkspaceInfo);
            "workspace.rename" => (WorkspaceRename, WorkspaceRenameArgs, rename_workspace, "", false => WorkspaceInfo);
            "workspace.lifecycle" => (WorkspaceLifecycle, WorkspaceLifecycleArgs, workspace_lifecycle, "", false => ());
            "agent.refresh" => (AgentRefresh, (), refresh_agents, "", false => ());
            "agent.action" => (AgentAction, AgentActionArgs, run_agent_action, "", false => ());
            "agent.restart" => (AgentRestart, AgentRestartArgs, restart_agent, "", false => ());
            "agent.test" => (AgentTest, AgentTestArgs, run_agent_test, "", false => AgentTestResult);
            "agent.requestAnswer" => (AgentRequestAnswer, AgentRequestAnswerArgs, answer_agent_request, "", false => ());
            "session.ask" => (SessionAsk, SessionQuestionArgs, ask_session_question, "", false => ());
            "session.respondPermission" => (SessionRespondPermission, PermissionAnswerArgs, answer_session_permission, "", false => ());
            "session.send" => (SessionSend, Box<SessionSendArgs>, send_session_input, "messageId", false => ());
            "file.edit" => (FileEdit, FileMutationArgs, edit_workspace_files, "", false => ());
            "git.commit" => (GitCommit, GitCommitArgs, commit_workspace, "", false => String);
            "directory.mkdir" => (DirectoryMkdir, DirectoryMkdirArgs, create_directory, "", false => ());
            "speech.settings.setQwen3" => (SpeechPreferences, SpeechPreferences, configure_speech_preferences, "", false => ());
            "speech.runtime.configure" => (SpeechRuntimeConfigure, SpeechRuntimeChange, configure_speech_runtime, "", false, Loopback "语音 runtime 只能由这台电脑上的本地用户注册或移除" => SpeechCapabilities);
            "speech.feedback.record" => (SpeechFeedbackRecord, Box<SpeechSelection>, record_speech_feedback, "", false => SpeechFeedbackReceipt);
        }
    };
}

#[cfg(test)]
macro_rules! result_name {
    ($name:literal, $output:ty) => {
        $name
    };
}

macro_rules! register_actions {
    ($($name:literal => ($variant:ident, $args:ty, $handler:ident, $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? $(=> $output:ty)?);)+) => {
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

        #[cfg(test)]
        const RESULT_ACTIONS: &[&str] = &[$($(result_name!($name, $output),)?)+];

        const NATIVE_ACTIONS: &[(&str, &str, bool)] = &[$(($name, $receipt, $guard),)+];
    }
}
use crate::{
    AccessRequestArgs, AgentActionArgs, AgentRequestAnswerArgs, AgentRestartArgs, AgentSelectionPreferences, AgentSpaceConfigureArgs, AgentTestArgs, ClientDebugRequest, DeviceClaimArgs, DeviceRemoteChange,
    DeviceRevokeArgs, DirectoryMkdirArgs, FileAccessConfigureArgs, FileMutationArgs, ForkArgs, GitCommitArgs, HubConnectionTarget, HubEnrollment,
    PermissionAnswerArgs, PreviewFeedbackRequest, ProcessServiceStopArgs, ProcessStopArgs, ProviderOperationArgs, ProviderSettingsChange,
    SessionArtifactBegin, SessionArtifactKey, SessionCreateArgs, SessionDraftsArgs, SessionImportArgs, SessionMetaUpdateArgs, SessionPreviewEditArgs, SessionQuestionArgs, SessionQuery, SessionRouteArgs, SessionRuntimeArgs, SessionSendArgs,
    SessionSwitchAgentArgs, SpeechPreferences, SpeechRuntimeChange, SpeechSelection, UpdateComponent, WorkspaceAddRootArgs,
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
    fn export_registered_types() {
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
                    types.visit::<$query>();
                    types.visit::<$value>();
                    format!("  {scope:?}: {{ query: {query}; value: {value} }};", scope = $scope,
                        query = <$query as TS>::name(), value = <$value as TS>::name())
                },)?)+]
            };
        }
        macro_rules! actions {
            ($($name:literal => ($variant:ident, $args:ty, $handler:ident, $receipt:literal, $guard:literal $(, $transport:ident $denial:literal)? $([$scope:ident])? $(=> $output:ty)?);)+) => {
                vec![$($({
                    types.visit::<$output>();
                    format!("  {:?}: {};", $name, <$output as TS>::name())
                },)?)+]
            };
        }
        let views = native_sync_views!(views).join("\n");
        let results = native_sync_actions!(actions).join("\n");
        let raw_scopes = VIEWS.iter().filter(|view| view.object.is_none())
            .map(|view| format!("{:?}", view.scope)).collect::<Vec<_>>().join(" | ");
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
        for view in VIEWS.iter().chain(NATIVE_READS) {
            assert!(scopes.insert(view.scope), "duplicate scope {}", view.scope);
            if let Some((key, _)) = view.object {
                native_keys.insert(view.scope, key);
            }
            if view.bulk_read() {
                bulk_reads.push(view.scope);
            }
        }
        let routes = serde_json::json!({
            "webProtocol": crate::WEB_PROTOCOL_VERSION,
            "scopes": scopes, "bulkReads": bulk_reads, "nativeKeys": native_keys,
            "call": {
                "subjects": CALL_SUBJECTS,
                "resultActions": RESULT_ACTIONS,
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
