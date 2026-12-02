use serde::{Deserialize, Serialize};
use ts_rs::TS;

pub const LIVE_METHOD: &str = "live";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct LiveOpen {
    pub session_id: String,
}

/// The session-bound notification emitted by an Agent over its stdio pipe.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLiveEvent {
    pub session_id: String,
    pub event: crate::SessionEvent,
}

impl AgentLiveEvent {
    pub fn terminal_turn(&self) -> Option<&str> {
        match &self.event {
            crate::SessionEvent::TurnCompleted { turn_id, .. }
            | crate::SessionEvent::TurnFailed { turn_id, .. }
            | crate::SessionEvent::TurnCanceled { turn_id } => Some(turn_id),
            _ => None,
        }
    }
}
