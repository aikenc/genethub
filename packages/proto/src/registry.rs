//! Wire names and dispatch modes owned by the sync protocol.

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ViewMode {
    Read,
    History,
    FileTree,
    Git,
    Directory,
    Agents,
    AgentLogs,
    AgentRequests,
    Processes,
    Update,
    HubStatus,
    Devices,
    Settings,
}

pub struct ViewRegistration {
    pub scope: &'static str,
    pub mode: ViewMode,
    pub reads: &'static [&'static str],
}

macro_rules! view {
    ($scope:literal, $mode:expr $(, $read:literal)*) => {
        ViewRegistration { scope: $scope, mode: $mode, reads: &[$($read),*] }
    };
}

use ViewMode::*;
const VIEWS: &[ViewRegistration] = &[
    view!("agents", Agents, "agent.list"),
    view!("agent-logs", AgentLogs),
    view!("agent-requests", AgentRequests, "agent.requests"),
    view!("workspace-list", Read, "workspace.list"),
    view!("providers", Read, "provider.list"),
    view!("access", Read, "access.list"),
    view!("file-access", Read, "fileAccess.list"),
    view!("speech-capabilities", Read, "speech.capabilities"),
    view!("space-children", Read, "agentSpace.children"),
    view!("file-tree", FileTree),
    view!("git-status", Git),
    view!("hub-status", HubStatus, "hub.status"),
    view!("hub-machines", Read, "hub.machines"),
    view!("devices", Devices, "device.list"),
    view!(
        "processes",
        Processes,
        "process.list",
        "process.workspaceList"
    ),
    view!("settings", Settings, "settings.get"),
    view!("session-pages", Read, "session.page"),
    view!("session-list", Read, "session.list"),
    view!("session-changes", Read, "session.changes"),
    view!("session.get", History),
    view!("session.drafts", History),
    view!("session.previewAnnotations.get", History),
    view!("session.components", History),
    view!("session.inspect", History),
    view!("session.narrative", History),
    view!("session.rounds", History),
    view!("session.context", History),
    view!("round.trunk.list", History),
    view!("round.trunk.get", History),
    view!("round.trunk.batchGet", History),
    view!("directory", Directory),
    view!("update", Update),
];

pub fn view_registration(scope: &str) -> Option<&'static ViewRegistration> {
    VIEWS.iter().find(|view| view.scope == scope)
}

impl ViewMode {
    pub fn bulk_read(self) -> bool {
        matches!(self, History | AgentLogs)
    }
}

pub fn is_session_view(scope: &str) -> bool {
    view_registration(scope).is_some_and(|view| matches!(view.mode, History))
}

pub fn view_scope(name: &str) -> Option<&'static str> {
    VIEWS
        .iter()
        .find(|view| {
            view.reads.contains(&name) || (matches!(view.mode, History) && view.scope == name)
        })
        .map(|view| view.scope)
}

pub(crate) const CALL_SUBJECTS: &[(&str, &str)] = &[
    ("sessionId", "session"),
    ("workspaceId", "workspace"),
    ("agentId", "agent"),
    ("deviceId", "device"),
    ("ptyId", "pty"),
];
pub(crate) const CALL_GUARDS: &[&str] = &[
    "agentSpace.configure",
    "agentSpace.changePlan",
    "fileAccess.configure",
    "session.previewAnnotations.upsert",
    "session.previewAnnotations.remove",
];
pub(crate) const CALL_RECEIPTS: &[(&str, &str)] = &[
    ("session.create", "creationId"),
    ("session.send", "messageId"),
    ("agentSpace.configure", "actionId"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, path::PathBuf};

    #[test]
    fn export_bindings_sync_registry() {
        let mut reads = BTreeMap::new();
        let mut query_reads = BTreeMap::new();
        let mut history = Vec::new();
        let mut bulk_reads = Vec::new();
        let mut scopes = std::collections::BTreeSet::new();
        for view in VIEWS {
            assert!(scopes.insert(view.scope), "duplicate scope {}", view.scope);
            if view.mode.bulk_read() {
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
            if let Some(&request) = view.reads.get(1) {
                query_reads.insert(view.scope, request);
            }
        }
        assert!(history.iter().all(|scope| !reads.contains_key(scope)));
        let routes = serde_json::json!({
            "webProtocol": crate::WEB_PROTOCOL_VERSION,
            "scopes": scopes, "reads": reads, "queryReads": query_reads, "history": history, "bulkReads": bulk_reads,
            "call": {
                "subjects": CALL_SUBJECTS, "guards": CALL_GUARDS,
                "receipts": CALL_RECEIPTS.iter().copied().collect::<BTreeMap<_, _>>(),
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
