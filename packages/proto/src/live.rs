use serde::{Deserialize, Serialize};
use ts_rs::TS;

pub const LIVE_METHOD: &str = "live";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct LiveOpen {
    pub session_id: String,
}
