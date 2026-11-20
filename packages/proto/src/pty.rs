//! Terminal I/O over one bidirectional exchange per attached terminal.
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::ProtocolError;

pub const PTY_METHOD: &str = "pty";
pub const MAX_PTY_MESSAGE_BYTES: usize = 2_900_000;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[ts(export, export_to = "index.ts", tag = "type", rename_all = "camelCase")]
pub enum PtyAttach {
    Open {
        #[ts(rename = "workspaceId")]
        workspace_id: String,
        #[ts(optional)]
        cols: Option<u16>,
        #[ts(optional)]
        rows: Option<u16>,
    },
    Resume {
        #[ts(rename = "ptyId")]
        pty_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[ts(export, export_to = "index.ts", tag = "type", rename_all = "camelCase")]
pub enum PtyInput {
    Write { id: u32, data: String },
    Resize { id: u32, cols: u16, rows: u16 },
    Close { id: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "index.ts")]
pub enum PtyFrame {
    Output {
        data: String,
    },
    Gap,
    Closed {
        exit_code: Option<i32>,
    },
    Answer {
        id: u32,
        error: Option<ProtocolError>,
    },
}
