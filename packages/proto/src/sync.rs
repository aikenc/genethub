//! Business-independent, source-owned state exchange.
use serde::{Deserialize, Serialize};
use ts_rs::TS;

pub const SYNC_METHOD: &str = "sync";
pub const MAX_SYNC_MESSAGE_BYTES: usize = 2_900_000;
/// One-shot history reads can use the CLI's existing reply byte budget.
pub const MAX_SYNC_READ_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct SyncRead {
    pub scope: String,
    #[serde(default)]
    #[ts(type = "unknown", optional)]
    pub query: Option<serde_json::Value>,
    pub watch: bool,
    pub known: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub known_items: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "op", rename_all = "camelCase")]
#[ts(export, export_to = "index.ts", tag = "op", rename_all = "camelCase")]
pub enum SyncOp {
    Put {
        key: String,
        #[ts(type = "unknown")]
        value: serde_json::Value,
    },
    Remove {
        key: String,
    },
}

/// Each stream starts with a snapshot, an equal-version confirmation, or a
/// repair of the advertised cached keys. A message with complete=false has
/// more parts. Updates require the last confirmed base_version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
#[ts(export, export_to = "index.ts", concrete(Token = String, Operations = Vec<SyncOp>))]
pub struct SyncBatch<Token = String, Operations = Vec<SyncOp>> {
    pub version: Token,
    #[serde(default)]
    #[ts(optional)]
    pub base_version: Option<Token>,
    pub reset: bool,
    pub complete: bool,
    pub ops: Operations,
}
