use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{SequencedEvent, SessionSnapshot};

pub const LIVE_METHOD: &str = "live";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct LiveOpen {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number", optional)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub expand_last_round: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub recent_rounds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum LiveFrame {
    Checkpoint {
        snapshot: Box<SessionSnapshot>,
        replayed: Vec<SequencedEvent>,
        reset: bool,
    },
    Event {
        event: Box<SequencedEvent>,
    },
    Gap {
        #[ts(type = "number")]
        missed: u64,
    },
}
