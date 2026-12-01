//! File-bound preview feedback, independent of an Agent Session.
use crate::{
    PreviewAnnotation, PreviewReviewDraft, SessionArtifactBundle, SessionArtifactFile,
    SessionArtifactUpload,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

pub const MAX_PREVIEW_SHARE_DIRECTORIES: usize = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewSourceInfo {
    pub machine_name: String,
    pub project_name: String,
    pub root_name: String,
    pub root_handle: String,
    pub path: String,
    pub relative_path: String,
    pub display_path: String,
    pub absolute_path: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub feedback_writable: Option<bool>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewFeedbackRequest {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub visitor_key: Option<String>,
    pub operation: PreviewFeedbackOperation,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "index.ts")]
pub enum PreviewFeedbackOperation {
    Source {
        path: String,
    },
    Share {
        path: String,
        ttl_seconds: u32,
        #[serde(default)]
        resources: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        view_only: Option<bool>,
    },
    ShareStatic {
        path: String,
        ttl_seconds: u32,
        #[serde(default)]
        resources: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        view_only: Option<bool>,
    },
    SuggestShareDirectories {
        path: String,
        #[serde(default)]
        resources: Vec<String>,
    },
    ShareDirectories {
        path: String,
        directories: Vec<String>,
        ttl_seconds: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        view_only: Option<bool>,
    },
    DirectoryShareTarget,
    RenewStatic {
        hostname: String,
        code: String,
    },
    OpenStatic {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        document_suffix: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        service_run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        player_allow_turn: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        review: Option<bool>,
    },
    Revoke {
        share_id: String,
    },
    Open {
        path: String,
        version: String,
        #[serde(default)]
        draft_id: Option<String>,
    },
    Draft {
        id: String,
    },
    Upsert {
        id: String,
        annotation: PreviewAnnotation,
        #[ts(type = "number")]
        expected_revision: u64,
    },
    Remove {
        id: String,
        ids: Vec<String>,
        #[ts(type = "number")]
        expected_revision: u64,
    },
    BeginArtifact {
        id: String,
        files: Vec<SessionArtifactFile>,
        metadata: serde_json::Value,
    },
    Chunk {
        id: String,
        upload_id: String,
        file_index: u32,
        #[ts(type = "number")]
        offset: u64,
        data_base64: String,
    },
    FinishArtifact {
        id: String,
        upload_id: String,
    },
    AbortArtifact {
        id: String,
        upload_id: String,
    },
    Submit {
        id: String,
        description: String,
        annotation_ids: Vec<String>,
        bundle_paths: Vec<String>,
    },
    List {
        path: String,
    },
    Read {
        id: String,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewShareLink {
    pub share_id: String,
    pub token: String,
    pub redeem_url: String,
    #[ts(type = "number")]
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewDirectorySuggestion {
    pub directories: Vec<String>,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewDirectoryTarget {
    pub workspace_id: String,
    pub path: String,
    pub site_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct StaticPreviewGrant {
    pub action: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub storage_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewStaticRenewal {
    #[ts(type = "number")]
    pub expires_at_ms: i64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewFeedbackDraft {
    pub id: String,
    pub source: PreviewSourceInfo,
    pub review: PreviewReviewDraft,
    pub bundles: Vec<SessionArtifactBundle>,
    pub receipt: Option<PreviewFeedbackRecord>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewFeedbackRecord {
    pub id: String,
    pub source: PreviewSourceInfo,
    pub description: String,
    pub annotations: Vec<PreviewAnnotation>,
    pub bundles: Vec<SessionArtifactBundle>,
    #[ts(type = "number")]
    pub submitted_at_ms: i64,
    pub workspace_path: String,
    pub trust: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PreviewFeedbackSummary {
    pub id: String,
    pub description: String,
    pub version: String,
    #[ts(type = "number")]
    pub submitted_at_ms: i64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum PreviewFeedbackResponse {
    Source(PreviewSourceInfo),
    Share(PreviewShareLink),
    StaticPreview(StaticPreviewGrant),
    DirectorySuggestion(PreviewDirectorySuggestion),
    DirectoryTarget(PreviewDirectoryTarget),
    StaticRenewed(PreviewStaticRenewal),
    Draft(Box<PreviewFeedbackDraft>),
    Upload(SessionArtifactUpload),
    Artifact(SessionArtifactBundle),
    Receipt(Box<PreviewFeedbackRecord>),
    List(Vec<PreviewFeedbackSummary>),
    Ack,
}
