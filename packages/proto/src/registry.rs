//! Wire names and dispatch modes owned by the sync protocol.

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, serde::Serialize)]
pub enum ObservedSessionView {
    Drafts,
    Annotations,
    LatestRound,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ViewMode {
    Read,
    History,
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
    pub reads: &'static [&'static str],
    pub object: Option<(&'static str, bool)>,
    pub human_only: bool,
}

macro_rules! view {
    ($scope:literal, $mode:expr $(, $read:literal)*) => {
        ViewRegistration { scope: $scope, mode: $mode, reads: &[$($read),*], object: None, human_only: false }
    };
}

use ViewMode::*;
const VIEWS: &[ViewRegistration] = &[
    view!("workspace-list", Read, "workspace.list"),
    view!("file-tree", FileTree),
    view!("git-status", Git),
    view!("session.get", History),
    view!("round.trunk.list", History),
    view!("directory", Directory),
];

/// One registration supplies the query type, data source and wire object key.
#[macro_export]
macro_rules! native_sync_views {
    ($register:ident) => {
        $register! {
            "agents" => ((), agents, "agents", false, NativeWatch: agent_sync; &[("", &["/id"])]);
            "agent-requests" => ((), agent_requests, "requests", false, NativeWatch: registry.request_sync.view @ true; &[("", &["/agentId", "/id"])]);
            "devices" => ((), devices, "inventory", false, NativeWatch: devices.projection; &[("devices", &["/id"])]);
            "processes" => (Option<WorkspaceQuery>, processes, "processes", false, Processes: processes.projection; PROCESS_ROWS);
            "access" => ((), access, "access", false);
            "file-access" => ((), file_access, "fileAccess", false);
            "hub-status" => ((), hub_status_view, "status", false, NativeWatch: hub_sync);
            "settings" => ((), settings, "settings", false, NativeWatch: settings_sync);
            "update" => ((), update, "download", false, NativeWatch: updates.projection);
            "hub-machines" => ((), hub_machines, "machines", false);
            "providers" => ((), providers, "providers", false);
            "session.creationReceipt" => (SessionCreateArgs, session_creation_receipt, "receipt", false);
            "session.components" => (HistoryQuery, history_components, "components", true);
            "session.inspect" => (HistoryQuery, history_inspect, "inspection", true);
            "session.narrative" => (HistoryQuery, history_narrative, "page", true; &[("items", &["/id"])]);
            "session.rounds" => (HistoryQuery, history_rounds, "page", true; &[("rounds", &["/roundId"])]);
            "session.context" => (HistoryQuery, history_context, "context", true);
            "round.trunk.read" => (TrunksQuery, round_trunks, "trunks", true; &[("", &["/summary/index"])]);
            "session.importList" => (ImportQuery, session_import_candidates, "listing", true; &[("sources", &["/agentId"])]);
            "workspace.sessionCounts" => (WorkspaceQuery, session_counts, "counts", false);
            "session.drafts" => (SessionQuery, session_drafts, "drafts", true, SessionWatch: Drafts; &[("", &["/id"])]);
            "session.previewAnnotations.get" => (SessionQuery, preview_annotations, "review", true, SessionWatch: Annotations; &[("annotations", &["/id"])]);
            "session.page" => (SessionPagesQuery, session_pages, "pages", false);
            "session.changes" => (SessionChangesQuery, session_changes, "changes", false);
            "space-children" => (WorkspaceQuery, space_children, "children", false);
            "agentSpace.changePlan" => (AgentSpacePlanQuery, agent_space_change_plan, "plan", false);
            "agentSpace.receipt" => (AgentSpaceReceiptQuery, agent_space_receipt, "receipt", false);
            "speech.runtime.probe" => ((), speech_runtime_probe, "status", false);
            "speech-capabilities" => ((), speech_capabilities, "capabilities", false);
            "agent-logs" => (AgentLogQuery, agent_logs, "lines", true);
            "caller.authority" => ((), caller_authority, "authority", false);
            "diagnostics.snapshot" => ((), diagnostics, "diagnostics", false);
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
    ($($scope:literal => ($query:ty, $handler:ident, $key:literal, $bulk:literal $(, $mode:ident: $($source:ident).+)? $( @ $human:literal)? $(; $rows:expr)?);)+) => {
        const NATIVE_READS: &[ViewRegistration] = &[$(ViewRegistration {
            scope: $scope, mode: native_mode!($($mode: $($source).+)?), reads: &[], object: Some(($key, $bulk)), human_only: false $(|| $human)?,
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
        self.mode == History || self.object.is_some_and(|(_, bulk)| bulk)
    }
}

pub fn view_scope(name: &str) -> Option<&'static str> {
    VIEWS
        .iter()
        .find(|view| {
            view.reads.contains(&name) || (matches!(view.mode, History) && view.scope == name)
        })
        .map(|view| view.scope)
}

/// Registration owns the wire name, typed arguments, handler and durable id.
#[macro_export]
macro_rules! native_sync_actions {
    ($register:ident) => {
        $register! {
            "agentSpace.configure" => (AgentSpaceConfigure, AgentSpaceConfigureArgs, configure_agent_space, "actionId", true);
            "session.create" => (SessionCreate, Box<SessionCreateArgs>, create_session, "creationId", false);
        }
    };
}

macro_rules! register_actions {
    ($($name:literal => ($variant:ident, $args:ty, $handler:ident, $receipt:literal, $guard:literal);)+) => {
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
use crate::{AgentSpaceConfigureArgs, SessionCreateArgs};
native_sync_actions!(register_actions);

pub(crate) fn native_action_receipt(name: &str) -> Option<&'static str> {
    NATIVE_ACTIONS
        .iter()
        .find_map(|&(action, receipt, _)| (action == name).then_some(receipt))
}

pub(crate) fn native_action_guard(name: &str) -> bool {
    NATIVE_ACTIONS
        .iter()
        .any(|&(action, _, guard)| action == name && guard)
}

pub(crate) const CALL_SUBJECTS: &[(&str, &str)] = &[
    ("sessionId", "session"),
    ("workspaceId", "workspace"),
    ("agentId", "agent"),
    ("deviceId", "device"),
    ("ptyId", "pty"),
];
pub(crate) const CALL_GUARDS: &[&str] =
    &["fileAccess.configure", "session.previewAnnotations.edit"];
pub(crate) const CALL_RECEIPTS: &[(&str, &str)] = &[("session.send", "messageId")];

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, path::PathBuf};

    #[test]
    fn export_bindings_sync_registry() {
        let mut reads = BTreeMap::new();
        let mut history = Vec::new();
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
            if matches!(view.mode, History) {
                history.push(view.scope);
            }
            for &request in view.reads {
                assert!(
                    reads.insert(request, view.scope).is_none(),
                    "duplicate read {request}"
                );
            }
        }
        assert!(history.iter().all(|scope| !reads.contains_key(scope)));
        let routes = serde_json::json!({
            "webProtocol": crate::WEB_PROTOCOL_VERSION,
            "scopes": scopes, "reads": reads, "history": history, "bulkReads": bulk_reads, "nativeKeys": native_keys,
            "call": {
                "subjects": CALL_SUBJECTS,
                "guards": CALL_GUARDS.iter().copied().chain(NATIVE_ACTIONS.iter().filter_map(|&(name, _, guard)| guard.then_some(name))).collect::<Vec<_>>(),
                "receipts": CALL_RECEIPTS.iter().copied().chain(NATIVE_ACTIONS.iter().map(|&(name, receipt, _)| (name, receipt))).collect::<BTreeMap<_, _>>(),
                "nativeActions": NATIVE_ACTIONS.iter().map(|(name, _, _)| *name).collect::<Vec<_>>(),
            },
        });
        let dir = std::env::var_os("TS_RS_EXPORT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bindings"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut wire = serde_json::to_string_pretty(&routes).unwrap();
        wire.push('\n');
        std::fs::write(dir.join("sync-registry.json"), wire).unwrap();
    }
}
