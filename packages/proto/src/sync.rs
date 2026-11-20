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
    Patch {
        key: String,
        edits: Vec<SyncEdit>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "op", rename_all = "camelCase")]
#[ts(export, export_to = "index.ts", tag = "op", rename_all = "camelCase")]
pub enum SyncEdit {
    Put {
        path: Vec<String>,
        #[ts(type = "unknown")]
        value: serde_json::Value,
    },
    Remove {
        path: Vec<String>,
    },
}

/// Each stream starts with a snapshot, an equal-version confirmation, or a
/// repair of the advertised cached keys. A message with complete=false has
/// more parts. Field edits on updates require the last applied base_version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct SyncBatch {
    pub version: String,
    #[serde(default)]
    #[ts(optional)]
    pub base_version: Option<String>,
    pub reset: bool,
    pub complete: bool,
    pub ops: Vec<SyncOp>,
}
