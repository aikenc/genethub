//! The current endpoint-to-endpoint data-plane contract.
//!
//! Business operations are carried by independent logical streams.  This
//! module owns the small, versioned heads used by those streams; the binary
//! frame codec itself lives beside each transport implementation and is pinned
//! by cross-language golden vectors.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::rpc::ProtocolError;

/// A clean break from the former connection-wide JSON request protocol. Defined
/// in `genehub-identity` alongside the WebProtocol generation it is deliberately
/// independent of.
pub use genehub_identity::DATA_PLANE_VERSION;
/// Complete GeneHub record, before the WebSocket or DataChannel wrapper.
pub const MAX_DATA_FRAME_BYTES: usize = 16 * 1024;
pub const DATA_FRAME_HEADER_BYTES: usize = 16;
pub const SECURE_RECORD_HEADER_BYTES: usize = 12;
pub const SECURE_RECORD_TAG_BYTES: usize = 16;
pub const MAX_DATA_PAYLOAD_BYTES: usize = MAX_DATA_FRAME_BYTES
    - SECURE_RECORD_HEADER_BYTES
    - SECURE_RECORD_TAG_BYTES
    - DATA_FRAME_HEADER_BYTES;

frame_kinds! {
    DataFrameKind {
        Open = 1,
        Head = 2,
        Data = 3,
        Fin = 5,
        Reset = 6,
        Ping = 7,
        Pong = 8,
    }
}

pub const MAX_EXCHANGE_HEAD_BYTES: usize = 8 * 1024;
/// Finite exchange bodies share the Preview source cap so a WASM/H5 game
/// asset can arrive in one exact response. Indefinite event streams omit a
/// body length and use locally bounded consumer queues instead.
pub const MAX_FINITE_EXCHANGE_BODY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PREVIEW_SOURCE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_ACTIVE_DATA_STREAMS: usize = 256;
const _: () = assert!(MAX_EXCHANGE_HEAD_BYTES < MAX_DATA_FRAME_BYTES);

/// Encrypted admission for one connection; no cross-carrier recovery identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
#[ts(export, export_to = "index.ts", tag = "op", rename_all = "camelCase")]
pub enum ConnectionAdmission {
    Create { policy: String },
    Created { id: String },
    Error { code: String },
}

/// How a peer proves possession of an end-to-end secret during carrier setup.
///
/// Only a capability *name* is present for hosted sessions.  The daemon
/// redeems that name directly with Control; the Relay never receives the
/// secret.  Loopback uses the one-use proof delivered by the owner-only shell
/// as its short-lived PSK.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "index.ts")]
pub enum PeerAuth {
    Loopback {
        context: String,
        nonce: String,
        proof: String,
    },
    Device {
        device_id: String,
        nonce: String,
        proof: String,
    },
    Hosted {
        capability_id: String,
        nonce: String,
        proof: String,
    },
    Invite {
        invite_id: String,
        nonce: String,
        proof: String,
    },
}

wire_types! {
    #[serde(deny_unknown_fields)]
    pub struct PeerHello {
        pub version: u32,
        pub client_name: String,
        pub auth: PeerAuth,
        /// Capability advertisement only.  Signaling remains encrypted data-plane
        /// traffic and no RTC address is ever placed in this hello.
        pub rtc_supported: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct PeerWelcome {
        pub version: u32,
        pub server_nonce: String,
        pub proof: String,
    }
}

wire_types! {
    /// Non-trickle RTC signaling carried inside an already E2EE Exchange.
    #[derive(Eq)]
    pub struct RtcNegotiationRequest {
        pub sdp: String,
    }

    #[derive(Eq)]
    pub struct RtcNegotiationResponse {
        pub sdp: String,
        pub capability_id: String,
        pub secret: String,
    }

    /// The first encrypted record on a client-opened logical stream.
    pub struct ExchangeRequestHead {
        pub version: u32,
        pub method: String,
        #[serde(default)]
        pub metadata: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        #[ts(type = "number")]
        pub body_length: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub timeout_ms: Option<u32>,
    }

    pub struct ExchangeResponseHead {
        pub status: u16,
        #[serde(default)]
        pub metadata: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        #[ts(type = "number")]
        pub body_length: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<ProtocolError>,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "index.ts")]
pub enum WorkspaceFileSource {
    WorkspaceFile {
        workspace_handle: String,
        path: String,
    },
    MachineFile {
        absolute_path: String,
    },
}

wire_types! {
    #[derive(Copy, Eq)]
    #[serde(rename_all = "camelCase")]
    pub enum WorkspaceFileSourceKind {
        WorkspaceFile,
    }

    #[derive(Eq)]
    pub struct AssetPreviewRequest {
        pub source: WorkspaceFileSource,
        #[wire_optional]
        /// Omitted by old clients; the original file remains the default.
        pub representation: Option<AssetPreviewRepresentation>,
        #[wire_optional]
        /// Opaque per-operation id used only to correlate the browser and daemon's
        /// bounded diagnostic rings. It carries no account, workspace or path data.
        pub diagnostic_id: Option<String>,
    }

    #[derive(Copy, Eq)]
    pub enum AssetPreviewRepresentation {
        #[serde(rename = "image-128")]
        Image128,
        #[serde(rename = "image-1024")]
        Image1024,
        #[serde(rename = "original")]
        Original,
    }

    /// What to run on a machine, and where.
    ///
    /// `argv` is a list, never a command line: the machine does not parse it, so
    /// nothing in it can turn into a second command. A caller that wants a shell's
    /// help says so out loud with `["bash", "-lc", "..."]`, and that is then
    /// visibly a shell rather than something that became one by quoting.
    #[derive(Eq)]
    /// The request body, if there is one, is the command's standard input. It is
    /// sent whole rather than as it is typed, because a single exchange cannot
    /// carry a conversation: a command that reads, prints a question and reads
    /// again needs the answer to depend on the question, and that is a terminal
    /// (`pty.open`), not this. What this covers is the input that was already
    /// decided before the command started — a patch, a here-document, the output
    /// of something else in a pipeline.
    pub struct ShellRunRequest {
        pub workspace_id: String,
        pub argv: Vec<String>,
        #[wire_optional]
        /// Somewhere inside the workspace. Absent means its root.
        pub cwd: Option<String>,
        /// Added to the environment the daemon runs with, overriding it name by
        /// name.
        ///
        /// Additions only: there is no way to ask for a cleared environment. A
        /// command that loses `PATH` and `HOME` fails in ways that look like the
        /// machine is broken, and this grants no authority that choosing the argv
        /// did not already grant — the caller could have run `env FOO=bar ...`
        /// itself.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub env: BTreeMap<String, String>,
        #[wire_optional]
        /// How long the command may run before it is ended, in milliseconds.
        ///
        /// Absent means no limit, which is not what a one-shot tool call would
        /// choose but is right here: this streams, so the caller sees the output
        /// as it arrives and can stop the command by going away. A caller that
        /// cannot wait — an agent, which has no way to press Ctrl-C — says so.
        pub timeout_ms: Option<u64>,
    }

    /// One message from a running command.
    ///
    /// The two output streams stay apart the whole way. A terminal merges them
    /// because a person is reading both at once; a caller that has to tell a
    /// diagnostic from a result cannot un-merge them afterwards.
    #[derive(Eq)]
    #[serde(tag = "type", rename_all = "camelCase")]
    pub enum ShellFrame {
        Stdout {
            data: String,
        },
        Stderr {
            data: String,
        },
        /// Always the last frame, and sent even when the command was killed —
        /// a stream that simply stopped would be indistinguishable from a
        /// connection that broke.
        Exit {
            /// Absent when a signal ended the process, which is the one case where
            /// there is no exit status to report.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            code: Option<i32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            signal: Option<i32>,
            /// Whether the command was ended because it ran out of time rather
            /// than because it finished.
            ///
            /// Not inferable from the rest: a command ended this way reports
            /// exactly what one killed for any other reason reports, and "killed
            /// by SIGKILL" would leave the caller to guess between "it hung" and
            /// "somebody stopped it". The difference decides whether retrying with
            /// a longer limit is sensible.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            timed_out: bool,
        },
    }

    #[derive(Copy, Eq)]
    #[serde(rename_all = "camelCase")]
    pub enum AssetPreviewKind {
        Image,
        Markdown,
        Text,
        Html,
        Video,
        Wasm,
        Binary,
    }

    #[derive(Eq)]
    pub struct AssetPreviewMetadata {
        pub kind: AssetPreviewKind,
        pub media_type: String,
        #[ts(type = "number")]
        pub source_bytes: u64,
        /// Stable enough to make a stale viewer response detectable without
        /// exposing an operating-system path.
        pub version: String,
        #[wire_optional]
        /// Native absolute locator, returned only to machine-authorized peers.
        pub absolute_path: Option<String>,
        #[wire_optional]
        /// Opaque hash of the authenticated principal, for sandbox store isolation.
        pub storage_scope: Option<String>,
        #[wire_optional]
        pub representation: Option<AssetPreviewRepresentation>,
        #[wire_optional]
        pub width: Option<u32>,
        #[wire_optional]
        pub height: Option<u32>,
    }

    #[derive(Copy, Eq)]
    #[serde(rename_all = "camelCase")]
    pub enum AssetPreviewError {
        NotFound,
        Forbidden,
        Unsupported,
        TooLarge,
        SourceChanged,
        Busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_source_has_exactly_one_mvp_kind() {
        let value = serde_json::to_value(AssetPreviewRequest {
            source: WorkspaceFileSource::WorkspaceFile {
                workspace_handle: "w_one".into(),
                path: "docs/readme.md".into(),
            },
            diagnostic_id: None,
            representation: None,
        })
        .unwrap();
        assert_eq!(value["source"]["kind"], "workspaceFile");
        assert_eq!(value["source"]["path"], "docs/readme.md");
    }

    #[test]
    fn the_wire_limits_allow_wasm_game_assets() {
        assert_eq!(MAX_DATA_FRAME_BYTES, 16_384);
        assert_eq!(MAX_FINITE_EXCHANGE_BODY_BYTES, 67_108_864);
        assert_eq!(MAX_PREVIEW_SOURCE_BYTES, 67_108_864);
    }
}
