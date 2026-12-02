//! Session persistence: one self-contained directory per session, laid out so
//! that a path locates a file and a reference locates a byte range — never a
//! scan (`docs/session-storage.md`).
//!
//! Sessions live in the workspace they are about, not in the daemon's data
//! directory:
//!
//! ```text
//! <workspace>/.genethub/sessions/<session>/meta.json
//! <workspace>/.genethub/sessions/<session>/seed.json                 pending reconstructed context
//! <workspace>/.genethub/sessions/<session>/history/n-*.jsonl           confirmed narrative and round facts
//! <workspace>/.genethub/sessions/<session>/history/r-000/t-0000.jsonl  confirmed work with links to narrative
//! Older chat.jsonl and rounds/ files are read at the compatibility boundary.
//! <workspace>/.genethub/sessions/<session>/blobs/b-9f.jsonl           blob payloads, bucketed by content id
//! <workspace>/.genethub/sessions/<session>/state/                     adapter scratch
//! <workspace>/.genethub/sessions/<session>/artifacts/<time>-<hash>/   browser runtime evidence
//! ```
//!
//! Deltas are never written. Only settled items reach disk, which keeps a
//! session proportional to what was actually said rather than to the number of
//! tokens streamed (`docs/daemon.md` §4).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{anyhow, Context, Result};
use genehub_proto::{
    BlobOverview, BlobPayload, BlobRef, CatalogScopeError, CatalogSessionRef, HistoryCoverage,
    ImportContinuation, PermissionRequest, RoundBatch, RoundBatchSummary, RoundTrunk,
    RoundTrunkSummary, SessionAgentTarget, SessionImportOrigin, SessionLineage, SessionStatus,
    SessionSummary, TimelineItem, UnsupportedFormat,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::rounds::{self, RoundRecord};
use crate::adapter::PersistHandle;
use crate::dataplane::file_table::FileTableAdapter;
use crate::dataplane::object_versions::{object_version, ChangePage, ObjectRows, ObjectView, ObjectWindow};
use crate::dataplane::sync::{decode_cursor, encode_cursor, take_page, Projection, SourceRead};
use crate::diagnostics::work::{observe_write, FileWork};
use crate::locked_file::LockedFile;

#[derive(Debug, thiserror::Error)]
#[error("{holder} is writing this session; you can still read it or Fork from a completed turn")]
pub struct SessionWriteContended {
    holder: String,
}

#[derive(Debug, thiserror::Error)]
#[error("this session was deleted")]
pub struct SessionDeleted;

/// Content ids are the first 24 hex characters of a SHA-256. 96 bits keeps
/// collisions negligible at any session size, and every trunk row carries one.
const BLOB_ID_CHARS: usize = 24;
/// Refuses a locator that would have the daemon allocate an absurd buffer for
/// a client-supplied length. No single settled item legitimately reaches this.
const MAX_BLOB_BYTES: u64 = 512 * 1024 * 1024;

/// The shape this build writes a session in.
///
/// Sessions live in the user's project, so a beta, a release and a dev build
/// all read and write the same directories. That only stays safe if a build can
/// tell, before touching anything, whether the session in front of it was
/// written by something it does not understand.
///
/// Bump this only when an older build reading the result would be *wrong*, not
/// merely incomplete. Adding a field does not qualify: serde ignores what it
/// does not know, so an older build keeps working and a bump would lock it out
/// for nothing. Every bump is one-way for every session the new build writes
/// to, which is exactly the weight it should carry.
///
/// 4 — the path-as-index layout: `chat.jsonl`, `rounds/`, `blobs/`.
/// 5 — fork lineage plus a separately persisted reconstructed context seed.
///     An older build would silently send without that seed, so this addition
///     is correctness-breaking rather than merely metadata it can ignore.
/// 6 — imported origin and continuation mode. An older build would allow a
///     read-only imported transcript to send into a blank Agent context.
/// 7 — managed parent and human-interaction policy. An older build would let a
///     human write into a Workflow-owned child Session.
/// 8 — durable Human decision delivery. Older builds would discard an
///     acknowledged continuation when rewriting metadata.
/// 9 — durable input, execution fences and cleanup receipts. Older writers
///     would discard acknowledged messages or unfinished cancellation.
// 10 — explicit history-only continuation; older writers must not resume it.
// 11 — legacy digest-addressed trunk bodies selected by index.jsonl.
// 12 — each stable trunk file contains its confirmed summary and body; one
//      atomic replacement commits both, while the old index is read fallback.
// 13 — segmented history. The old chat file and trunk directories are
//      consulted only by the compatibility reader.
pub const SESSION_FORMAT: u32 = 13;

/// What a `meta.json` from before versioning is: the layout numbered 4, which
/// is the only one that has ever been written into a workspace.
fn format_before_versions() -> u32 {
    4
}

/// The part of a `meta.json` whose shape can never change.
///
/// Read on its own, ahead of the rest, because a version a build can only
/// discover by successfully parsing the whole file is no version check at all —
/// the case it exists for is precisely the one where the rest of the file has
/// changed. It carries only what is needed to say "this conversation is here,
/// and I cannot open it": the version that decides that, plus enough to name
/// the row so the user can see what they are being kept out of.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetaHeader {
    #[serde(default = "format_before_versions")]
    format: u32,
    title: Option<String>,
    #[serde(default)]
    created_at_ms: i64,
    #[serde(default)]
    updated_at_ms: i64,
    #[serde(default)]
    project_key: String,
    managed: Option<serde::de::IgnoredAny>,
    managed_system_prompt: Option<serde::de::IgnoredAny>,
}

impl MetaHeader {
    fn legacy_execution(&self) -> bool {
        self.managed.is_some() || self.managed_system_prompt.is_some()
    }
}

/// Durable Human decision and delivery intent. Completion is acknowledged only
/// when its adapter turn terminates; a lost process may therefore redeliver it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanContinuation {
    pub request: PermissionRequest,
    pub outcome: genehub_proto::PermissionOutcome,
    pub decided_at_ms: i64,
    #[serde(default)]
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// One durable Human interaction. Old metadata uses two nullable fields;
/// decode that pair at the boundary so the dispatcher sees one phase.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "InteractionFields", into = "InteractionFields")]
pub enum HumanInteraction {
    #[default]
    None,
    Waiting(PermissionRequest),
    Decided(HumanContinuation),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InteractionFields {
    pending_permission: Option<PermissionRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    human_continuation: Option<HumanContinuation>,
}

impl TryFrom<InteractionFields> for HumanInteraction {
    type Error = &'static str;

    fn try_from(value: InteractionFields) -> Result<Self, Self::Error> {
        Ok(match (value.pending_permission, value.human_continuation) {
            (Some(request), None) => Self::Waiting(request),
            (None, Some(decision)) => Self::Decided(decision),
            (None, None) => Self::None,
            _ => return Err("a session cannot hold two Human interaction phases"),
        })
    }
}

impl From<HumanInteraction> for InteractionFields {
    fn from(value: HumanInteraction) -> Self {
        let (pending_permission, human_continuation) = match value {
            HumanInteraction::Waiting(request) => (Some(request), None),
            HumanInteraction::Decided(decision) => (None, Some(decision)),
            HumanInteraction::None => (None, None),
        };
        Self {
            pending_permission,
            human_continuation,
        }
    }
}

impl HumanInteraction {
    pub(super) fn request(&self) -> Option<&PermissionRequest> {
        match self {
            Self::Waiting(request) => Some(request),
            _ => None,
        }
    }

    pub(super) fn decision(&self) -> Option<&HumanContinuation> {
        match self {
            Self::Decided(decision) => Some(decision),
            _ => None,
        }
    }

    pub(super) fn awaiting_delivery(&self) -> Option<&HumanContinuation> {
        self.decision().filter(|decision| !decision.completed)
    }

    pub(super) fn record_delivery(&mut self, request_id: &str, turn_id: Option<&str>) {
        if let Self::Decided(decision) = self {
            if decision.request.id == request_id && !decision.completed {
                match turn_id {
                    Some(turn) => decision.turn_id = Some(turn.to_owned()),
                    None => decision.completed = true,
                }
            }
        }
    }

    pub(super) fn cancel(&mut self) -> Option<PermissionRequest> {
        match self {
            Self::Decided(decision) => {
                decision.completed = true;
                None
            }
            _ => match std::mem::take(self) {
                Self::Waiting(request) => Some(request),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionActivity {
    pub last_at_ms: i64,
    pub llm_rounds: u64,
    pub tokens: Option<u64>,
    pub turn_id: Option<String>,
    pub turn_rounds: u64,
    pub turn_tokens: u64,
}

/// Control records reference the original UserMessage in the session history.
/// `receiving` reserves delivery responsibility before appending that body.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInbox {
    #[serde(default)]
    pub entries: Vec<InboxEntry>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub has_delivered: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxEntry {
    pub message_id: String,
    #[serde(default)]
    pub received_at_ms: i64,
    pub digest: String,
    pub source: String,
    pub task_run_id: Option<String>,
    /// receiving / queued / sent / handled; errors pause automatic processing.
    pub state: String,
    pub turn_id: Option<String>,
}

/// A turn that started and has not ended yet.
///
/// Written the moment a turn starts and cleared when it ends, so that a turn
/// which never answered leaves a durable trace instead of an absence:
/// Narrative and work records only keep turns that produced something,
/// which is exactly what a stuck turn does not do. `first_event_at_ms` is
/// absent while the agent has not said anything at all about this turn — the
/// one fact that separates a silent CLI from an answer that never arrived.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenTurnMarker {
    pub turn_id: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_at_ms: Option<i64>,
}

/// Facts updated by execution checkpoints. Flattening keeps the existing
/// session file layout while the executor stages only these fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCheckpoint {
    #[serde(default)]
    pub activity: ExecutionActivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_preview: Option<genehub_proto::SessionMessagePreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_reply: Option<genehub_proto::SessionReplyCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_turn: Option<OpenTurnMarker>,
    pub persist: Option<PersistHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    #[serde(flatten)]
    pub checkpoint: SessionCheckpoint,
    #[serde(default)]
    pub execution_retired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_cleanup: Option<crate::processes::CleanupReceipt>,
    #[serde(default)]
    pub inbox: SessionInbox,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drafts: Vec<genehub_proto::SessionDraft>,
    pub id: String,
    /// Which workspace this conversation belongs to.
    ///
    /// Resolved from the durable project key stored on disk. The local id is
    /// deliberately never persisted because another installation names the
    /// same project differently.
    #[serde(default, skip)]
    pub workspace_id: String,
    /// The layout this session is stored in, taken from the file's frozen
    /// header rather than from this field, and always written as this build's
    /// [`SESSION_FORMAT`] — see [`Store::save_meta`].
    #[serde(default = "format_before_versions", skip_deserializing)]
    pub format: u32,
    pub agent_id: String,
    /// Whether ordinary sends should resolve this conversation through the
    /// machine-global tag router. Concrete `session.create` conversations keep
    /// their explicit Agent/model, even when they contain media.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tag_routing: bool,
    /// Human-selected routing tags. Concrete Agent/model identity is derived
    /// afresh from these tags before every ordinary dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_tags: Vec<String>,
    /// Daemon-owned requirements accumulated from image/video attachments in
    /// this conversation. Kept separate so a client cannot deselect history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media_tags: Vec<String>,
    /// `None` until it has been named. Metas written before this was optional
    /// read back as `Some`, which is the right answer for them.
    pub title: Option<String>,
    /// A name the user typed. First-prompt and Agent titles stay unlocked so
    /// a later Agent extraction can replace the provisional sidebar label.
    /// Metas written before this existed read back as unlocked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_locked: bool,
    /// See [`apply_session_labels`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// See [`normalize_session_description`]. Metas written before this
    /// existed read back as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub cwd: PathBuf,
    pub model_id: Option<String>,
    pub mode_id: Option<String>,
    /// Metas written before this existed read back as `None`, which is the right
    /// answer for them: no level was ever chosen.
    pub effort_id: Option<String>,
    pub fast: Option<bool>,
    /// Agent-declared runtime axes. Unknown keys survive storage for history,
    /// but are filtered against the live catalog before an Agent starts.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub runtime_values: std::collections::BTreeMap<String, String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub archived: bool,
    /// Chooses the published seed. Old sessions use the unversioned seed.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context_seed_generation: Option<u64>,
    #[serde(flatten)]
    pub interaction: HumanInteraction,
    /// The Agent this session runs remains `agent_id`; lineage only describes
    /// where inherited history came from and how it reached this Agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<SessionLineage>,
    /// Retired execution context is history, never a source of queued work.
    #[serde(default)]
    pub history_only: bool,
    /// Provider source identity stays private to the daemon. It is also the
    /// durable duplicate key, while the public summary exposes only the Agent
    /// and whether native continuation survived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<ImportedSessionMeta>,
}

impl std::ops::Deref for SessionMeta {
    type Target = SessionCheckpoint;
    fn deref(&self) -> &SessionCheckpoint {
        &self.checkpoint
    }
}

impl std::ops::DerefMut for SessionMeta {
    fn deref_mut(&mut self) -> &mut SessionCheckpoint {
        &mut self.checkpoint
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedSessionMeta {
    pub source_key: String,
    pub agent_id: String,
    pub continuation: ImportContinuation,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<HistoryCoverage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContextSeedState {
    Pending,
    /// Persisted before handing the first combined prompt to the Agent. A
    /// daemon restart in this state must not blindly send it a second time.
    Applying,
    Applied,
}

/// The potentially large reconstructed prompt lives outside `meta.json`, so a
/// session list never has to parse every inherited conversation body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSeed {
    pub state: ContextSeedState,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<u64>,
    /// Route affinity is also checked for seeds written before generations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_model_id: Option<String>,
}

fn seed_file(generation: Option<u64>) -> &'static str {
    match generation {
        None => "seed.json",
        Some(generation) if generation % 2 == 0 => "seed-0.json",
        Some(_) => "seed-1.json",
    }
}

pub(super) fn interaction_summary<'a>(
    requests: impl IntoIterator<Item = &'a PermissionRequest>,
) -> genehub_proto::SessionInteractionSummary {
    let mut summary = genehub_proto::SessionInteractionSummary::default();
    for request in requests {
        summary.count = summary.count.saturating_add(1);
        if summary.requests.len() < 16 {
            summary.requests.push(genehub_proto::SessionInteractionRef {
                request_id: request.id.clone(),
                kind: request.kind,
                title: request.title.chars().take(160).collect(),
            });
        }
    }
    summary
}

impl SessionMeta {
    pub(super) fn has_pending_interaction(&self) -> bool {
        match &self.interaction {
            HumanInteraction::Waiting(_) => true,
            HumanInteraction::Decided(decision) => !decision.completed,
            HumanInteraction::None => false,
        }
    }

    pub(super) fn restored_status(&self) -> SessionStatus {
        if self.execution_retired {
            SessionStatus::Closed
        } else if self.has_pending_interaction() {
            SessionStatus::Waiting
        } else {
            SessionStatus::Idle
        }
    }

    fn clear_retired_execution(&mut self) {
        if self.history_only {
            self.inbox = Default::default();
            self.persist = None;
            self.interaction = HumanInteraction::None;
            self.open_turn = None;
            self.agent_pid = None;
        }
    }

    pub(super) fn catalog_ref(&self) -> CatalogSessionRef {
        CatalogSessionRef {
            workspace_id: self.workspace_id.clone(),
            id: self.id.clone(),
        }
    }

    pub(super) fn directory_key(&self) -> serde_json::Result<String> {
        serde_json::to_string(&["session", &self.workspace_id, &self.id])
    }

    fn catalog_position(&self) -> (i64, &str, &str) {
        (self.updated_at_ms, &self.id, &self.workspace_id)
    }

    pub(super) fn catalog_order(&self) -> (i64, String, String) {
        let (at, id, owner) = self.catalog_position();
        (at, id.to_owned(), owner.to_owned())
    }

    pub(super) fn initial(
        id: String,
        workspace_id: String,
        target: SessionAgentTarget,
        cwd: PathBuf,
        now: i64,
    ) -> Self {
        SessionMeta {
            inbox: Default::default(),
            execution_retired: false,
            execution_cleanup: None,
            checkpoint: Default::default(),
            drafts: vec![],
            id,
            workspace_id,
            format: SESSION_FORMAT,
            agent_id: target.agent_id,
            tag_routing: false,
            routing_tags: Vec::new(),
            media_tags: Vec::new(),
            title: None,
            title_locked: false,
            labels: Vec::new(),
            description: None,
            cwd,
            model_id: target.model_id,
            mode_id: target.mode_id,
            effort_id: target.effort_id,
            fast: target.fast,
            runtime_values: target.runtime_values,
            created_at_ms: now,
            updated_at_ms: now,
            archived: false,
            context_seed_generation: None,
            interaction: HumanInteraction::None,
            lineage: None,
            history_only: false,
            imported: None,
        }
    }

    pub(super) fn agent_target(&self) -> SessionAgentTarget {
        SessionAgentTarget {
            agent_id: self.agent_id.clone(),
            model_id: self.model_id.clone(),
            mode_id: self.mode_id.clone(),
            effort_id: self.effort_id.clone(),
            fast: self.fast,
            runtime_values: self.runtime_values.clone(),
        }
    }

    pub(super) fn set_agent_target(&mut self, target: SessionAgentTarget) {
        self.agent_id = target.agent_id;
        self.model_id = target.model_id;
        self.mode_id = target.mode_id;
        self.effort_id = target.effort_id;
        self.fast = target.fast;
        self.runtime_values = target.runtime_values;
    }

    /// Old or imported metadata may identify an Agent without a runtime selection.
    pub(super) fn unconfigured_agent(agent_id: String) -> SessionAgentTarget {
        SessionAgentTarget {
            agent_id,
            model_id: None,
            mode_id: None,
            effort_id: None,
            fast: None,
            runtime_values: Default::default(),
        }
    }

    /// A session written by a build from the future, described from its
    /// location and its file's frozen header alone.
    ///
    /// Nothing else in the file is trusted, because by definition this build
    /// does not know what the rest of it means.
    fn unopenable(id: String, workspace_id: String, cwd: PathBuf, header: MetaHeader) -> Self {
        Self {
            format: header.format,
            title: header.title,
            updated_at_ms: header.updated_at_ms,
            ..Self::initial(
                id,
                workspace_id,
                Self::unconfigured_agent(String::new()),
                cwd,
                header.created_at_ms,
            )
        }
    }

    /// Whether this build understands the session's layout well enough to read
    /// it, let alone add to it.
    pub fn openable(&self) -> bool {
        self.format <= SESSION_FORMAT
    }

    pub fn summary(&self, status: SessionStatus) -> SessionSummary {
        self.summary_with_activity(status, None)
    }

    /// The same, plus when the running turn last produced anything.
    ///
    /// Only a live session can answer that, so it is passed in rather than read
    /// from disk: metadata records when the session was last written, which is
    /// a different question and a misleading answer to this one.
    pub fn summary_with_activity(
        &self,
        status: SessionStatus,
        last_activity_at_ms: Option<i64>,
    ) -> SessionSummary {
        SessionSummary {
            coordination: None,
            cwd: Some(crate::file_access::display(&self.cwd)),
            interaction_summary: self
                .openable()
                .then(|| interaction_summary(self.interaction.request())),
            latest_reply: self.latest_reply.clone(),
            // A pause is state a script needs to see even when nothing is queued: an
            // interrupted session otherwise looks exactly like one that finished.
            input_summary: (!self.inbox.entries.is_empty() || self.inbox.paused).then(|| {
                genehub_proto::SessionInputSummary {
                    pending_message_ids: self
                        .inbox
                        .entries
                        .iter()
                        .filter(|entry| entry.state != "handled")
                        .map(|entry| entry.message_id.clone())
                        .collect(),
                    paused: self.inbox.paused,
                    error: self.inbox.error.clone(),
                }
            }),
            message_preview: self.message_preview.clone(),
            draft_count: (!self.drafts.is_empty()).then_some(self.drafts.len() as u32),
            last_activity_at_ms,
            id: self.id.clone(),
            workspace_id: self.workspace_id.clone(),
            agent_id: self.agent_id.clone(),
            routing_tags: self.routing_tags.clone(),
            media_tags: self.media_tags.clone(),
            history_only: self.history_only.then_some(true),
            title: self.title.clone(),
            labels: self.labels.clone(),
            description: self.description.clone(),
            status,
            model_id: self.model_id.clone(),
            mode_id: self.mode_id.clone(),
            effort_id: self.effort_id.clone(),
            fast: self.fast,
            runtime_values: (!self.runtime_values.is_empty()).then(|| self.runtime_values.clone()),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            archived: self.archived,
            unsupported: (!self.openable()).then_some(UnsupportedFormat {
                written: self.format,
                supported: SESSION_FORMAT,
            }),
            lineage: self.lineage.clone(),
            imported: self.imported.as_ref().map(|imported| SessionImportOrigin {
                agent_id: imported.agent_id.clone(),
                continuation: imported.continuation,
                warnings: imported.warnings.clone(),
                coverage: imported.coverage.clone(),
            }),
        }
    }
}

pub fn derived_source_kind_for(labels: &[String]) -> &'static str {
    // Labels are display text. Only the generic platform-created marker and
    // labels distinguish automated sessions, never business roles.
    if labels.iter().any(|label| label == SESSION_STARTED_LABEL) {
        "system"
    } else {
        "human"
    }
}

/// Confirmed dialogue and round facts, folded by stable identity.
#[derive(Debug, Clone, Default)]
pub struct ChatLog {
    /// Session narrative, in order. Never contains tool calls or reasoning.
    pub items: Vec<TimelineItem>,
    /// One entry per round, in order, last write per `roundId` winning.
    pub rounds: Vec<RoundRecord>,
}

impl ChatLog {
    /// Confirmed rows win over a working checkpoint when a previous writer
    /// completed the archive immediately before stopping.
    pub(super) fn add_checkpoint(&mut self, checkpoint: Vec<TimelineItem>) -> Vec<String> {
        let confirmed: HashSet<_> = self.items.iter().map(|item| item.id().to_owned()).collect();
        let mut pending = Vec::new();
        self.items.extend(checkpoint.into_iter().filter(|item| {
            if confirmed.contains(item.id()) {
                return false;
            }
            pending.push(item.id().to_owned());
            true
        }));
        pending
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub(super) enum ChatRow<I = TimelineItem, R = RoundRecord> {
    Item { item: I },
    Round { round: R },
}

pub(super) fn narrative_rows(
    items: &[TimelineItem],
) -> impl Iterator<Item = ChatRow<&TimelineItem, &RoundRecord>> + Clone {
    items
        .iter()
        .filter(|item| !is_work_item(item))
        .map(|item| ChatRow::Item { item })
}

fn write_history_rows(
    mut out: impl Write,
    rows: impl IntoIterator<Item = impl Serialize>,
) -> Result<()> {
    for row in rows {
        serde_json::to_writer(&mut out, &row)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn save_history_rows(path: &Path, rows: impl IntoIterator<Item = impl Serialize>) -> Result<()> {
    let mut body = Vec::new();
    write_history_rows(&mut body, rows)?;
    crate::config::save_private_confirmed(path, &body)
}

fn open_history_file(path: &Path) -> Result<Option<File>> {
    crate::config::ignore_not_found(File::open(path))
        .with_context(|| format!("opening {}", path.display()))
}

#[derive(Clone, Copy)]
enum HistoryRead {
    Legacy,
    LegacyIndex,
    Recovery,
    Trunk(usize),
}

/// An absent history file contains no rows. Keep the source line for readers
/// that must compare the exact index record after another file read.
fn read_history_rows<T: serde::de::DeserializeOwned>(
    path: &Path,
    mode: HistoryRead,
) -> Result<impl Iterator<Item = Result<(String, T)>> + '_> {
    Ok(open_history_file(path)?
        .into_iter()
        .flat_map(move |file| history_rows(BufReader::new(file), path, mode)))
}

fn history_rows<T: serde::de::DeserializeOwned>(
    reader: impl BufRead + 'static,
    path: &Path,
    mode: HistoryRead,
) -> impl Iterator<Item = Result<(String, T)>> + '_ {
    reader.lines().enumerate().filter_map(move |(index, line)| {
        let line = match line {
            Ok(line) => line,
            Err(error)
                if matches!(mode, HistoryRead::LegacyIndex)
                    && error.kind() == std::io::ErrorKind::InvalidData =>
            {
                return None;
            }
            Err(error) => return Some(Err(error.into())),
        };
        let blank = match mode {
            HistoryRead::Trunk(_) => line.trim_ascii().is_empty(),
            _ => line.trim().is_empty(),
        };
        if blank {
            return None;
        }
        match serde_json::from_str(&line) {
            Ok(row) => Some(Ok((line, row))),
            Err(error) => match mode {
                HistoryRead::Recovery => Some(Err(error.into())),
                HistoryRead::Trunk(header_lines) => Some(Err(error).with_context(|| {
                    format!(
                        "reading line {} of {}",
                        header_lines + index + 1,
                        path.display()
                    )
                })),
                HistoryRead::Legacy | HistoryRead::LegacyIndex => {
                    tracing::warn!(
                        "skipping unreadable line {} of {}: {error}",
                        index + 1,
                        path.display()
                    );
                    None
                }
            },
        }
    })
}

fn legacy_chat_prefix(file: &File, marker: &Path) -> Result<u64> {
    loop {
        let before = file.metadata()?.len();
        let pending = open_history_file(marker)?;
        let after = file.metadata()?.len();
        if let Some(mut pending) = pending {
            let mut bytes = [0; 8];
            pending
                .read_exact(&mut bytes)
                .context("invalid chat append marker")?;
            let length = u64::from_le_bytes(bytes);
            anyhow::ensure!(
                length <= after,
                "chat file is shorter than its committed prefix"
            );
            return Ok(length);
        }
        if before == after {
            return Ok(after);
        }
    }
}

fn history_frames(dir: &Path) -> Result<impl Iterator<Item = Result<(u64, PathBuf)>>> {
    Ok(crate::config::ignore_not_found(fs::read_dir(dir))?
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Err(error) => Some(Err(error.into())),
            Ok(file) => {
                let name = file.file_name();
                let digits = name.to_str()?.strip_prefix("n-")?.strip_suffix(".jsonl")?;
                let seq = (digits.len() == 20 && digits.bytes().all(|byte| byte.is_ascii_digit()))
                    .then(|| digits.parse().ok())
                    .flatten()?;
                Some((|| {
                    anyhow::ensure!(
                        file.file_type()?.is_file(),
                        "history frame is not a regular file: {}",
                        file.path().display()
                    );
                    Ok((seq, file.path()))
                })())
            }
        }))
}

fn last_history_frame(dir: &Path) -> Result<Option<u64>> {
    history_frames(dir)?.try_fold(None, |latest: Option<u64>, entry| {
        Ok(latest.max(Some(entry?.0)))
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
enum TrunkRow<B = RoundBatchSummary, O = BlobOverview, T = String> {
    Header {
        summary: RoundTrunkSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round_id: Option<T>,
    },
    #[serde(rename_all = "camelCase")]
    Batch {
        #[serde(flatten)]
        summary: B,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round_id: Option<T>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monologue: Option<T>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<T>,
    },
    Blob {
        #[serde(flatten)]
        overview: O,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<T>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<T>,
    },
}

type TrunkWriteRow<'a> =
    TrunkRow<&'a RoundBatchSummary, std::borrow::Cow<'a, BlobOverview>, &'a str>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyTrunkSummary {
    #[serde(flatten)]
    summary: RoundTrunkSummary,
    #[serde(default, deserialize_with = "present_json")]
    body_sha256: Option<Value>,
}

fn present_json<'de, D: serde::Deserializer<'de>>(reader: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(reader).map(Some)
}

const TRUNK_INDEX_FILE: &str = "index.jsonl";

fn round_paths(session: &Path, ord: u32) -> [PathBuf; 2] {
    let name = format!("r-{ord:03}");
    ["rounds", HISTORY_DIR].map(|dir| session.join(dir).join(&name))
}

fn trunk_file_name(index: u32) -> String {
    format!("t-{index:04}.jsonl")
}

/// Keep the reader on the inode that decided the summary and decoding mode.
fn open_trunk_file(
    path: &Path,
    index: u32,
    legacy: Option<&RoundTrunkSummary>,
) -> Result<Option<(RoundTrunkSummary, BufReader<File>, HistoryRead)>> {
    let Some(file) = open_history_file(path)? else {
        return Ok(None);
    };
    let mut reader = BufReader::new(file);
    let mut header = String::new();
    reader.read_line(&mut header)?;
    if let Ok(TrunkRow::Header { summary, .. }) = serde_json::from_str::<TrunkRow>(&header) {
        anyhow::ensure!(
            summary.index == index,
            "trunk header index mismatch in {}",
            path.display()
        );
        return Ok(Some((summary, reader, HistoryRead::Trunk(1))));
    }
    let Some(summary) = legacy else {
        return Ok(None);
    };
    reader.rewind()?;
    Ok(Some((summary.clone(), reader, HistoryRead::Legacy)))
}

fn read_trunk_file(
    path: &Path,
    index: u32,
    legacy: Option<&RoundTrunkSummary>,
) -> Result<Option<RoundTrunk>> {
    open_trunk_file(path, index, legacy)?
        .map(|(summary, reader, mode)| {
            assemble_trunk(summary, history_rows(reader, path, mode), |_| Ok(None))
        })
        .transpose()
}

fn trunk_rows(
    trunk: &RoundTrunk,
    round_id: Option<&str>,
    blob_search_hints: &HashMap<String, rounds::BlobSearchHint>,
) -> Result<Vec<u8>> {
    let header = TrunkWriteRow::Header {
        summary: trunk.summary.clone(),
        round_id,
    };
    let rows = trunk.batches.iter().flat_map(|batch| {
        let message_id = batch
            .monologue
            .as_ref()
            .map(|_| batch.summary.first_item_id.as_str());
        let header = TrunkWriteRow::Batch {
            summary: &batch.summary,
            round_id,
            monologue: None,
            message_id,
        };
        let blobs = batch.blobs.iter().map(|blob| {
            let hint = blob_search_hints.get(&blob.item_id);
            let mut overview = std::borrow::Cow::Borrowed(blob);
            if let Some(text) = hint.and_then(|hint| hint.overview.as_ref()) {
                overview.to_mut().overview.clone_from(text);
            }
            TrunkWriteRow::Blob {
                overview,
                input: hint.and_then(|hint| hint.input.as_deref()),
                output: hint.and_then(|hint| hint.output.as_deref()),
            }
        });
        std::iter::once(header).chain(blobs)
    });
    let mut body = Vec::new();
    write_history_rows(&mut body, std::iter::once(header).chain(rows))?;
    Ok(body)
}

fn assemble_trunk(
    mut summary: RoundTrunkSummary,
    rows: impl IntoIterator<Item = Result<(String, TrunkRow)>>,
    mut message: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<RoundTrunk> {
    let mut batches: Vec<RoundBatch> = Vec::new();
    for row in rows {
        match row?.1 {
            TrunkRow::Header {
                summary: committed, ..
            } => {
                anyhow::ensure!(
                    committed.index == summary.index,
                    "trunk header index mismatch for trunk {}",
                    summary.index
                );
                summary = committed;
            }
            TrunkRow::Batch {
                summary,
                monologue,
                message_id,
                ..
            } => batches.push(RoundBatch {
                summary,
                monologue: match message_id {
                    Some(id) => message(&id)?,
                    None => monologue,
                },
                blobs: Vec::new(),
            }),
            TrunkRow::Blob { overview, .. } => {
                if batches.is_empty() {
                    batches.push(RoundBatch {
                        summary: RoundBatchSummary {
                            index: 0,
                            first_item_id: overview.item_id.clone(),
                            blob_count: 0,
                            text: String::new(),
                            marker: None,
                            timing: Default::default(),
                        },
                        monologue: None,
                        blobs: Vec::new(),
                    });
                }
                batches
                    .last_mut()
                    .expect("just ensured non-empty")
                    .blobs
                    .push(overview);
            }
        }
    }
    let batches = rounds::split_produced_image_batches(batches);
    summary.batches = batches.iter().map(|batch| batch.summary.clone()).collect();
    Ok(RoundTrunk { summary, batches })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlobRecord {
    id: String,
    value: Value,
}

/// The directory a workspace keeps its sessions in.
pub fn sessions_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(HOME_DIR_NAME).join("sessions")
}

/// The per-workspace directory GeneHub owns inside the user's own project.
const HOME_DIR_NAME: &str = ".genethub";
const TOMBSTONES_DIR: &str = "tombstones";
const HISTORY_DIR: &str = "history";
const OPEN_CHECKPOINT: &str = "working/open.jsonl";
const LEGACY_OPEN_TURN: &str = "open-turn.jsonl";
const LEGACY_CHAT: &str = "chat.jsonl";
const LEGACY_CHAT_PENDING: &str = "chat.append.pending";

fn session_file_name(id: &str) -> Result<&str> {
    anyhow::ensure!(
        !id.contains(['/', '\\'])
            && matches!(
                Path::new(id).components().next(),
                Some(std::path::Component::Normal(_))
            ),
        "invalid session id"
    );
    Ok(id)
}

/// Compatibility gate for builds that still take one exclusive workspace
/// lock. Current builds hold it shared, so they can coexist with each other
/// but never double-write alongside an older daemon.
const LEGACY_OWNER_LOCK: &str = "owner.lock";
const LEGACY_OWNER_NAME: &str = "owner";

/// The file whose kernel lock decides which build may write one session.
///
/// Kept empty. A Windows exclusive lock blocks reads as well as writes, so
/// anything stored here would be unreadable by precisely the process that
/// needs it: the one that just lost the lock.
const WRITER_LOCK: &str = "writer.lock";

/// Who holds [`WRITER_LOCK`], in plain text, so the build that loses can name
/// the one to close instead of saying "something else". Diagnostics only —
/// the kernel lock decides, and this file is merely the label on it.
const WRITER_NAME: &str = "writer";

fn claim_file(
    path: PathBuf,
    lock: fn(&File, &Path) -> std::io::Result<()>,
    contended: impl FnOnce() -> anyhow::Error,
) -> Result<LockedFile> {
    let file = crate::locked_file::open_for_lock(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    LockedFile::take(file, path.clone(), lock).map_err(|error| {
        if crate::lifecycle::lock_contended(&error) {
            contended()
        } else {
            anyhow::Error::from(error).context(format!("locking {}", path.display()))
        }
    })
}

fn lock_holder(path: &Path, fallback: &str) -> String {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

pub(super) struct SessionWriter {
    _lock: LockedFile,
    next_history_frame: Mutex<Option<u64>>,
}

#[derive(Default)]
struct Homes {
    /// Project id to physical Agent/session root.
    workspaces: BTreeMap<String, Arc<WorkspaceHome>>,
    // A root lease blocks old workspace-wide writers. Session leases are
    // shared by all project registrations pointing at that same root.
    writers: BTreeMap<(PathBuf, Option<String>), Arc<SessionWriter>>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct WorkspaceHome {
    pub(crate) root: PathBuf,
    /// Stable within this physical session home and independent of the local
    /// workspace id, so another GeneHub installation can adopt the history.
    pub(crate) project_key: String,
    /// Older keys that still name this project. A `.code-workspace` file used
    /// to hash the file path; the directory is the identity now, but those
    /// conversations stay visible.
    pub(crate) aliases: Vec<String>,
}

impl WorkspaceHome {
    fn claims(&self, project_key: &str) -> bool {
        self.project_key == project_key || self.aliases.iter().any(|alias| alias == project_key)
    }
}

/// Which directory on disk belongs to each workspace id.
///
/// A conversation is about a body of code, so it is kept with that code rather
/// than in the daemon's data directory: copying a project copies its history,
/// deleting one deletes it, and an uninstall does not take it away. Only the
/// workspace registry knows where a workspace lives, so the store is told, and
/// a session whose workspace is no longer registered is not locatable at all —
/// which is the honest answer, not a path in some fallback directory.
#[derive(Clone, Default)]
pub struct WorkspaceHomes {
    homes: Arc<RwLock<Homes>>,
    registration_source: Projection,
}

impl WorkspaceHomes {
    pub fn attach(&self, workspace_id: &str, root: &Path) {
        self.attach_project(workspace_id, "folder", root);
    }

    pub fn attach_project(&self, workspace_id: &str, project_key: &str, root: &Path) {
        self.attach_project_aliased(workspace_id, project_key, &[], root);
    }

    pub fn attach_project_aliased(
        &self,
        workspace_id: &str,
        project_key: &str,
        aliases: &[String],
        root: &Path,
    ) {
        self.update_registration(
            [(
                workspace_id,
                WorkspaceHome {
                    root: root.to_path_buf(),
                    project_key: project_key.to_string(),
                    aliases: aliases.to_vec(),
                },
            )],
            [],
        );
    }

    /// Apply all roots from a confirmed registration before advancing its epoch.
    pub(crate) fn update_registration<'a>(
        &self,
        attached: impl IntoIterator<Item = (&'a str, WorkspaceHome)>,
        detached: impl IntoIterator<Item = &'a str>,
    ) {
        let Ok(mut homes) = self.registration_mut() else {
            return;
        };
        self.registration_source.confirm_observation(|| {
            let mut changed = false;
            for (id, home) in attached {
                if homes
                    .workspaces
                    .get(id)
                    .is_some_and(|known| **known == home)
                {
                    continue;
                }
                homes.workspaces.insert(id.to_owned(), Arc::new(home));
                changed = true;
            }
            for id in detached {
                changed |= homes.workspaces.remove(id).is_some();
            }
            if changed {
                let Homes {
                    writers,
                    workspaces,
                } = &mut *homes;
                let registered: HashSet<_> = workspaces
                    .values()
                    .map(|home| home.root.as_path())
                    .collect();
                writers.retain(|(root, _), _| registered.contains(root.as_path()));
            }
            changed
        });
    }

    /// Stops exposing one workspace's history without deleting any of it.
    /// Reattaching the same id and root makes every session visible again.
    pub fn detach(&self, workspace_id: &str) {
        self.update_registration([], [workspace_id]);
    }

    fn registration(&self) -> Result<std::sync::RwLockReadGuard<'_, Homes>> {
        self.homes
            .read()
            .map_err(|_| anyhow!("the workspace registry is poisoned"))
    }

    fn registration_mut(&self) -> Result<std::sync::RwLockWriteGuard<'_, Homes>> {
        self.homes
            .write()
            .map_err(|_| anyhow!("the workspace registry is poisoned"))
    }

    fn confirm_workspace(
        &self,
        id: &str,
        workspace: &Arc<WorkspaceHome>,
    ) -> Result<std::sync::RwLockReadGuard<'_, Homes>> {
        let registered = self.registration()?;
        anyhow::ensure!(
            registered
                .workspaces
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, workspace)),
            "workspace registration changed; retry"
        );
        Ok(registered)
    }

    fn workspace(&self, id: &str) -> Result<Arc<WorkspaceHome>> {
        self.registration()?
            .workspaces
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("no such workspace: {id}"))
    }

    /// Where a workspace lives on disk.
    pub fn root(&self, workspace_id: &str) -> Result<PathBuf> {
        Ok(self.workspace(workspace_id)?.root.clone())
    }

    fn project_key(&self, workspace_id: &str) -> Result<String> {
        Ok(self.workspace(workspace_id)?.project_key.clone())
    }

    fn claims_project_key(&self, workspace_id: &str, project_key: &str) -> Result<bool> {
        Ok(self
            .registration()?
            .workspaces
            .get(workspace_id)
            .is_some_and(|home| home.claims(project_key)))
    }

    fn home_dir(&self, workspace_id: &str) -> Result<PathBuf> {
        Ok(self.root(workspace_id)?.join(HOME_DIR_NAME))
    }

    fn sessions_dir(&self, workspace_id: &str) -> Result<PathBuf> {
        Ok(self.home_dir(workspace_id)?.join("sessions"))
    }

    /// Every selected physical session directory and its active project owners.
    fn session_dirs_for(&self, workspace: Option<&str>) -> Vec<(ProjectOwners, PathBuf)> {
        self.session_dirs_for_scopes(workspace.as_ref().map(std::slice::from_ref))
    }

    fn session_dirs_for_scopes(&self, scopes: Option<&[&str]>) -> Vec<(ProjectOwners, PathBuf)> {
        let Ok(homes) = self.registration() else {
            return Vec::new();
        };
        let roots = scopes.map(|ids| {
            ids.iter()
                .filter_map(|id| homes.workspaces.get(*id).map(|home| home.root.as_path()))
                .collect::<HashSet<_>>()
        });
        // Group projects in one pass. Reconciliation costs one registry walk
        // even when every project has a separate physical home.
        let mut projects_by_root: BTreeMap<&Path, Vec<_>> = BTreeMap::new();
        for (id, home) in &homes.workspaces {
            let root = home.root.as_path();
            if roots.as_ref().is_none_or(|roots| roots.contains(&root)) {
                projects_by_root
                    .entry(root)
                    .or_default()
                    .push((id.clone(), home.clone()));
            }
        }
        projects_by_root
            .into_iter()
            .map(|(root, projects)| (projects, sessions_dir(root)))
            .collect()
    }

    fn writer(
        &self,
        workspace: &str,
        session: &str,
        directory: Option<&Path>,
    ) -> Result<Option<Arc<SessionWriter>>> {
        let homes = self.registration()?;
        let home = homes
            .workspaces
            .get(workspace)
            .context("workspace registration changed")?;
        anyhow::ensure!(
            directory.is_none_or(|path| path == sessions_dir(&home.root).join(session)),
            "workspace registration changed"
        );
        Ok(homes
            .writers
            .get(&(home.root.clone(), Some(session.into())))
            .cloned())
    }

    fn holds(&self, workspace: &str, session: &str) -> bool {
        self.writer(workspace, session, None)
            .is_ok_and(|lease| lease.is_some())
    }

    fn register_writer(
        &self,
        workspace_id: &str,
        home: &Path,
        session: Option<&str>,
        acquire: impl FnOnce() -> Result<LockedFile>,
    ) -> Result<Arc<SessionWriter>> {
        let mut homes = self.registration_mut()?;
        let workspace = homes
            .workspaces
            .get(workspace_id)
            .ok_or_else(|| anyhow!("no such workspace: {workspace_id}"))?;
        anyhow::ensure!(
            workspace.root.join(HOME_DIR_NAME) == home,
            "workspace registration changed; retry"
        );
        let key = (workspace.root.clone(), session.map(str::to_owned));
        Ok(match homes.writers.entry(key) {
            std::collections::btree_map::Entry::Occupied(row) => row.get().clone(),
            std::collections::btree_map::Entry::Vacant(row) => row
                .insert(Arc::new(SessionWriter {
                    _lock: acquire()?,
                    next_history_frame: Mutex::new(None),
                }))
                .clone(),
        })
    }

    fn claim_compatibility(&self, workspace_id: &str, home: &Path) -> Result<()> {
        self.register_writer(workspace_id, home, None, || {
            claim_file(home.join(LEGACY_OWNER_LOCK), crate::fs_lock::try_lock_shared, || {
                let holder = lock_holder(&home.join(LEGACY_OWNER_NAME), "an older GeneHub");
                tracing::warn!(
                    event = "legacy_workspace_writer_contended", workspace = %workspace_id,
                    %holder, "an older GeneHub is holding the workspace-wide session lock"
                );
                anyhow!("{holder} uses the older workspace-wide session lock; close or upgrade it before writing here")
            })
        }).map(drop)
    }

    fn claim(
        &self,
        workspace_id: &str,
        session_id: &str,
        directory: &Path,
    ) -> Result<Arc<SessionWriter>> {
        let home = directory
            .parent()
            .and_then(Path::parent)
            .context("session directory has no home")?;
        self.register_writer(workspace_id, home, Some(session_id), || {
            let writer = claim_file(
                directory.join(WRITER_LOCK),
                crate::fs_lock::try_lock_exclusive,
                || {
                    let holder = lock_holder(&directory.join(WRITER_NAME), "another GeneHub");
                    tracing::warn!(
                        event = "session_writer_contended", workspace = %workspace_id,
                        session = %session_id, %holder, "another daemon is writing this session"
                    );
                    SessionWriteContended { holder }.into()
                },
            )?;
            let _ = fs::write(
                directory.join(WRITER_NAME),
                format!(
                    "{} (pid {})\n",
                    crate::channel::PRODUCT,
                    crate::host_pid::current()
                ),
            );
            Ok(writer)
        })
    }

    fn release(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        self.release_in(&self.workspace(workspace_id)?.root, session_id)
    }

    fn release_in(&self, root: &Path, session_id: &str) -> Result<()> {
        self.registration_mut()?
            .writers
            .remove(&(root.to_path_buf(), Some(session_id.into())));
        Ok(())
    }
}

type SummaryOrder = (i64, String, String);
type CatalogRows = ObjectRows<CatalogSessionRef, SummaryOrder, Arc<SessionMeta>>;
type CatalogError = (Vec<String>, String);
type RecoveryRows = Vec<std::result::Result<Arc<SessionMeta>, String>>;
// One rebuildable metadata table. Scope/order indexes contain references only;
// execution recovery still uses a fresh durable read, independently of this view.
struct PageCatalog {
    reconciled: Option<(u64, std::time::Instant)>,
    files: BTreeMap<PathBuf, CatalogFile>,
    pending: HashSet<CatalogSessionRef>,
    errors: BTreeMap<PathBuf, CatalogError>,
    error_revision: u64,
    /// One per physical `sessions/` directory, keyed by that directory.
    homes: HashMap<PathBuf, CatalogHome>,
    /// Coalesce whole-catalog sweeps and observations of the same physical home.
    sweep_locks: HashMap<Option<PathBuf>, std::sync::Weak<tokio::sync::Mutex<()>>>,
    objects: ObjectView<CatalogSessionRef, SummaryOrder, Arc<SessionMeta>>,
}

pub(crate) const ACTIVITY_PAGE_CHANGED: &str = "activity changed; restart activity pages";

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionPageScope {
    workspace: Option<String>,
    archived: bool,
    #[serde(default)]
    active_only: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionPageAnchor {
    version: u8,
    #[serde(flatten)]
    scope: SessionPageScope,
    activity_revision: Option<String>,
    at: i64,
    id: String,
    owner: String,
}

impl SessionPageAnchor {
    fn position(&self) -> (i64, &str, &str) {
        (self.at, &self.id, &self.owner)
    }
}

impl SessionPageScope {
    pub(crate) fn new(workspace: Option<String>, archived: bool, active_only: bool) -> Self {
        Self {
            workspace,
            archived,
            active_only,
        }
    }

    pub(crate) fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    pub(crate) fn includes(&self, workspace: &str, archived: bool) -> bool {
        self.workspace().is_none_or(|scope| scope == workspace) && (self.archived || !archived)
    }

    pub(crate) fn decode(&self, raw: Option<&str>) -> Result<Option<SessionPageAnchor>> {
        raw.map(|raw| {
            anyhow::ensure!(raw.len() <= 2048, "invalid page cursor");
            let cursor: SessionPageAnchor = decode_cursor(raw)?;
            anyhow::ensure!(
                cursor.version == 1 && cursor.scope == *self,
                "page cursor does not match query"
            );
            Ok(cursor)
        })
        .transpose()
    }

    /// Continue only within the same ordered active membership cut.
    pub(crate) fn activity_page(
        &self,
        items: Vec<SessionSummary>,
        before: Option<&SessionPageAnchor>,
        limit: usize,
    ) -> Result<(Vec<SessionSummary>, Option<String>)> {
        fn order(row: &SessionSummary) -> (i64, &str, &str) {
            (row.updated_at_ms, &row.id, &row.workspace_id)
        }
        let digest = object_version(
            &items
                .iter()
                .map(|row| (&row.id, &row.workspace_id, row.updated_at_ms))
                .collect::<Vec<_>>(),
        )?;
        let expected = before.and_then(|cursor| cursor.activity_revision.as_deref());
        if before.is_some() && expected != Some(&digest) {
            if crate::diagnostics::read::failure_allowed("activity_page_changed") {
                tracing::warn!(
                    event = "session_activity_page_changed",
                    scope_key = self.workspace().map(crate::diagnostics::read::key),
                    expected_revision = expected,
                    actual_revision = digest.as_str(),
                    selected_count = items.len(),
                    "activity changed between pages; restart the complete read"
                );
            }
            anyhow::bail!(ACTIVITY_PAGE_CHANGED);
        }
        let continued = items
            .into_iter()
            .filter(|item| before.is_none_or(|cursor| order(item) < cursor.position()));
        let (page, next) = self.page(continued, limit, Some(digest), order);
        tracing::debug!(
            event = "session_activity_page_served",
            continuation = before.is_some(),
            more = next.is_some(),
            rows = page.len(),
            "activity page prepared"
        );
        Ok((page, next))
    }

    pub(crate) fn page<T>(
        &self,
        items: impl IntoIterator<Item = T>,
        limit: usize,
        activity_revision: Option<String>,
        order: impl FnOnce(&T) -> (i64, &str, &str),
    ) -> (Vec<T>, Option<String>) {
        let (items, more) = take_page(items.into_iter(), limit, |_| false, std::convert::identity);
        let cursor = items.last().filter(|_| more).map(|last| {
            let (at, id, owner) = order(last);
            encode_cursor(SessionPageAnchor {
                version: 1,
                scope: self.clone(),
                activity_revision,
                at,
                id: id.to_owned(),
                owner: owner.to_owned(),
            })
        });
        (items, cursor)
    }
}

fn select_metadata_page(
    rows: &CatalogRows,
    scope: &SessionPageScope,
    before: Option<SummaryOrder>,
    limit: usize,
) -> (Vec<Arc<SessionMeta>>, Option<String>) {
    let visible = rows
        .window(before)
        .filter(|meta| scope.includes(&meta.workspace_id, meta.archived))
        .cloned();
    scope.page(visible, limit, None, |meta| meta.catalog_position())
}

/// A confirmed session row and any execution facts still waiting on disk.
pub(super) struct LiveMetadata {
    installed: Arc<SessionMeta>,
    pending: Option<SessionCheckpoint>,
    advanced_at_ms: Option<i64>,
}

impl std::ops::Deref for LiveMetadata {
    type Target = SessionMeta;
    fn deref(&self) -> &SessionMeta {
        &self.installed
    }
}

impl LiveMetadata {
    pub(super) fn new(installed: Arc<SessionMeta>) -> Self {
        Self {
            installed,
            pending: None,
            advanced_at_ms: None,
        }
    }

    pub(super) fn needs_checkpoint(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn execution(&self) -> &SessionCheckpoint {
        self.pending.as_ref().unwrap_or(&self.installed.checkpoint)
    }

    pub(super) fn stage_execution(&mut self) -> &mut SessionCheckpoint {
        self.pending
            .get_or_insert_with(|| self.installed.checkpoint.clone())
    }

    pub(super) fn mark_advanced(&mut self, at: i64) {
        self.advanced_at_ms = Some(at);
    }

    pub(super) fn confirmed(&self, store: &Store) -> Arc<SessionMeta> {
        store
            .confirmed_metadata(&self.installed.catalog_ref())
            .unwrap_or_else(|| self.installed.clone())
    }
}

impl PageCatalog {
    fn new(source: &crate::dataplane::sync::Projection) -> Self {
        Self {
            reconciled: None,
            files: BTreeMap::new(),
            pending: HashSet::new(),
            errors: BTreeMap::new(),
            error_revision: 0,
            homes: HashMap::new(),
            sweep_locks: HashMap::new(),
            objects: source.object_rows("session-catalog"),
        }
    }
}

/// Directory catalogs are swept, not walked: each pass looks only at paths
/// that are due. Hot paths are looked at every pass; every other path at
/// least once per `cold`, which bounds how late a change made by another
/// process appears in an unscoped view. A scoped read validates its own scope.
const CATALOG_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
const CATALOG_CADENCE: crate::fs_stamp::Cadence = crate::fs_stamp::Cadence {
    hot: CATALOG_SWEEP_EVERY,
    cold: std::time::Duration::from_secs(30),
    hot_for: std::time::Duration::from_secs(600),
};
/// A `sessions/` directory and its tombstones change only when a session is
/// added or removed. One the platform just touched (a project just opened, a
/// session just created there) is likely to gain more from other writers, so
/// it is looked at on every pass for a minute.
const HOME_CADENCE: crate::fs_stamp::Cadence = crate::fs_stamp::Cadence {
    hot: CATALOG_SWEEP_EVERY,
    cold: CATALOG_CADENCE.cold,
    hot_for: std::time::Duration::from_secs(60),
};
const SCOPE_REUSE: std::time::Duration = std::time::Duration::from_secs(2);

type ProjectOwners = Vec<(String, Arc<WorkspaceHome>)>;

fn missing_metadata(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn observation_current(stamp: Option<(u64, std::time::Instant)>, revision: u64) -> bool {
    stamp.is_some_and(|(observed, due)| observed == revision && std::time::Instant::now() < due)
}

/// One discovery schedule for the two directories that define membership.
#[derive(Clone)]
struct CatalogHome {
    owners: ProjectOwners,
    directories: [Option<MetadataStamp>; 2],
    error: Option<String>,
    watch: crate::fs_stamp::Watch,
    deleted: std::collections::BTreeSet<String>,
    metadata_due: Option<std::time::Instant>,
    validated: Option<(u64, std::time::Instant)>,
}

impl CatalogHome {
    fn fresh(owners: ProjectOwners) -> Self {
        Self {
            owners,
            directories: [None; 2],
            error: None,
            watch: crate::fs_stamp::Watch::now(std::time::Instant::now()),
            deleted: Default::default(),
            metadata_due: None,
            validated: None,
        }
    }
}

enum MetadataRead {
    Same(MetadataStamp),
    Changed(Option<MetadataStamp>, Option<Arc<SessionMeta>>),
    Unavailable(Option<MetadataStamp>, String),
    Missing,
    Gone,
}

type MetadataProbe = Option<(Option<MetadataStamp>, bool)>;

async fn directory_names(
    dir: &Path,
    session_listing: bool,
    budget: &mut crate::blocking::WorkBudget,
) -> std::io::Result<std::collections::BTreeSet<OsString>> {
    use crate::diagnostics::work::{FileScope, FileWork};
    let entries = {
        let _read = session_listing.then(|| FileScope::new(FileWork::CatalogDirectory));
        crate::config::ignore_not_found(fs::read_dir(dir))?
    };
    let mut names = std::collections::BTreeSet::new();
    for entry in entries.into_iter().flatten() {
        budget.checkpoint().await;
        names.insert(entry?.file_name());
    }
    Ok(names)
}

type MetadataStamp = crate::fs_stamp::Stamp;
pub(super) type ChatVersion = (PathBuf, Option<u64>, [Option<MetadataStamp>; 2]);
/// Stamps, scheduling and the last confirmed row for one metadata path.
#[derive(Default)]
struct CatalogFile {
    stamp: Option<MetadataStamp>,
    meta: Option<Arc<SessionMeta>>,
    revision: Option<u64>,
    watch: Option<crate::fs_stamp::Watch>,
}

impl PageCatalog {
    fn invalidate_reconciliation(&mut self) {
        if let Some((_, due)) = &mut self.reconciled {
            *due = std::time::Instant::now();
        }
    }

    fn home_files<'a>(
        &'a self,
        sessions: &'a Path,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a OsStr, &'a CatalogFile)> + 'a {
        self.files
            .range(sessions.to_owned()..)
            .take_while(move |(path, _)| path.starts_with(sessions))
            .filter_map(move |(path, file)| {
                let dir = path.parent().filter(|dir| dir.parent() == Some(sessions))?;
                Some((path, dir.file_name()?, file))
            })
    }

    /// This daemon just wrote `meta.json` at `path`: the index already holds
    /// it, so a sweep need not discover it, but it stays hot for a while.
    fn wrote(&mut self, path: &Path) {
        use crate::fs_stamp::Watch;
        let now = std::time::Instant::now();
        let watch = Watch::written(now, CATALOG_CADENCE);
        let due = watch.next_due();
        self.files.entry(path.to_path_buf()).or_default().watch = Some(watch);
        if let Some(home) = path
            .parent()
            .and_then(Path::parent)
            .and_then(|sessions| self.homes.get_mut(sessions))
        {
            home.metadata_due = Some(home.metadata_due.map_or(due, |known| known.min(due)));
            home.watch = Watch::written(now, HOME_CADENCE);
        }
    }

    /// Records what one home's share of a sweep found. A write this daemon
    /// made while the sweep was looking wins over what the sweep saw.
    fn apply_home(
        &mut self,
        sessions: &Path,
        mut home: CatalogHome,
        looked: Vec<(PathBuf, MetadataRead)>,
        write_revision: u64,
        validated: Option<u64>,
    ) {
        use crate::fs_stamp::Watch;
        let now = std::time::Instant::now();
        let scopes: Vec<_> = home.owners.iter().map(|(id, _)| id.clone()).collect();
        let previous = self.homes.get(sessions);
        let listing_error = home.error.clone();
        if listing_error.is_some() && previous.is_none_or(|known| known.owners != home.owners) {
            home.owners.clear();
        }
        if let Some(revision) = validated {
            home.validated = Some((revision, now + SCOPE_REUSE));
        }
        self.set_error(sessions, listing_error.map(|error| (scopes.clone(), error)));
        for (path, look) in looked {
            if self
                .files
                .get(&path)
                .and_then(|file| file.revision)
                .is_some_and(|revision| revision > write_revision)
            {
                continue;
            }
            let (stamp, changed) = match look {
                MetadataRead::Same(stamp) => (Some(stamp), false),
                MetadataRead::Changed(stamp, meta) => {
                    self.install_confirmed(path.clone(), stamp, meta, 0, &[]);
                    (stamp, true)
                }
                MetadataRead::Unavailable(stamp, error) => {
                    self.set_error(&path, Some((scopes.clone(), error)));
                    (stamp, true)
                }
                MetadataRead::Missing => (None, self.unindex(&path, None)),
                MetadataRead::Gone => {
                    self.drop_path(&path);
                    continue;
                }
            };
            // First observations are spread across the cold cadence.
            let observed = self.files.entry(path.clone()).or_default();
            match &mut observed.watch {
                Some(watch) => watch.looked(stamp.as_ref(), changed, now, CATALOG_CADENCE),
                new => *new = Some(Watch::first(&path, stamp, now, CATALOG_CADENCE, false)),
            }
        }
        let mut next_due = None;
        let mut local_write = false;
        for (_, name, file) in self.home_files(sessions) {
            local_write |= file
                .revision
                .is_some_and(|revision| revision > write_revision);
            if !home.deleted.contains(name.to_string_lossy().as_ref()) {
                let due = file.watch.as_ref().map_or(now, Watch::next_due);
                next_due = Some(next_due.map_or(due, |known: std::time::Instant| known.min(due)));
            }
        }
        if local_write {
            home.watch = Watch::written(now, HOME_CADENCE);
            home.watch.hurry(now);
        }
        home.metadata_due = next_due;
        self.homes.insert(sessions.to_owned(), home);
    }

    /// A `sessions/` directory no project uses any more.
    fn forget_home(&mut self, sessions: &Path) {
        self.homes.remove(sessions);
        let paths: Vec<_> = self
            .home_files(sessions)
            .map(|(path, _, _)| path.clone())
            .collect();
        for path in paths {
            self.drop_path(&path);
        }
        self.set_error(sessions, None);
    }

    /// Removes the old indexes before replacing or forgetting a file.
    fn unindex(&mut self, path: &Path, replacement: Option<&SessionMeta>) -> bool {
        self.set_error(path, None);
        let Some(file) = self.files.get_mut(path) else {
            return false;
        };
        let changed = file.revision.take().is_some();
        file.stamp = None;
        let Some(old) = file.meta.take() else {
            return changed;
        };
        let key = old.catalog_ref();
        if self
            .objects
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(&old, &current))
            && replacement
                .is_none_or(|next| next.id != old.id || next.workspace_id != old.workspace_id)
        {
            self.pending.remove(&key);
            self.objects.remove(key);
        }
        true
    }

    fn drop_path(&mut self, path: &Path) {
        self.unindex(path, None);
        self.files.remove(path);
    }

    fn install_confirmed(
        &mut self,
        path: PathBuf,
        stamp: Option<MetadataStamp>,
        mut meta: Option<Arc<SessionMeta>>,
        revision: u64,
        sources: &[&crate::dataplane::sync::Projection],
    ) -> Option<&Arc<SessionMeta>> {
        let previous = self.files.get(&path).filter(|file| file.revision.is_some());
        if let Some(previous) = previous.filter(|previous| previous.meta == meta) {
            meta = previous.meta.clone();
            self.set_error(&path, None);
        } else {
            self.unindex(&path, meta.as_deref());
            if let Some(meta) = &meta {
                let key = meta.catalog_ref();
                self.pending.remove(&key);
                if meta.has_pending_interaction() {
                    self.pending.insert(key.clone());
                }
                self.objects
                    .put_in_commit(key, meta.catalog_order(), meta.clone(), sources);
            }
        }
        let file = self.files.entry(path).or_default();
        file.stamp = stamp;
        file.meta = meta;
        file.revision = Some(revision);
        file.meta.as_ref()
    }
    fn set_error(&mut self, path: &Path, next: Option<CatalogError>) {
        if self.errors.get(path) != next.as_ref() {
            self.error_revision += 1;
            match next {
                Some(error) => {
                    self.errors.insert(path.to_owned(), error);
                }
                None => {
                    self.errors.remove(path);
                }
            }
        }
    }

    fn scope_errors(&self) -> Vec<CatalogScopeError> {
        let mut errors: Vec<_> = self
            .errors
            .values()
            .flat_map(|(ids, reason)| {
                let message: String = reason.chars().take(1000).collect();
                ids.iter()
                    .cloned()
                    .map(Some)
                    .chain(ids.is_empty().then_some(None))
                    .map(move |workspace_id| CatalogScopeError {
                        workspace_id,
                        message: message.clone(),
                    })
            })
            .collect();
        errors.sort_by(|a, b| (&a.workspace_id, &a.message).cmp(&(&b.workspace_id, &b.message)));
        errors.dedup();
        errors
    }

    fn check_scope(&self, workspace: Option<&str>) -> Result<()> {
        if let Some((_, reason)) = self
            .errors
            .values()
            .find(|(scopes, _)| workspace.is_none_or(|id| scopes.iter().any(|s| s == id)))
        {
            anyhow::bail!("{reason}");
        }
        Ok(())
    }
}

pub(super) type DirectoryCut = (
    ObjectWindow<Arc<SessionMeta>>,
    HashSet<String>,
    Option<String>,
    Vec<CatalogScopeError>,
);

#[derive(Clone)]
pub struct Store {
    homes: WorkspaceHomes,
    page_catalog: Arc<std::sync::Mutex<PageCatalog>>,
    pub(super) summary_source: crate::dataplane::sync::Projection,
}

impl Store {
    pub fn new(homes: WorkspaceHomes) -> Self {
        let summary_source = crate::dataplane::sync::Projection::default();
        Store {
            homes,
            page_catalog: Arc::new(std::sync::Mutex::new(PageCatalog::new(&summary_source))),
            summary_source,
        }
    }

    fn catalog(&self) -> Result<std::sync::MutexGuard<'_, PageCatalog>> {
        self.page_catalog
            .lock()
            .map_err(|_| anyhow!("page catalog poisoned"))
    }

    pub(super) fn published_summary(
        &self,
        meta: &SessionMeta,
        status: SessionStatus,
        activity: Option<i64>,
        pending: Option<&[PermissionRequest]>,
    ) -> SessionSummary {
        let mut summary = meta.summary_with_activity(status, activity);
        summary.coordination = self
            .homes
            .home_dir(&meta.workspace_id)
            .ok()
            .and_then(|home| super::coordination::read(&self.summary_source, &home, &meta.id));
        if let Some(pending) = pending {
            summary.interaction_summary = Some(interaction_summary(pending));
        }
        summary
    }

    pub fn session_dir(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        self.ensure_not_deleted(workspace_id, session_id)?;
        self.raw_session_dir(workspace_id, session_id)
    }

    fn creation_intent(
        &self,
        workspace_id: &str,
        operation: &str,
        parameters: &Value,
    ) -> Result<(String, PathBuf, Value)> {
        if operation.is_empty()
            || operation.len() > 128
            || !operation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            anyhow::bail!("creationId must contain 1-128 ASCII letters, digits, '.', '_' or '-'");
        }
        let key = self.homes.project_key(workspace_id)?;
        let digest = Sha256::digest(serde_json::to_vec(&("session.create.v1", key, operation))?);
        // Keep the established 128-bit Session ID spelling (including Windows
        // path lengths); the immutable parameters also fence a hash collision.
        let hash = format!("{:x}", digest);
        let sid = format!("s_{}", &hash[..32]);
        let dir = self.session_dir(workspace_id, &sid)?;
        let expected = serde_json::json!({"operation": operation, "parameters": parameters});
        Ok((sid, dir, expected))
    }

    fn check_creation_intent(path: &Path, expected: &Value) -> Result<bool> {
        let Some(found): Option<Value> = FileTableAdapter(path).read()? else {
            return Ok(false);
        };
        anyhow::ensure!(
            &found == expected,
            "creationId already belongs to different parameters"
        );
        Ok(true)
    }

    fn read_committed_creation(
        &self,
        workspace_id: &str,
        sid: &str,
        dir: &Path,
    ) -> Result<Option<SessionMeta>> {
        if !dir.join("meta.json").try_exists()? {
            return Ok(None);
        }
        let meta = self.load_meta(workspace_id, sid)?;
        anyhow::ensure!(
            meta.openable(),
            "creation was written by a newer session format"
        );
        Ok(Some(meta))
    }

    pub(super) fn committed_creation(
        &self,
        workspace_id: &str,
        operation: &str,
        parameters: &Value,
    ) -> Result<Option<SessionMeta>> {
        let (sid, dir, expected) = self.creation_intent(workspace_id, operation, parameters)?;
        if !Self::check_creation_intent(&dir.join("creation.json"), &expected)? {
            return Ok(None);
        }
        self.read_committed_creation(workspace_id, &sid, &dir)
    }

    /// Reserve an operation's deterministic SID before it can receive input.
    /// The existing per-session writer lock excludes other daemon writers;
    /// the caller serializes local creation. Intent survives every later crash.
    pub(super) fn reserve_creation(
        &self,
        workspace_id: &str,
        operation: &str,
        parameters: &Value,
    ) -> Result<(String, Option<SessionMeta>)> {
        let (sid, dir, expected) = self.creation_intent(workspace_id, operation, parameters)?;
        let intent = dir.join("creation.json");
        if Self::check_creation_intent(&intent, &expected)? {
            if let Some(meta) = self.read_committed_creation(workspace_id, &sid, &dir)? {
                return Ok((sid, Some(meta)));
            }
        }
        self.prepare_write(workspace_id, &sid, &dir)?;
        if !Self::check_creation_intent(&intent, &expected)? {
            FileTableAdapter(&intent).replace(&expected, false)?;
        }
        let meta = self.read_committed_creation(workspace_id, &sid, &dir)?;
        Ok((sid, meta))
    }

    /// Where the workspace itself lives, for mapping absolute tool paths back
    /// onto workspace-relative ones.
    pub fn workspace_root(&self, workspace_id: &str) -> Result<PathBuf> {
        self.homes.root(workspace_id)
    }

    /// Everything the daemon owns for one Space, sessions included. Component
    /// storage that must outlive a single conversation lives here.
    pub fn space_home(&self, workspace_id: &str) -> Result<PathBuf> {
        self.homes.home_dir(workspace_id)
    }

    fn raw_session_dir(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        Ok(self
            .homes
            .sessions_dir(workspace_id)?
            .join(session_file_name(session_id)?))
    }

    fn tombstone_path(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        let id = session_file_name(session_id)?;
        Ok(self
            .homes
            .home_dir(workspace_id)?
            .join(TOMBSTONES_DIR)
            .join(format!("{id}.json")))
    }

    fn is_deleted(&self, workspace_id: &str, session_id: &str) -> Result<bool> {
        self.tombstone_path(workspace_id, session_id)?
            .try_exists()
            .map_err(Into::into)
    }

    fn ensure_not_deleted(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        if self.is_deleted(workspace_id, session_id)? {
            return Err(SessionDeleted.into());
        }
        Ok(())
    }

    /// Claims a session for work that may touch adapter scratch. Forking uses
    /// this to choose native checkpointing only when the source is writable.
    pub fn claim_session(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        let dir = self.raw_session_dir(workspace_id, session_id)?;
        self.prepare_write(workspace_id, session_id, &dir).map(drop)
    }

    /// The blob overview rows a fork brought with it: thumbnails and blob
    /// references, never payloads. Persisted as one JSON value per line so the
    /// forked session keeps its picture strip and — while the source session
    /// stays reachable — the refs needed to drill into originals.
    pub fn save_fork_appendix(
        &self,
        workspace_id: &str,
        session_id: &str,
        rows: &[genehub_proto::BlobOverview],
    ) -> Result<()> {
        let path = self.writable_session_file(workspace_id, session_id, "fork-appendix.jsonl")?;
        save_history_rows(&path, rows)
    }

    pub fn load_fork_appendix(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Vec<genehub_proto::BlobOverview>> {
        let path = self
            .session_dir(workspace_id, session_id)?
            .join("fork-appendix.jsonl");
        let Some(file) = open_history_file(&path)? else {
            return Ok(Vec::new());
        };
        serde_json::Deserializer::from_reader(BufReader::new(file))
            .into_iter::<genehub_proto::BlobOverview>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn round_paths(&self, workspace: &str, session: &str, ord: u32) -> Result<[PathBuf; 2]> {
        Ok(round_paths(&self.session_dir(workspace, session)?, ord))
    }

    /// A legacy log with gaps can still have physical trunks at those ordinals.
    pub(super) fn unused_round_ordinal(
        &self,
        owner: &CatalogSessionRef,
        mut ord: u32,
    ) -> Result<u32> {
        let path = self.session_dir(&owner.workspace_id, &owner.id)?;
        loop {
            let [legacy, archive] = round_paths(&path, ord);
            if !legacy.try_exists()? && !archive.try_exists()? {
                return Ok(ord);
            }
            ord = ord.checked_add(1).context("session round limit reached")?;
        }
    }

    fn blob_dir(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        Ok(self.session_dir(workspace_id, session_id)?.join("blobs"))
    }

    /// Private per-session scratch space for adapters.
    pub fn scratch_dir(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        Ok(self.session_dir(workspace_id, session_id)?.join("state"))
    }

    /// The adapter's scratch space, ready to be written into.
    pub fn make_scratch_dir(&self, workspace_id: &str, session_id: &str) -> Result<PathBuf> {
        let dir = self.scratch_dir(workspace_id, session_id)?;
        self.prepare_write(workspace_id, session_id, &dir)?;
        Ok(dir)
    }

    fn writable_session_file(&self, workspace: &str, session: &str, name: &str) -> Result<PathBuf> {
        let dir = self.session_dir(workspace, session)?;
        self.prepare_write(workspace, session, &dir)?;
        Ok(dir.join(name))
    }

    /// The one gate every session write passes through: establishes the
    /// GeneHub home, creates the target directory, then claims that session.
    ///
    /// Reads deliberately do not come here. A build that cannot write a
    /// workspace can still show every conversation in it.
    pub(super) fn prepare_write(
        &self,
        workspace_id: &str,
        session_id: &str,
        dir: &Path,
    ) -> Result<Arc<SessionWriter>> {
        self.ensure_not_deleted(workspace_id, session_id)?;
        let home = self.homes.home_dir(workspace_id)?;
        let session_dir = self.raw_session_dir(workspace_id, session_id)?;
        let writer = self
            .homes
            .writer(workspace_id, session_id, Some(&session_dir))?;
        if writer.is_none() {
            self.establish_home(&home)?;
            self.homes.claim_compatibility(workspace_id, &home)?;
        }
        if !dir.exists() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            for path in dir.ancestors().take_while(|path| path.starts_with(&home)) {
                crate::config::restrict_dir_to_owner(path)?;
            }
        }
        if let Some(writer) = writer {
            return Ok(writer);
        }
        fs::create_dir_all(&session_dir)?;
        crate::config::restrict_dir_to_owner(&session_dir)?;
        let writer = self.homes.claim(workspace_id, session_id, &session_dir)?;
        // A deleter can publish while we acquire the writer.
        if let Err(error) = self.ensure_not_deleted(workspace_id, session_id) {
            self.homes.release(workspace_id, session_id)?;
            return Err(error);
        }
        Ok(writer)
    }

    /// Two things have to be true of a workspace's GeneHub home before any
    /// session lands in it. It must be owner-only, because conversations were
    /// owner-only when they lived under the daemon's data directory and moving
    /// them into a project must not quietly widen who can read them. And it
    /// must be invisible to the project's own version control, or the first
    /// thing a user sees after their first message is their own `git status`
    /// full of session files.
    fn establish_home(&self, home: &Path) -> Result<()> {
        if !home.exists() {
            fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
            crate::config::restrict_dir_to_owner(home)?;
        }
        let ignore = home.join(".gitignore");
        if !ignore.exists() {
            fs::write(&ignore, "*\n").with_context(|| format!("writing {}", ignore.display()))?;
        }
        let rgignore = home.join(".rgignore");
        if !rgignore.exists() {
            fs::write(
                &rgignore,
                "!sessions/**\nsessions/*/blobs/\nsessions/*/state/\nsessions/*/images/\nsessions/*/artifacts/\nsessions/*/preview-review-images/\n",
            )
            .with_context(|| format!("writing {}", rgignore.display()))?;
        }
        Ok(())
    }

    // -- meta ---------------------------------------------------------------

    /// Writes the meta, stamping it with the layout this build writes.
    ///
    /// The stamp is applied here rather than by the caller so that "the file
    /// says what wrote it" cannot be forgotten at one of the dozen places a
    /// session is touched.
    pub fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        self.commit_metadata(meta.clone(), None, None, None, |_| {})
    }

    pub(super) fn commit_live_metadata<T>(
        &self,
        current: &mut LiveMetadata,
        source: &Projection,
        edit: impl FnOnce(&SessionMeta, &mut SessionMeta) -> Result<(T, bool)>,
    ) -> Result<(Arc<SessionMeta>, T)> {
        let mut catalog = self.catalog()?;
        let known = catalog
            .objects
            .get(&current.installed.catalog_ref())
            .unwrap_or_else(|| current.installed.clone());
        let mut next = (*known).clone();
        if let Some(checkpoint) = &current.pending {
            next.checkpoint.clone_from(checkpoint);
        }
        if let Some(at) = current.advanced_at_ms {
            next.updated_at_ms = next.updated_at_ms.max(at);
        }
        let (result, changed) = edit(&known, &mut next)?;
        if !changed {
            current.installed = known.clone();
            return Ok((known, result));
        }
        self.commit_metadata(next, None, Some(source), Some(&mut catalog), |installed| {
            *current = LiveMetadata::new(installed);
        })?;
        Ok((current.installed.clone(), result))
    }

    fn commit_metadata(
        &self,
        mut candidate: SessionMeta,
        expected: Option<&SessionMeta>,
        additional_source: Option<&Projection>,
        authority: Option<&mut PageCatalog>,
        install_additional: impl FnOnce(Arc<SessionMeta>),
    ) -> Result<()> {
        candidate.format = SESSION_FORMAT;
        let meta = &candidate;
        let workspace = self.homes.workspace(&meta.workspace_id)?;
        let path = self.writable_session_file(&meta.workspace_id, &meta.id, "meta.json")?;
        let mut value = serde_json::to_value(meta)?;
        value["projectKey"] = Value::String(workspace.project_key.clone());
        let body = serde_json::to_vec_pretty(&value)?;
        let mut acquired;
        let cache = match authority {
            Some(cache) => cache,
            None => {
                acquired = self.catalog()?;
                &mut *acquired
            }
        };
        self.ensure_not_deleted(&meta.workspace_id, &meta.id)?;
        // Hold registration through publication of the installed record.
        let mut registration = None;
        let summary = &self.summary_source;
        let sources = [summary, additional_source.unwrap_or(summary)];
        let sources = &sources[..1 + usize::from(additional_source.is_some())];
        Projection::commit_confirmed_many(
            sources,
            || {
                if let Some(expected) = expected {
                    anyhow::ensure!(
                        self.load_meta(&candidate.workspace_id, &candidate.id)? == *expected,
                        "session metadata changed during title repair"
                    );
                }
                let registered = registration.insert(
                    self.homes
                        .confirm_workspace(&candidate.workspace_id, &workspace)?,
                );
                let owner = Self::metadata_owner(
                    registered
                        .workspaces
                        .iter()
                        .filter(|(_, home)| home.root == workspace.root),
                    &workspace.project_key,
                )
                .expect("current workspace claims its project key")
                .to_owned();
                if candidate.history_only {
                    self.preserve_legacy_meta(&path)?;
                }
                observe_write(
                    FileWork::SessionMetaCommit,
                    &candidate.id,
                    body.len(),
                    || crate::config::save_private_confirmed(&path, &body),
                )?;
                Ok((Arc::new(candidate), owner))
            },
            |confirmed| {
                let (confirmed, owner) = confirmed;
                let shared = owner == confirmed.workspace_id && !confirmed.history_only;
                let mut projected = confirmed.clone();
                if !shared {
                    // Catalog aliases and read-only history have their own presentation fields.
                    let metadata = Arc::make_mut(&mut projected);
                    metadata.workspace_id = owner;
                    metadata.clear_retired_execution();
                }
                let indexed = cache.install_confirmed(
                    path.clone(),
                    MetadataStamp::read(&path),
                    Some(projected),
                    self.summary_source.revision() + 1,
                    sources,
                );
                let confirmed = indexed.filter(|_| shared).cloned().unwrap_or(confirmed);
                cache.wrote(&path);
                install_additional(confirmed);
            },
        )
    }

    fn preserve_legacy_meta(&self, path: &Path) -> Result<()> {
        let Some(raw) = crate::config::ignore_not_found(fs::read(path))? else {
            return Ok(());
        };
        if serde_json::from_slice::<MetaHeader>(&raw)?.legacy_execution() {
            let name = format!(
                "meta.legacy-workflow-{}.json",
                uuid::Uuid::new_v4().simple()
            );
            crate::config::save_private(&path.with_file_name(name), &raw)?;
        }
        Ok(())
    }

    pub fn load_meta(&self, workspace_id: &str, session_id: &str) -> Result<SessionMeta> {
        let path = self
            .session_dir(workspace_id, session_id)?
            .join("meta.json");
        self.read_metadata(&path, session_id, |_| Some(workspace_id))?
            .ok_or_else(|| anyhow!("no metadata owner for session {session_id}"))
    }

    /// Both point reads and catalog observation check ownership against the
    /// header from the same bytes they deserialize.
    fn read_metadata<'a>(
        &self,
        path: &Path,
        session_id: &str,
        owner: impl FnOnce(&str) -> Option<&'a str>,
    ) -> Result<Option<SessionMeta>> {
        let raw =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let header: MetaHeader = serde_json::from_str(&raw)
            .with_context(|| format!("reading the header of {}", path.display()))?;
        owner(&header.project_key)
            .map(|workspace_id| self.load_meta_from(workspace_id, session_id, &raw, header))
            .transpose()
    }

    fn load_meta_from(
        &self,
        workspace_id: &str,
        session_id: &str,
        raw: &str,
        header: MetaHeader,
    ) -> Result<SessionMeta> {
        if !header.project_key.is_empty()
            && !self
                .homes
                .claims_project_key(workspace_id, &header.project_key)?
        {
            anyhow::bail!("session {session_id} belongs to another workspace");
        }
        if header.format > SESSION_FORMAT {
            return Ok(SessionMeta::unopenable(
                session_id.to_string(),
                workspace_id.to_string(),
                self.homes.root(workspace_id)?,
                header,
            ));
        }
        let mut meta: SessionMeta = serde_json::from_str(raw)?;
        anyhow::ensure!(meta.id == session_id, "ID does not match its directory");
        // A legacy execution binding is interpreted only by this disk reader.
        // No old prompt, native continuation or delivery obligation is executed.
        if header.legacy_execution() {
            meta.history_only = true;
            if !meta
                .labels
                .iter()
                .any(|label| label == SESSION_STARTED_LABEL)
            {
                meta.labels.push(SESSION_STARTED_LABEL.into());
            }
        }
        meta.clear_retired_execution();

        meta.workspace_id = workspace_id.to_string();
        meta.format = header.format;
        Ok(meta)
    }

    /// Stage into the unused slot. Only the following metadata commit
    /// selects the new bytes; a stopped or rejected commit cannot change the seed.
    pub(super) fn stage_context_seed(
        &self,
        current: &SessionMeta,
        mut seed: ContextSeed,
    ) -> Result<u64> {
        let generation = current
            .context_seed_generation
            .unwrap_or(0)
            .checked_add(1)
            .context("context seed generation exhausted")?;
        seed.generation = Some(generation);
        let path = self.writable_session_file(
            &current.workspace_id,
            &current.id,
            seed_file(seed.generation),
        )?;
        let saved = self.load_meta(&current.workspace_id, &current.id)?;
        anyhow::ensure!(
            saved.context_seed_generation == current.context_seed_generation,
            "confirmed context seed changed; reload the Session"
        );
        Self::write_seed(&path, &seed)?;
        Ok(generation)
    }

    pub(super) fn save_seed(&self, owner: &CatalogSessionRef, seed: &ContextSeed) -> Result<()> {
        let path =
            self.writable_session_file(&owner.workspace_id, &owner.id, seed_file(seed.generation))?;
        Self::write_seed(&path, seed)
    }

    fn write_seed(path: &Path, seed: &ContextSeed) -> Result<()> {
        crate::config::save_private_confirmed(path, &serde_json::to_vec_pretty(seed)?)
    }

    pub(super) fn context_seed(&self, meta: &SessionMeta) -> Result<Option<ContextSeed>> {
        let generation = meta.context_seed_generation;
        let path = self
            .session_dir(&meta.workspace_id, &meta.id)?
            .join(seed_file(generation));
        let seed: Option<ContextSeed> = crate::config::read_optional_json(&path)?;
        // A reader that captured an older binding cannot use bytes from a slot
        // already reused by a later binding. Missing stamped seeds fail closed too.
        anyhow::ensure!(
            seed.as_ref().and_then(|seed| seed.generation) == generation,
            "confirmed context seed changed or is missing; reload the Session"
        );
        Ok(seed)
    }

    #[cfg(test)]
    pub(super) fn load_seed(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Option<ContextSeed>> {
        self.context_seed(&self.load_meta(workspace_id, session_id)?)
    }

    /// Every session of every registered workspace, newest first.
    ///
    /// A workspace the user has not opened on this machine contributes nothing,
    /// because its directory is the only place its sessions exist.
    ///
    /// Sessions a newer build wrote are listed too, marked as unopenable. They
    /// are the user's conversations sitting in the user's own folder, so the
    /// answer to "where did my chats go" has to be visible rather than an empty
    /// list, even though this build cannot show what is inside them.
    pub async fn list_meta_for_recovery(&self) -> Result<Vec<SessionMeta>> {
        let scan = self.fresh_metadata_scan(None).await?;
        let mut rows: Vec<_> = scan
            .into_iter()
            .filter_map(Result::ok)
            .map(Arc::unwrap_or_clone)
            .collect();
        rows.sort_by_key(|m| std::cmp::Reverse(m.updated_at_ms));
        Ok(rows)
    }

    pub(super) async fn imported_source_keys(&self, workspace: &str) -> Result<HashSet<String>> {
        let scan = self.fresh_metadata_scan(Some(&[workspace])).await?;
        Ok(scan
            .into_iter()
            .filter_map(Result::ok)
            .filter(|meta| meta.workspace_id == workspace)
            .filter_map(|meta| Some(meta.imported.as_ref()?.source_key.clone()))
            .collect())
    }

    pub(crate) async fn session_counts(
        &self,
        workspace: &str,
    ) -> Result<genehub_proto::SessionCounts> {
        self.read_catalog(Some(workspace), |_, rows| {
            let mut counts = genehub_proto::SessionCounts::default();
            for meta in rows.ordered().filter(|meta| meta.workspace_id == workspace) {
                counts.archived += u32::from(meta.archived);
                counts.unarchived += u32::from(!meta.archived);
            }
            counts
        })
        .await
    }

    fn commit_deleted(
        &self,
        workspace_id: &str,
        workspace: &Arc<WorkspaceHome>,
        directory: &Path,
        durably_delete: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let path = directory.join("meta.json");
        let mut catalog = self.catalog()?;
        self.summary_source.confirm_change(|| {
            let _registered = self.homes.confirm_workspace(workspace_id, workspace)?;
            durably_delete()?;
            catalog.invalidate_reconciliation();
            // Fence observations made before the durable deletion until the next sweep.
            catalog.install_confirmed(
                path.clone(),
                None,
                None,
                self.summary_source.revision() + 1,
                &[],
            );
            let now = std::time::Instant::now();
            if let Some(watch) = catalog
                .files
                .get_mut(&path)
                .and_then(|file| file.watch.as_mut())
            {
                watch.hurry(now);
            }
            if let Some(home) = directory
                .parent()
                .and_then(|sessions| catalog.homes.get_mut(sessions))
            {
                home.watch.hurry(now);
                home.metadata_due = Some(now);
            }
            Ok(((), true))
        })
    }

    pub(super) async fn metadata_page(
        &self,
        scope: &SessionPageScope,
        before: Option<&SessionPageAnchor>,
        limit: usize,
        live: Option<Vec<CatalogSessionRef>>,
    ) -> Result<(Vec<Arc<SessionMeta>>, Option<String>)> {
        let workspace = scope.workspace();
        let select = |cache: &PageCatalog, rows: &CatalogRows, active: Option<HashSet<_>>| {
            cache.check_scope(workspace)?;
            Ok(match active {
                Some(keys) => (rows.newest_subset(&keys), None),
                None => {
                    select_metadata_page(rows, scope, before.map(|anchor| {
                        let (at, id, owner) = anchor.position();
                        (at, id.to_owned(), owner.to_owned())
                    }), limit)
                }
            })
        };
        if let Some(live) = live {
            self.with_activity(Some(scope), live, |cache, rows, keys| {
                select(cache, rows, Some(keys))
            })
            .await
        } else {
            self.read_catalog(workspace, |cache, rows| select(cache, rows, None))
                .await?
        }
    }

    async fn with_activity<T>(
        &self,
        scope: Option<&SessionPageScope>,
        live: Vec<CatalogSessionRef>,
        select: impl FnOnce(&PageCatalog, &CatalogRows, HashSet<CatalogSessionRef>) -> Result<T>,
    ) -> Result<T> {
        let workspace = scope.and_then(SessionPageScope::workspace);
        // Observe coordination before taking the confirmed catalog guard.
        let mut keys: HashSet<_> = live.into_iter().collect();
        let mut unknown = HashSet::new();
        for (owners, sessions) in self.homes.session_dirs_for(workspace) {
            let home = sessions.parent().expect("sessions have a home");
            let Some(ids) = super::coordination::candidates(&self.summary_source, home) else {
                unknown.extend(owners.into_iter().map(|(id, _)| id));
                continue;
            };
            for (workspace_id, _) in owners {
                keys.extend(ids.iter().map(|id| CatalogSessionRef {
                    workspace_id: workspace_id.clone(),
                    id: id.clone(),
                }));
            }
        }
        self.read_catalog(workspace, |cache, rows| {
            keys.extend(cache.pending.iter().cloned());
            // An unavailable coordinator makes its entire scope unknown.
            if !unknown.is_empty() {
                keys.extend(
                    rows.window(None)
                        .filter(|meta| unknown.contains(&meta.workspace_id))
                        .map(|meta| meta.catalog_ref()),
                );
            }
            keys.retain(|key| {
                rows.get(key).is_some_and(|meta| {
                    scope.is_none_or(|scope| scope.includes(&meta.workspace_id, meta.archived))
                })
            });
            select(cache, rows, keys)
        })
        .await?
    }

    pub(super) fn writes_session(&self, workspace_id: &str, session_id: &str) -> bool {
        self.homes.holds(workspace_id, session_id)
    }

    /// Lets another daemon write a session this one only touched to stop it.
    pub(super) fn release_session(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        self.homes.release(workspace_id, session_id)
    }

    /// Sessions, loaded or not, that still owe the user an answer.
    pub(super) async fn pending_interactions(&self, workspaces: &[String]) -> Result<Vec<String>> {
        let scopes: Vec<_> = workspaces.iter().map(String::as_str).collect();
        let scan = self.fresh_metadata_scan(Some(&scopes)).await?;
        Ok(scan
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .filter(|meta| {
                scopes.contains(&meta.workspace_id.as_str())
                    && !meta.execution_retired
                    && meta.has_pending_interaction()
            })
            .map(|meta| meta.id.clone())
            .collect())
    }

    /// Confirm activity once for all views affected by the event.
    pub(super) fn note_activity(
        &self,
        session: CatalogSessionRef,
        source: &crate::dataplane::sync::Projection,
        visible: bool,
        refresh_session: bool,
    ) {
        let cache = self.page_catalog.lock();
        let sources = [&self.summary_source, source];
        let affected = &sources[..1 + usize::from(visible || refresh_session)];
        let quiet = (!visible).then_some(&self.summary_source);
        crate::dataplane::sync::Projection::confirm_observation_many(affected, quiet, || {
            let edited = cache.is_ok_and(|cache| cache.objects.edit(&session, |_| ()).is_some());
            edited || visible || refresh_session
        });
    }

    /// Sessions in `workspaces` that changed after `since` (a sequence from
    /// this daemon's `token`), oldest change first and at most `limit`. Reads
    /// the index only: this daemon's own writes are already in it, and other
    /// writers appear once the background sweep has looked at them.
    pub(super) async fn catalog_changes(
        &self,
        read: &SourceRead<'_>,
        workspaces: &HashSet<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<ChangePage<CatalogSessionRef, Arc<SessionMeta>>> {
        read.changes(since, async |since| {
            self.read_catalog(None, |_, rows| {
                rows.page(since, limit, |key| {
                    workspaces.contains(key.workspace_id.as_str())
                })
            })
            .await
        })
        .await
    }

    pub(super) fn confirmed_metadata(&self, key: &CatalogSessionRef) -> Option<Arc<SessionMeta>> {
        self.page_catalog.lock().ok()?.objects.get(key)
    }

    pub(super) fn metadata_source(
        &self,
        key: CatalogSessionRef,
    ) -> crate::dataplane::sync::Projection {
        self.page_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .objects
            .source(key)
    }

    /// Head membership, changed rows and uncertain scopes describe one cut.
    pub(super) async fn confirmed_window(
        &self,
        after: Option<u64>,
        known: Vec<(&str, CatalogSessionRef, bool)>,
        live: Vec<CatalogSessionRef>,
        history: Option<bool>,
        limit: usize,
        references: &crate::dataplane::sync::ConfirmedObjects,
    ) -> Result<DirectoryCut> {
        self.with_activity(None, live, |cache, index, mut wanted| {
            let errors = cache.scope_errors();
            let (head, cursor) = history
                .filter(|_| errors.is_empty())
                .map(|archived| {
                    let scope = SessionPageScope::new(None, archived, false);
                    select_metadata_page(index, &scope, None, limit)
                })
                .unwrap_or_default();
            let mut head_keys = HashSet::with_capacity(head.len());
            for meta in head {
                let key = meta.directory_key()?;
                if !references.contains_key(&key) {
                    wanted.insert(meta.catalog_ref());
                }
                head_keys.insert(key);
            }
            let rows = index.observe_window(after, known, wanted, |key| {
                errors.iter().any(|error| {
                    error
                        .workspace_id
                        .as_ref()
                        .is_none_or(|id| id == &key.workspace_id)
                })
            });
            Ok((rows, head_keys, cursor, errors))
        })
        .await
    }

    /// Select from one cut of the observed roster and its confirmed object rows.
    async fn read_catalog<T>(
        &self,
        workspace: Option<&str>,
        select: impl FnOnce(&PageCatalog, &CatalogRows) -> T,
    ) -> Result<T> {
        let read = |cache: &PageCatalog| cache.objects.read(|rows| select(cache, rows));
        // Once the registered homes are loaded, all-scope reads use the confirmed
        // projection. Only a scoped read validates its physical home on demand.
        if workspace.is_none() {
            let cache = self.catalog()?;
            if cache
                .reconciled
                .is_some_and(|(observed, _)| observed == self.homes_revision())
            {
                return Ok(read(&cache));
            }
        }
        self.reconcile_observation(workspace).await?;
        Ok(read(&*self.catalog()?))
    }

    pub(super) async fn observe_catalog(&self) -> Result<()> {
        let result = self.reconcile_observation(None).await;
        if self.summary_source.has_watchers() {
            let mut budget = crate::blocking::WorkBudget::new();
            for (_, sessions) in self.homes.session_dirs_for(None) {
                budget.checkpoint().await;
                super::coordination::observe(
                    &self.summary_source,
                    sessions.parent().expect("sessions have a home"),
                );
            }
        }
        result
    }

    /// Discovery sweeps all homes on their cadence. A scoped read instead
    /// shares its physical home's short validation window.
    pub(super) async fn reconcile_observation(&self, workspace: Option<&str>) -> Result<()> {
        let _sweep = if workspace.is_none() {
            let sweep = crate::blocking::shared_entry(&mut self.catalog()?.sweep_locks, None);
            Some(
                crate::diagnostics::read::observe("catalog_global_lock", None, None, async move {
                    Ok(sweep.lock_owned().await)
                })
                .await?,
            )
        } else {
            None
        };
        let operation = if workspace.is_some() {
            "catalog_scope_refresh"
        } else {
            "catalog_global_refresh"
        };
        crate::diagnostics::read::observe(operation, workspace, None, async {
            loop {
                let revision = self.homes_revision();
                let directory = workspace
                    .map(|id| self.homes.sessions_dir(id))
                    .transpose()?;
                {
                    let cache = self.catalog()?;
                    let stamp = directory.as_ref().map_or(cache.reconciled, |path| {
                        cache.homes.get(path).and_then(|home| home.validated)
                    });
                    if observation_current(stamp, revision) && self.homes_revision() == revision {
                        return Ok(());
                    }
                }
                if self
                    .sweep_catalog(workspace.as_ref().map(std::slice::from_ref), revision, None)
                    .await?
                {
                    return Ok(());
                }
            }
        })
        .await
    }

    pub(super) fn homes_revision(&self) -> u64 {
        self.homes.registration_source.revision()
    }

    // Install each physical home's complete observation under its own scan
    // lease. Updating a large unrelated home never denies a scoped refresh.
    async fn sweep_catalog(
        &self,
        scopes: Option<&[&str]>,
        revision: u64,
        mut recovery: Option<&mut RecoveryRows>,
    ) -> Result<bool> {
        let started = std::time::Instant::now();
        let workload = crate::diagnostics::work::Window::start();
        let scoped = scopes.is_some();
        let requested_scope = scopes.and_then(|scopes| scopes.first().copied());
        let refresh_all_files = recovery.is_some();
        let registered = self.homes.session_dirs_for_scopes(scopes);
        let mut budget = crate::blocking::WorkBudget::new();
        let mut lock_wait = std::time::Duration::ZERO;
        for (owners, sessions) in &registered {
            budget.checkpoint().await;
            let gate = {
                let mut cache = self.catalog()?;
                if !scoped
                    && !refresh_all_files
                    && cache.homes.get(sessions).is_some_and(|home| {
                        home.owners == *owners
                            && !home.watch.due(started)
                            && home.metadata_due.is_none_or(|due| due > started)
                    })
                {
                    continue;
                }
                crate::blocking::shared_entry(&mut cache.sweep_locks, Some(sessions.clone()))
            };
            let locked = std::time::Instant::now();
            let _lease = crate::diagnostics::read::observe(
                "catalog_home_lock",
                requested_scope,
                Some(sessions),
                async { Ok(gate.lock_owned().await) },
            )
            .await?;
            lock_wait += locked.elapsed();
            let (mut home, fresh, probes, write_revision) = {
                let cache = self.catalog()?;
                if self.homes_revision() != revision {
                    return Ok(false);
                }
                let prior = (!refresh_all_files)
                    .then(|| {
                        cache
                            .homes
                            .get(sessions)
                            .filter(|home| home.owners == *owners)
                    })
                    .flatten();
                if scoped && prior.is_some_and(|home| observation_current(home.validated, revision))
                {
                    continue;
                }
                let probes = cache
                    .home_files(sessions)
                    .take_while(|_| !refresh_all_files)
                    .map(|(path, id, file)| {
                        let due =
                            scoped || file.watch.as_ref().is_none_or(|watch| watch.due(started));
                        let probe = match prior {
                            None => Some((None, false)),
                            Some(home)
                                if due && !home.deleted.contains(id.to_string_lossy().as_ref()) =>
                            {
                                Some(if cache.errors.contains_key(path) {
                                    (None, false)
                                } else {
                                    (file.stamp, file.revision.is_some_and(|rev| rev != 0))
                                })
                            }
                            _ => None,
                        };
                        (id.to_os_string(), probe)
                    })
                    .collect();
                let home = prior
                    .cloned()
                    .unwrap_or_else(|| CatalogHome::fresh(owners.clone()));
                (
                    home,
                    prior.is_none(),
                    probes,
                    self.summary_source.revision(),
                )
            };
            let looked = crate::diagnostics::read::observe(
                "catalog_home_scan",
                requested_scope,
                Some(sessions),
                async {
                    Ok(self
                        .sweep_home(sessions, &mut home, probes, fresh, scoped, &mut budget)
                        .await)
                },
            )
            .await?;
            tracing::debug!(
                event = "session_catalog_home_observed",
                scoped,
                home_key = crate::diagnostics::read::key(sessions),
                observations = looked.len(),
                "session directory observation ready for publication"
            );
            if let Some(rows) = &mut recovery {
                rows.extend(home.error.map(Err));
                rows.extend(looked.into_iter().filter_map(|(_, look)| match look {
                    MetadataRead::Changed(_, Some(meta)) => Some(Ok(meta)),
                    MetadataRead::Unavailable(_, error) => Some(Err(error)),
                    _ => None,
                }));
            } else if !self.publish_catalog(revision, |catalog| {
                catalog.apply_home(
                    sessions,
                    home,
                    looked,
                    write_revision,
                    scoped.then_some(revision),
                );
            })? {
                return Ok(false);
            }
        }
        let stable = if !scoped && !refresh_all_files {
            let current: HashSet<_> = registered.iter().map(|(_, path)| path).collect();
            self.publish_catalog(revision, |catalog| {
                let stale: Vec<_> = catalog
                    .homes
                    .keys()
                    .filter(|path| !current.contains(path))
                    .cloned()
                    .collect();
                for path in stale {
                    catalog.forget_home(&path);
                }
                catalog.reconciled =
                    Some((revision, std::time::Instant::now() + CATALOG_SWEEP_EVERY));
            })?
        } else {
            self.homes_revision() == revision
        };
        let elapsed = started.elapsed();
        tracing::debug!(
            event = "session_catalog_swept",
            scoped,
            elapsed_ms = elapsed.as_millis() as u64,
            "swept session metadata stamps"
        );
        if elapsed >= std::time::Duration::from_secs(1) {
            let waited = budget.waited();
            tracing::warn!(
                event = "session_catalog_slow",
                scoped,
                elapsed_ms = elapsed.as_millis() as u64,
                lock_wait_ms = lock_wait.as_millis() as u64,
                yield_wait_ms = waited.as_millis() as u64,
                inline_ms = elapsed
                    .saturating_sub(lock_wait)
                    .saturating_sub(waited)
                    .as_millis() as u64,
                "session metadata observation exceeded one second"
            );
            workload.report(elapsed, waited);
        }
        Ok(stable)
    }

    fn publish_catalog(&self, revision: u64, apply: impl FnOnce(&mut PageCatalog)) -> Result<bool> {
        let mut catalog = self.catalog()?;
        self.summary_source.confirm_change(|| {
            let _registration = self.homes.registration()?;
            if self.homes_revision() != revision {
                return Ok((false, false));
            }
            let before = (catalog.objects.revision(), catalog.error_revision);
            apply(&mut catalog);
            Ok((
                true,
                before != (catalog.objects.revision(), catalog.error_revision),
            ))
        })
    }

    async fn sweep_home(
        &self,
        sessions: &Path,
        home: &mut CatalogHome,
        mut entries: BTreeMap<OsString, MetadataProbe>,
        fresh: bool,
        scoped: bool,
        budget: &mut crate::blocking::WorkBudget,
    ) -> Vec<(PathBuf, MetadataRead)> {
        use crate::fs_stamp::settled;
        let now = std::time::Instant::now();
        let tombstones_dir = sessions.with_file_name(TOMBSTONES_DIR);
        if fresh {
            if let Some(root) = sessions.parent().filter(|root| root.exists()) {
                let _ = self.establish_home(root);
            }
        }
        let mut looked = Vec::new();
        if fresh || scoped || home.watch.due(now) {
            let stamps = [sessions, tombstones_dir.as_path()].map(MetadataStamp::read);
            let changes = [0, 1].map(|i| {
                fresh
                    || home.error.is_some()
                    || stamps[i] != home.directories[i]
                    || !settled(stamps[i].as_ref())
            });
            home.error = None;
            if changes[1] {
                match directory_names(&tombstones_dir, false, budget).await {
                    Ok(names) => {
                        home.deleted = names
                            .iter()
                            .filter_map(|name| {
                                let id = name.to_str()?.strip_suffix(".json")?;
                                (!id.is_empty()).then(|| id.to_owned())
                            })
                            .collect();
                    }
                    Err(error) => home.error = Some(format!("session tombstones: {error}")),
                }
            }
            let mut busy = false;
            if let Some((workspace, _)) = home.owners.first() {
                for id in &home.deleted {
                    if !fresh && !entries.contains_key(OsStr::new(id)) {
                        continue;
                    }
                    budget.checkpoint().await;
                    let dir = sessions.join(id);
                    self.reap_tombstoned_session(workspace, id, &dir);
                    let read = if dir.exists() {
                        busy = true;
                        entries.insert(id.as_str().into(), None);
                        MetadataRead::Missing
                    } else {
                        entries.remove(OsStr::new(id));
                        MetadataRead::Gone
                    };
                    looked.push((dir.join("meta.json"), read));
                }
            }
            let tombstones_unavailable = home.error.is_some();
            if tombstones_unavailable {
                entries.clear();
            } else if changes[0] {
                match directory_names(sessions, true, budget).await {
                    Ok(listed) => {
                        entries.retain(|name, _| {
                            if listed.contains(name) {
                                return true;
                            }
                            looked
                                .push((sessions.join(name).join("meta.json"), MetadataRead::Gone));
                            false
                        });
                        for name in listed {
                            if !home.deleted.contains(name.to_string_lossy().as_ref()) {
                                entries.entry(name).or_insert(Some((None, false)));
                            }
                        }
                    }
                    Err(error) => home.error = Some(format!("reading directory: {error}")),
                }
            }
            if home.error.is_none() {
                home.directories = stamps;
            }
            let stamp = stamps.iter().flatten().find(|stamp| !stamp.settled());
            if fresh && !busy && home.error.is_none() {
                home.watch = crate::fs_stamp::Watch::first(
                    sessions,
                    stamp.copied(),
                    now,
                    HOME_CADENCE,
                    false,
                );
            } else {
                home.watch.looked(
                    stamp,
                    changes.into_iter().any(|changed| changed) || busy || home.error.is_some(),
                    now,
                    HOME_CADENCE,
                );
            }
        } else if home.error.is_some() {
            entries.clear();
        }
        for (name, probe) in entries {
            let Some((prior, trusted)) = probe else {
                continue;
            };
            budget.checkpoint().await;
            let path = sessions.join(&name).join("meta.json");
            let id = name.to_string_lossy();
            if home.deleted.contains(id.as_ref()) {
                looked.push((path, MetadataRead::Missing));
                continue;
            }
            let stamp = {
                let _work = crate::diagnostics::work::FileScope::new(
                    crate::diagnostics::work::FileWork::CatalogEntry,
                );
                fs::metadata(&path).map(|meta| MetadataStamp::of(&meta))
            };
            if stamp
                .as_ref()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                looked.push((path, MetadataRead::Missing));
                continue;
            }
            let stamp = stamp.ok();
            if let Some(current) =
                stamp.filter(|_| stamp == prior && (trusted || settled(prior.as_ref())))
            {
                looked.push((path, MetadataRead::Same(current)));
                continue;
            }
            // A tombstone written since the last listing of tombstones/ wins.
            if tombstones_dir.join(format!("{id}.json")).exists() {
                home.deleted.insert(id.into_owned());
                looked.push((path, MetadataRead::Missing));
                continue;
            }
            let look = match self.read_owned_metadata(&home.owners, &id, &path) {
                Ok(meta) => MetadataRead::Changed(stamp, meta.map(Arc::new)),
                Err(error) if missing_metadata(&error) => MetadataRead::Missing,
                Err(error) => MetadataRead::Unavailable(stamp, format!("{error:#}")),
            };
            looked.push((path, look));
        }
        looked
    }

    fn read_owned_metadata(
        &self,
        owners: &ProjectOwners,
        session_id: &str,
        path: &Path,
    ) -> Result<Option<SessionMeta>> {
        self.read_metadata(path, session_id, |key| {
            Self::metadata_owner(owners.iter().map(|(id, home)| (id, home)), key)
        })
    }

    async fn fresh_metadata_scan(&self, scopes: Option<&[&str]>) -> Result<RecoveryRows> {
        let revision = self.homes_revision();
        self.summary_source
            .confirmed_read(|_| async {
                let mut rows = Vec::new();
                anyhow::ensure!(
                    self.sweep_catalog(scopes, revision, Some(&mut rows))
                        .await?,
                    "workspace registration changed; retry"
                );
                Ok(rows)
            })
            .await
            .1
    }

    /// Locate the requested conversation by its directory, without reading
    /// every other conversation. Project keys and tombstones still decide
    /// whether a registered view can expose that directory.
    pub async fn find_meta(&self, session_id: &str) -> Option<SessionMeta> {
        self.find_meta_at(session_id, None, true).await
    }

    /// Resolve mutations and inherited files against all registered homes.
    /// A later copy of the same conversation may not be in the view yet.
    pub(super) async fn find_meta_latest(&self, session_id: &str) -> Option<SessionMeta> {
        self.find_meta_at(session_id, None, false).await
    }

    pub(super) async fn find_bound_meta(&self, key: &CatalogSessionRef) -> Option<SessionMeta> {
        self.find_meta_at(&key.id, Some(&key.workspace_id), false)
            .await
            .filter(|meta| meta.workspace_id == key.workspace_id)
    }

    async fn find_meta_at(
        &self,
        session_id: &str,
        workspace: Option<&str>,
        prefer_observed: bool,
    ) -> Option<SessionMeta> {
        let session_id = session_file_name(session_id).ok()?;
        let homes = self.homes.session_dirs_for(workspace);
        // The index determines search order, and every candidate is read once
        // from the current registration. Authoritative lookup compares all copies.
        let (observed, remaining) = match prefer_observed.then(|| self.catalog().ok()).flatten() {
            Some(cache) if cache.reconciled.is_some() => {
                homes.into_iter().partition(|(_, directory)| {
                    cache
                        .files
                        .get(&directory.join(session_id).join("meta.json"))
                        .and_then(|file| file.meta.as_ref())
                        .is_some()
                })
            }
            _ => (Vec::new(), homes),
        };
        let observed_count = observed.len();
        let mut found: Option<SessionMeta> = None;
        let mut budget = crate::blocking::WorkBudget::new();
        for (index, (workspaces, sessions)) in observed.iter().chain(&remaining).enumerate() {
            // A successful indexed lookup does not inspect unobserved copies.
            if index == observed_count && found.is_some() {
                break;
            }
            budget.checkpoint().await;
            let home = sessions.parent().expect("sessions have a home");
            let tombstone = home.join(TOMBSTONES_DIR).join(format!("{session_id}.json"));
            if tombstone.try_exists().unwrap_or(true) {
                continue;
            }
            let path = sessions.join(session_id).join("meta.json");
            let meta = match self.read_owned_metadata(workspaces, session_id, &path) {
                Ok(Some(meta)) => meta,
                Ok(None) => continue,
                Err(error) if missing_metadata(&error) => continue,
                Err(error) => {
                    tracing::warn!(session = %session_id, error = %format_args!("{error:#}"), "skipping a session whose meta could not be read");
                    continue;
                }
            };
            let _ = self.establish_home(home);
            if found
                .as_ref()
                .is_none_or(|known| meta.updated_at_ms > known.updated_at_ms)
            {
                found = Some(meta);
            }
        }
        found
    }

    fn metadata_owner<'a>(
        mut workspaces: impl Iterator<Item = (&'a String, &'a Arc<WorkspaceHome>)>,
        project_key: &str,
    ) -> Option<&'a str> {
        workspaces
            .find(|(_, home)| project_key.is_empty() || home.claims(project_key))
            .map(|(id, _)| id.as_str())
    }

    fn reap_tombstoned_session(&self, workspace_id: &str, session_id: &str, dir: &Path) {
        if !dir.exists() {
            return;
        }
        let Ok(workspace) = self.homes.workspace(workspace_id) else {
            return;
        };
        let home = workspace.root.join(HOME_DIR_NAME);
        if dir.parent() != Some(home.join("sessions").as_path()) {
            return;
        }
        if let Err(error) = self.homes.claim_compatibility(workspace_id, &home) {
            tracing::warn!(event = "session_cleanup_deferred", reason = "legacy_writer", workspace = %workspace_id, session = %session_id, %error, "deleted session cleanup is waiting for an older GeneHub");
            return;
        }
        if let Err(error) = self.homes.claim(workspace_id, session_id, dir) {
            tracing::warn!(event = "session_cleanup_deferred", reason = "session_writer", workspace = %workspace_id, session = %session_id, %error, "deleted session cleanup is waiting for its writer");
            return;
        }
        if let Err(error) =
            self.unlink_tombstoned_session(workspace_id, session_id, &workspace.root, dir)
        {
            tracing::warn!(event = "session_cleanup_deferred", reason = "lock_release", workspace = %workspace_id, session = %session_id, %error, "could not release deleted session before cleanup");
        }
    }

    fn unlink_tombstoned_session(
        &self,
        workspace_id: &str,
        session_id: &str,
        root: &Path,
        dir: &Path,
    ) -> Result<()> {
        // Once the logical deletion is confirmed, future writers reject the
        // tombstone after acquiring the lock. Windows needs it released here.
        self.homes.release_in(root, session_id)?;
        match fs::remove_dir_all(dir) {
            Ok(()) => tracing::info!(
                event = "session_cleanup_succeeded",
                workspace = %workspace_id,
                session = %session_id,
                "removed files left by a logically deleted session"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(event = "session_cleanup_deferred", reason = "filesystem", workspace = %workspace_id, session = %session_id, %error, "deleted session is still awaiting physical cleanup")
            }
        }
        Ok(())
    }

    // -- chat layer ---------------------------------------------------------

    /// Append narrative through the history log's confirmation boundary.
    pub(super) fn append_chat_items(
        &self,
        source: Option<&Projection>,
        workspace_id: &str,
        session_id: &str,
        items: &[TimelineItem],
    ) -> Result<()> {
        self.append_history_confirmed(
            source,
            workspace_id,
            session_id,
            narrative_rows(items),
            || {},
        )
    }

    /// Confirm a complete immutable segment before publishing its rows.
    pub(super) fn append_history_confirmed<'a>(
        &self,
        source: Option<&Projection>,
        workspace_id: &str,
        session_id: &str,
        rows: impl Iterator<Item = ChatRow<&'a TimelineItem, &'a RoundRecord>>,
        install: impl FnOnce(),
    ) -> Result<()> {
        let mut rows = rows.peekable();
        if rows.peek().is_none() {
            return Ok(());
        }
        let (dir, writer) = self.prepare_history(workspace_id, session_id)?;
        let mut body = Vec::new();
        write_history_rows(&mut body, rows)?;
        Projection::commit_confirmed_many(
            source.as_slice(),
            || {
                let mut next = writer.next_history_frame.lock().expect("history writer");
                let seq = match *next {
                    Some(seq) => seq,
                    None => last_history_frame(&dir)?.map_or(Ok(0), |seq| {
                        seq.checked_add(1).context("session history exhausted")
                    })?,
                };
                let following = seq.checked_add(1).context("session history exhausted")?;
                let path = dir.join(format!("n-{seq:020}.jsonl"));
                if path.try_exists()? {
                    anyhow::ensure!(
                        path.is_file() && !path.is_symlink() && fs::read(&path)? == body,
                        "history frame {} is already occupied",
                        path.display()
                    );
                    crate::config::sync_parent(&path)?;
                } else {
                    observe_write(FileWork::SessionChatSync, session_id, body.len(), || {
                        crate::config::save_private_confirmed(&path, &body)
                    })?;
                }
                *next = Some(following);
                Ok(())
            },
            |_| install(),
        )
    }

    fn prepare_history(
        &self,
        workspace: &str,
        session: &str,
    ) -> Result<(PathBuf, Arc<SessionWriter>)> {
        let path = self.session_dir(workspace, session)?;
        let writer = self.prepare_write(workspace, session, &path)?;
        // This lease excludes older writers; after its first confirmed frame
        // the metadata layout has already been checked and upgraded.
        let first_frame = writer
            .next_history_frame
            .lock()
            .expect("history writer")
            .is_none();
        if first_frame && path.join("meta.json").try_exists()? {
            let meta = self.load_meta(workspace, session)?;
            anyhow::ensure!(
                meta.format <= SESSION_FORMAT,
                "session format {} is newer than this build supports",
                meta.format
            );
            if meta.format < SESSION_FORMAT {
                self.save_meta(&meta)?;
            }
        }
        let dir = path.join(HISTORY_DIR);
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            crate::config::restrict_dir_to_owner(&dir)?;
            crate::config::sync_parent(&dir)?;
        }
        anyhow::ensure!(
            dir.is_dir() && !dir.is_symlink(),
            "session history directory is unavailable"
        );
        Ok((dir, writer))
    }

    /// Install the body before publishing. Stable receipts reconcile a possible
    /// prior append and defer notification until their enclosing write commits.
    pub(super) fn confirm_chat_item(
        &self,
        workspace: &str,
        session: &str,
        item: &TimelineItem,
        fresh_source: Option<&Projection>,
        retry: bool,
        install: impl FnOnce(),
    ) -> Result<()> {
        if retry
            && self
                .load_chat(workspace, session)?
                .items
                .iter()
                .any(|old| old.id() == item.id())
        {
            install();
            return Ok(());
        }
        self.append_history_confirmed(
            fresh_source,
            workspace,
            session,
            narrative_rows(std::slice::from_ref(item)),
            install,
        )
    }

    #[cfg(test)]
    pub fn append_round(&self, workspace: &str, session: &str, record: &RoundRecord) -> Result<()> {
        self.append_history_confirmed(
            None,
            workspace,
            session,
            std::iter::once(ChatRow::Round { round: record }),
            || {},
        )
    }

    pub(super) fn chat_version(&self, workspace: &str, session: &str) -> Option<ChatVersion> {
        let path = self.session_dir(workspace, session).ok()?;
        let stamps =
            [LEGACY_CHAT, LEGACY_CHAT_PENDING].map(|name| MetadataStamp::read(&path.join(name)));
        let frame = self
            .homes
            .writer(workspace, session, Some(&path))
            .ok()
            .flatten()
            .and_then(|writer| writer.next_history_frame.lock().ok().and_then(|next| *next))
            .and_then(|next| next.checked_sub(1))
            .or_else(|| last_history_frame(&path.join(HISTORY_DIR)).ok().flatten());
        (frame.is_some() || stamps.iter().any(Option::is_some)).then_some((path, frame, stamps))
    }

    /// Reads the chat layer back, skipping lines that do not parse.
    ///
    /// A single bad line — a half-written record from a power cut, or a record
    /// from a newer version — must not make the whole conversation unopenable.
    pub fn load_chat(&self, workspace_id: &str, session_id: &str) -> Result<ChatLog> {
        self.fold_chat(workspace_id, session_id, Some)
    }

    pub(super) fn load_round_records(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Vec<RoundRecord>> {
        self.fold_chat::<serde::de::IgnoredAny>(workspace_id, session_id, |_| None)
            .map(|chat| chat.rounds)
    }

    fn fold_chat<I: serde::de::DeserializeOwned>(
        &self,
        workspace_id: &str,
        session_id: &str,
        project_item: impl Fn(I) -> Option<TimelineItem>,
    ) -> Result<ChatLog> {
        let dir = self.session_dir(workspace_id, session_id)?;
        let mut items = IndexMap::new();
        let mut rounds = IndexMap::new();
        let mut fold = |row: ChatRow<I>| match row {
            ChatRow::Item { item } => {
                if let Some(item) = project_item(item) {
                    items.insert(item.id().to_owned(), item);
                }
            }
            ChatRow::Round { round } => {
                rounds.insert(round.round_id.clone(), round);
            }
        };
        let legacy = dir.join(LEGACY_CHAT);
        if let Some(file) = open_history_file(&legacy)? {
            let prefix = legacy_chat_prefix(&file, &dir.join(LEGACY_CHAT_PENDING))?;
            for row in history_rows(
                BufReader::new(file.take(prefix)),
                &legacy,
                HistoryRead::Legacy,
            ) {
                fold(row?.1);
            }
        }
        let mut frames: Vec<_> = history_frames(&dir.join(HISTORY_DIR))?.collect::<Result<_>>()?;
        frames.sort_unstable_by_key(|(seq, _)| *seq);
        for (_, path) in frames {
            for row in read_history_rows(&path, HistoryRead::Recovery)? {
                fold(row?.1);
            }
        }
        let mut rounds: Vec<_> = rounds.into_values().collect();
        rounds.sort_by_key(|round| round.ord);
        Ok(ChatLog {
            items: items.into_values().collect(),
            rounds,
        })
    }

    /// An unconfirmed turn's narrative is replaceable until it becomes a history frame.
    pub fn write_open_turn(
        &self,
        workspace: &str,
        session: &str,
        items: &[TimelineItem],
    ) -> Result<()> {
        save_history_rows(
            &self
                .prepare_history(workspace, session)?
                .0
                .join(OPEN_CHECKPOINT),
            narrative_rows(items),
        )
    }

    pub fn load_open_turn(&self, workspace: &str, session: &str) -> Result<Vec<TimelineItem>> {
        let dir = self.session_dir(workspace, session)?;
        let mut items = IndexMap::new();
        for path in [
            dir.join(LEGACY_OPEN_TURN),
            dir.join(HISTORY_DIR).join(OPEN_CHECKPOINT),
        ] {
            for row in read_history_rows::<ChatRow>(&path, HistoryRead::Recovery)
                .context("reading the interrupted answer before accepting new writes")?
            {
                let ChatRow::Item { item } = row?.1 else {
                    anyhow::bail!("unexpected row in the interrupted answer");
                };
                items.insert(item.id().to_owned(), item);
            }
        }
        Ok(items.into_values().collect())
    }

    pub fn clear_open_turn(&self, workspace: &str, session: &str) {
        if let Ok(dir) = self.session_dir(workspace, session) {
            for path in [
                dir.join(LEGACY_OPEN_TURN),
                dir.join(HISTORY_DIR).join(OPEN_CHECKPOINT),
            ] {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub(super) fn prepare_round_trunk(
        &self,
        workspace: &str,
        session: &str,
        ord: u32,
    ) -> Result<PathBuf> {
        let dir = self
            .prepare_history(workspace, session)?
            .0
            .join(format!("r-{ord:03}"));
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            crate::config::restrict_dir_to_owner(&dir)?;
            crate::config::sync_parent(&dir)?;
        }
        anyhow::ensure!(
            dir.is_dir() && !dir.is_symlink(),
            "round history directory is unavailable"
        );
        Ok(dir)
    }

    pub(super) fn write_trunk(
        dir: &Path,
        round_id: Option<&str>,
        blob_search_hints: &HashMap<String, super::rounds::BlobSearchHint>,
        trunk: &RoundTrunk,
    ) -> Result<()> {
        let trunk_path = dir.join(trunk_file_name(trunk.summary.index));
        let body = trunk_rows(trunk, round_id, blob_search_hints)?;
        // The summary header and rows share one atomically replaced file. A
        // crash can therefore expose the previous complete trunk or the new
        // complete trunk, never a summary from one write with rows from another.
        crate::config::save_private_confirmed(&trunk_path, &body)
            .with_context(|| format!("committing {}", trunk_path.display()))
    }

    #[cfg(test)]
    pub(super) fn write_trunk_for_round(
        &self,
        workspace_id: &str,
        session_id: &str,
        ord: u32,
        round_id: Option<&str>,
        hints: &HashMap<String, super::rounds::BlobSearchHint>,
        trunk: &RoundTrunk,
    ) -> Result<()> {
        let dir = self.prepare_round_trunk(workspace_id, session_id, ord)?;
        Self::write_trunk(&dir, round_id, hints, trunk)
    }

    /// One round's summaries. New files carry their own summary; index rows are
    /// consulted only to read old v10/v11 layouts until those trunks are saved.
    pub fn load_trunk_index(
        &self,
        workspace_id: &str,
        session_id: &str,
        ord: u32,
    ) -> Result<Vec<RoundTrunkSummary>> {
        let dirs = self.round_paths(workspace_id, session_id, ord)?;
        let index_path = dirs[0].join(TRUNK_INDEX_FILE);
        let mut summaries = BTreeMap::new();
        for row in read_history_rows::<LegacyTrunkSummary>(&index_path, HistoryRead::LegacyIndex)? {
            let (_, row) = row?;
            summaries.insert(row.summary.index, row.summary);
        }
        for dir in dirs {
            let entries = crate::config::ignore_not_found(fs::read_dir(&dir))
                .with_context(|| format!("reading {}", dir.display()))?;
            if let Some(entries) = entries {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    let Some(index) = name
                        .strip_prefix("t-")
                        .and_then(|name| name.strip_suffix(".jsonl"))
                        .and_then(|digits| digits.parse::<u32>().ok())
                        .filter(|&index| name == trunk_file_name(index))
                    else {
                        continue;
                    };
                    if let Some((summary, _, _)) = open_trunk_file(&entry.path(), index, None)? {
                        summaries.insert(index, summary);
                    }
                }
            }
        }
        Ok(summaries.into_values().collect())
    }

    /// Load the dialogue and work views from their confirmed history. Most
    /// callers already have the session open, so they can resolve text without IO.
    pub(super) fn read_trunk(
        &self,
        workspace: &str,
        session: &str,
        ord: u32,
        summary: &RoundTrunkSummary,
        message: impl Fn(&str) -> Option<String>,
        include_text: bool,
    ) -> Result<RoundTrunk> {
        let [legacy, archive] = self.round_paths(workspace, session, ord)?;
        let path = archive.join(trunk_file_name(summary.index));
        if let Some((summary, reader, mode)) = open_trunk_file(&path, summary.index, None)? {
            let mut fallback = None;
            return assemble_trunk(summary, history_rows(reader, &path, mode), |id| {
                if !include_text {
                    return Ok(None);
                }
                if let Some(text) = message(id) {
                    return Ok(Some(text));
                }
                if fallback.is_none() {
                    fallback = Some(
                        self.load_open_turn(workspace, session)?
                            .into_iter()
                            .chain(self.load_chat(workspace, session)?.items)
                            .filter_map(|item| match item {
                                TimelineItem::AssistantMessage { id, text, .. } => Some((id, text)),
                                _ => None,
                            })
                            .collect::<HashMap<_, _>>(),
                    );
                }
                Ok(fallback
                    .as_ref()
                    .and_then(|messages| messages.get(id))
                    .cloned())
            });
        }
        Self::load_legacy_trunk(&legacy, summary.index)
    }

    #[cfg(test)]
    pub fn load_trunk(
        &self,
        workspace: &str,
        session: &str,
        ord: u32,
        summary: &RoundTrunkSummary,
    ) -> Result<RoundTrunk> {
        self.read_trunk(workspace, session, ord, summary, |_| None, true)
    }

    fn load_legacy_trunk(dir: &Path, index: u32) -> Result<RoundTrunk> {
        let stable = dir.join(trunk_file_name(index));
        let index_path = dir.join(TRUNK_INDEX_FILE);
        let index_entry = || -> Result<Option<(String, LegacyTrunkSummary)>> {
            read_history_rows::<LegacyTrunkSummary>(&index_path, HistoryRead::LegacyIndex)?
                .try_fold(None, |last, entry| {
                    let entry = entry?;
                    Ok(if entry.1.summary.index == index {
                        Some(entry)
                    } else {
                        last
                    })
                })
        };
        for _ in 0..64 {
            if let Some(trunk) = read_trunk_file(&stable, index, None)? {
                return Ok(trunk);
            }
            let (line, entry) = index_entry()?.with_context(|| {
                format!("trunk {index} is no longer present in the committed index")
            })?;
            let read = || -> Result<Option<RoundTrunk>> {
                let Some(digest) = &entry.body_sha256 else {
                    return read_trunk_file(&stable, index, Some(&entry.summary));
                };
                let digest = digest
                    .as_str()
                    .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                    .with_context(|| format!("invalid bodySha256 in {}", index_path.display()))?;
                let path = dir.join(format!("t-{index:04}-{digest}.jsonl"));
                let body =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                anyhow::ensure!(
                    format!("{:x}", Sha256::digest(&body)) == digest,
                    "trunk body digest mismatch: {}",
                    path.display()
                );
                assemble_trunk(
                    entry.summary.clone(),
                    history_rows(std::io::Cursor::new(body), &path, HistoryRead::Trunk(0)),
                    |_| Ok(None),
                )
                .map(Some)
            };
            let trunk = read();
            if index_entry()?.is_some_and(|(current, _)| current == line) {
                return Ok(trunk?.unwrap_or_else(|| RoundTrunk {
                    summary: entry.summary,
                    batches: Vec::new(),
                }));
            }
        }
        anyhow::bail!("trunk index changed repeatedly while reading trunk {index}")
    }

    // -- blob layer ---------------------------------------------------------

    /// Stores canonical JSON by content id, returning a reference that already
    /// knows where the bytes are.
    ///
    /// The returned `at` is what makes reads a seek instead of a scan; nothing
    /// else indexes blobs, so the row that keeps this reference is the index.
    ///
    /// Content addressing here buys immutability and a stable name, not
    /// deduplication: every payload embeds the id of the item it belongs to, so
    /// two different items never hash alike and there is nothing to fold
    /// together. An append that repeats content costs disk and nothing else,
    /// because each reference is complete on its own.
    pub fn put_blob(&self, workspace_id: &str, session_id: &str, value: Value) -> Result<BlobRef> {
        let encoded = serde_json::to_vec(&value)?;
        let digest = Sha256::digest(&encoded);
        let id: String = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .chars()
            .take(BLOB_ID_CHARS)
            .collect();
        let bucket = id[..2].to_string();
        let dir = self.blob_dir(workspace_id, session_id)?;
        self.prepare_write(workspace_id, session_id, &dir)?;
        let path = dir.join(format!("b-{bucket}.jsonl"));
        let line = serde_json::to_vec(&BlobRecord {
            id: id.clone(),
            value,
        })?;
        let mut file = crate::config::open_append(&path)?;
        crate::config::restrict_to_owner(&path)?;
        let offset = file.metadata()?.len();
        file.write_all(&line)?;
        file.write_all(b"\n")?;
        file.flush()?;
        // The trunk row that points at this offset is fsynced; without this
        // the reference can survive a power loss while the bytes it names do
        // not. Measured at ~0.6ms per blob on the data volume.
        observe_write(FileWork::ToolBlobSync, session_id, line.len() + 1, || {
            file.sync_all()
        })?;
        Ok(BlobRef {
            id,
            bytes: encoded.len() as u64,
            at: format!("{bucket}:{offset}:{}", line.len()),
        })
    }

    /// Resolves a reference: one seek, one bounded read, one parse.
    ///
    /// The locator arrives from a client, so it is treated as untrusted input.
    /// It cannot reach outside this session — the bucket is two hex characters
    /// — but it can still name a nonsense range, and the id read back must
    /// match the id asked for before the payload is handed over.
    pub fn get_blob(
        &self,
        workspace_id: &str,
        session_id: &str,
        blob: &BlobRef,
    ) -> Result<Option<BlobPayload>> {
        let Some((bucket, offset, length)) = parse_locator(&blob.at) else {
            return Ok(None);
        };
        if !is_blob_id(&blob.id) || length == 0 || length > MAX_BLOB_BYTES {
            return Ok(None);
        }
        let path = self
            .blob_dir(workspace_id, session_id)?
            .join(format!("b-{bucket}.jsonl"));
        let Some(mut file) = open_history_file(&path)? else {
            return Ok(None);
        };
        if offset.saturating_add(length) > file.metadata()?.len() {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = vec![0u8; length as usize];
        file.read_exact(&mut buffer)?;
        let Ok(record) = serde_json::from_slice::<BlobRecord>(&buffer) else {
            return Ok(None);
        };
        if record.id != blob.id {
            return Ok(None);
        }
        Ok(Some(BlobPayload {
            id: record.id,
            value: record.value,
        }))
    }

    // -- lifecycle ----------------------------------------------------------

    /// Removes every trace of a session from disk.
    ///
    /// The scratch directory goes with the rest. It is where adapters keep a
    /// CLI's own idea of the conversation — a `--resume` id, a thread file —
    /// and leaving it behind would mean a deleted conversation still exists
    /// inside the agent, which is not what anyone means by "delete".
    ///
    /// Missing files are not an error: this is also the cleanup path for a
    /// session that never got as far as being written.
    pub fn delete(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        let workspace = self.homes.workspace(workspace_id)?;
        let home = workspace.root.join(HOME_DIR_NAME);
        let session_id = session_file_name(session_id)?;
        let dir = home.join("sessions").join(session_id);
        let tombstones = home.join(TOMBSTONES_DIR);
        let tombstone = tombstones.join(format!("{session_id}.json"));
        if tombstone.exists() {
            self.commit_deleted(workspace_id, &workspace, &dir, || Ok(()))?;
            self.reap_tombstoned_session(workspace_id, session_id, &dir);
            return Ok(());
        }
        if !dir.exists() {
            return self.commit_deleted(workspace_id, &workspace, &dir, || Ok(()));
        }
        self.establish_home(&home)?;
        self.homes.claim_compatibility(workspace_id, &home)?;
        self.homes.claim(workspace_id, session_id, &dir)?;
        fs::create_dir_all(&tombstones)
            .with_context(|| format!("creating {}", tombstones.display()))?;
        crate::config::restrict_dir_to_owner(&tombstones)?;
        let marker = serde_json::json!({
            "sessionId": session_id,
            "deletedAtMs": now_ms(),
        });
        let body = serde_json::to_vec_pretty(&marker)?;
        self.commit_deleted(workspace_id, &workspace, &dir, || {
            crate::config::save_private_confirmed(&tombstone, &body)
        })?;
        tracing::info!(
            event = "session_tombstoned",
            workspace = %workspace_id,
            session = %session_id,
            "session was logically deleted"
        );

        self.unlink_tombstoned_session(workspace_id, session_id, &workspace.root, &dir)
    }
}

/// Tool calls and reasoning belong to the round layer, never to the narrative.
pub fn is_work_item(item: &TimelineItem) -> bool {
    matches!(
        item,
        TimelineItem::ToolCall { .. } | TimelineItem::Reasoning { .. }
    )
}

fn is_blob_id(id: &str) -> bool {
    id.len() == BLOB_ID_CHARS && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_locator(at: &str) -> Option<(String, u64, u64)> {
    let mut parts = at.split(':');
    let bucket = parts.next()?;
    let offset = parts.next()?.parse().ok()?;
    let length = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if bucket.len() != 2 || !bucket.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((bucket.to_string(), offset, length))
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A first line of user text, trimmed into something that fits a sidebar.
///
/// `None` when there is nothing to name it after; the session stays untitled
/// rather than being called something in a language nobody chose.
pub fn title_from(text: &str) -> Option<String> {
    let first = text.lines().find(|line| !line.trim().is_empty())?;
    let trimmed: String = first.trim().chars().take(60).collect();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Session name for a prompt. A forward is named after its source sessions,
/// `转发自「原会话名」`, instead of the envelope tag on the first line.
pub fn prompt_title(text: &str) -> Option<String> {
    forwarded_title(forward_source_names(text).iter().map(String::as_str))
        .and_then(|title| title_from(&title))
        .or_else(|| title_from(text))
}

pub(super) fn forwarded_title<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let labeled = names
        .into_iter()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| format!("「{name}」"))
        .collect::<Vec<_>>()
        .join("、");
    (!labeled.is_empty()).then(|| format!("转发自{labeled}"))
}

fn forward_source_names(text: &str) -> Vec<String> {
    const OPEN: &str = "<genehub-chat-history>";
    const CLOSE: &str = "</genehub-chat-history>";
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let (body, next) = match after.find(CLOSE) {
            Some(end) => (&after[..end], &after[end + CLOSE.len()..]),
            None => (after, ""),
        };
        if let Some(name) = source_name_in_capsule(body) {
            names.push(name);
        }
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    names
}

fn source_name_in_capsule(body: &str) -> Option<String> {
    let mut session = None;
    for line in body.lines() {
        let line = line.trim();
        if let Some(title) = line.strip_prefix("Source title:") {
            let title = title.trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }
        if session.is_none() {
            if let Some(id) = line.strip_prefix("Source session:") {
                let id = id.trim();
                if !id.is_empty() {
                    session = Some(id.to_string());
                }
            }
        }
    }
    session
}

/// Trim a session name to the same length `rename` accepts.
///
/// Empty after trim stays `None` so an Agent cannot blank a title with
/// whitespace. ACP `title: null` never arrives here as a string.
pub fn normalize_session_title(title: &str) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(120).collect())
}

/// How many unhandled inputs a session accepts before it refuses more.
pub const MAX_PENDING_INPUTS: usize = 32;

/// A description is read by other Agents to decide whom to ask, so it stays one
/// short line: roughly what a Skill description is.
pub const MAX_SESSION_DESCRIPTION_BYTES: usize = 300;

/// Trims a description and checks it is one short line. Empty clears it.
///
/// The bound is in bytes, like the other Agent-facing text limits, so a line of
/// Chinese gets about a hundred characters rather than three hundred.
pub fn normalize_session_description(text: &str) -> Result<Option<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > MAX_SESSION_DESCRIPTION_BYTES {
        return Err(format!(
            "a session description is at most {MAX_SESSION_DESCRIPTION_BYTES} bytes; this one is {}",
            text.len()
        ));
    }
    if text.chars().any(char::is_control) {
        return Err("a session description is one line without control characters".into());
    }
    Ok(Some(text.to_string()))
}

/// The label on a session that another session created. Four characters, well
/// inside the label limit; the default conversation list reads it to leave such
/// sessions out.
pub const SESSION_STARTED_LABEL: &str = "系统发起";

pub const MAX_SESSION_LABEL_CHARS: usize = 10;
pub const MAX_SESSION_LABELS: usize = 16;

/// Removes, then adds, labels on top of `current`, keeping first-added order.
///
/// Labels are trimmed and compared exactly. Removing an absent label is a
/// no-op, so a retried relabel converges instead of failing.
pub fn apply_session_labels(
    current: &[String],
    add: &[String],
    remove: &[String],
) -> Result<Vec<String>, String> {
    let mut labels: Vec<String> = current
        .iter()
        .filter(|label| !remove.iter().any(|gone| gone.trim() == label.as_str()))
        .cloned()
        .collect();
    for raw in add {
        let label = raw.trim();
        if label.is_empty() {
            return Err("a session label cannot be empty".into());
        }
        if label.chars().count() > MAX_SESSION_LABEL_CHARS {
            return Err(format!(
                "session label '{label}' is longer than {MAX_SESSION_LABEL_CHARS} characters"
            ));
        }
        if label.chars().any(char::is_control) {
            return Err("a session label cannot contain control characters".into());
        }
        if !labels.iter().any(|existing| existing == label) {
            labels.push(label.to_string());
        }
    }
    if labels.len() > MAX_SESSION_LABELS {
        return Err(format!(
            "a session can have at most {MAX_SESSION_LABELS} labels"
        ));
    }
    Ok(labels)
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{4E00}'..='\u{9FFF}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{3040}'..='\u{30FF}'
        )
    })
}

/// Cursor often auto-names in English. Keep the first-prompt title when the
/// user wrote CJK and the extraction did not.
pub fn agent_title_fits_current(current: Option<&str>, incoming: &str) -> bool {
    !matches!(current, Some(current) if has_cjk(current) && !has_cjk(incoming))
}

fn folded_title(title: &str) -> String {
    title
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// ACP `session_info_update` often repeats the Skill catalog heading.
/// Those are not conversation names; keep the first-prompt label instead.
pub fn is_catalog_noise_title(title: &str) -> bool {
    matches!(
        folded_title(title).as_str(),
        "skillselectionguidance"
            | "skilldescription"
            | "genehubintrospect"
            | "genehubpreview"
            // Legacy Skill names: persisted sessions may still carry them as titles.
            | "genehubsessionhistory"
            | "genehubspeechruntime"
            | "genehubhtmlpreview"
            | "genehubservicepreview"
            | "htmlpreviewinfo"
            | "myskills"
            | "whatareyourskills"
    )
}

/// First user line that is itself a conversation name, not a catalog heading.
pub fn first_user_title(chat: &ChatLog) -> Option<String> {
    chat.items.iter().find_map(|item| match item {
        TimelineItem::UserMessage { text, .. } => {
            prompt_title(text).filter(|title| !is_catalog_noise_title(title))
        }
        _ => None,
    })
}

impl Store {
    /// Replace a catalog heading only if the observed metadata still owns it.
    pub(super) fn repair_catalog_noise_title(
        &self,
        meta: &SessionMeta,
        chat: Option<&ChatLog>,
    ) -> Option<SessionMeta> {
        if meta.title_locked || !meta.title.as_deref().is_some_and(is_catalog_noise_title) {
            return None;
        }
        let repair = (|| -> Result<Option<SessionMeta>> {
            let loaded;
            let chat = match chat {
                Some(chat) => chat,
                None => {
                    loaded = self.load_chat(&meta.workspace_id, &meta.id)?;
                    &loaded
                }
            };
            let Some(title) = first_user_title(chat) else {
                return Ok(None);
            };
            let next = SessionMeta {
                title: Some(title),
                ..meta.clone()
            };
            self.commit_metadata(next.clone(), Some(meta), None, None, |_| {})?;
            Ok(Some(next))
        })();
        repair.unwrap_or_else(|error| {
            tracing::warn!(%error, session_id = %meta.id, "could not repair the catalog-heading title");
            None
        })
    }
}

pub fn ensure_within(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let candidate = crate::guest_paths::guest_path(candidate);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    // Resolve without requiring existence, so writes to new files still work.
    let normalized = normalize(&joined);
    let root = normalize(root);
    if !normalized.starts_with(&root) {
        anyhow::bail!("path escapes the workspace");
    }
    Ok(normalized)
}

/// Lexical path cleanup. `canonicalize` is unusable here because the target may
/// not exist yet, and on Windows it produces verbatim paths that break prefix
/// comparison.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod project_home_tests {
    use super::*;

    #[test]
    fn session_page_cursor_is_owned_by_the_sync_query_contract() {
        let workspace = Some("w1".to_owned());
        let scope = SessionPageScope::new(workspace.clone(), true, true);
        let (page, cursor) = scope.page(
            vec![
                (12, "s1".to_owned(), "w1".to_owned()),
                (11, "s2".to_owned(), "w1".to_owned()),
            ],
            1,
            Some("activity-v4".into()),
            |(at, id, owner)| (*at, id, owner),
        );
        assert_eq!(page.len(), 1);
        let cursor = cursor.unwrap();
        assert_eq!(
            cursor,
            "eyJ2ZXJzaW9uIjoxLCJ3b3Jrc3BhY2UiOiJ3MSIsImFyY2hpdmVkIjp0cnVlLCJhY3RpdmVfb25seSI6dHJ1ZSwiYWN0aXZpdHlfcmV2aXNpb24iOiJhY3Rpdml0eS12NCIsImF0IjoxMiwiaWQiOiJzMSIsIm93bmVyIjoidzEifQ"
        );
        let decoded = scope.decode(Some(&cursor)).unwrap().unwrap();
        assert_eq!(decoded.activity_revision.as_deref(), Some("activity-v4"));
        assert_eq!(decoded.position(), (12, "s1", "w1"));
        for position in [(11, "s9", "w9"), (12, "s0", "w9"), (12, "s1", "w0")] {
            assert!(position < decoded.position());
        }
        for position in [(12, "s1", "w1"), (12, "s1", "w2"), (12, "s2", "w0")] {
            assert!(position >= decoded.position());
        }
        assert_eq!(
            SessionPageScope::new(workspace, false, true)
                .decode(Some(&cursor))
                .err()
                .unwrap()
                .to_string(),
            "page cursor does not match query"
        );
        let oversized = "x".repeat(2049);
        assert!(scope.decode(Some(&oversized)).is_err());
        let legacy = encode_cursor(serde_json::json!({
            "version": 1, "workspace": null, "archived": false, "activity_revision": null,
            "at": 12, "id": "s1", "owner": "w1",
        }));
        assert!(SessionPageScope::new(None, false, false)
            .decode(Some(&legacy))
            .unwrap()
            .is_some());
    }

    #[test]
    fn the_trunk_index_keeps_the_latest_valid_row_in_index_order() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        let path = store.round_paths("w1", "s1", 0).unwrap()[0]
            .clone()
            .join(TRUNK_INDEX_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            concat!(
                r#"{"index":4,"firstItemId":"c","itemCount":0,"overview":"previous"}"#,
                "\n",
                "unreadable\n",
                r#"{"index":1,"firstItemId":"a","blobCount":0,"title":"first"}"#,
                "\n",
                r#"{"index":4,"firstItemId":"c","blobCount":0,"title":"last"}"#,
                "\n",
            ),
        )
        .unwrap();
        let rows = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (row.index, row.title.as_str()))
                .collect::<Vec<_>>(),
            [(1, "first"), (4, "last")]
        );
    }

    #[test]
    fn unreadable_legacy_index_does_not_block_atomic_trunk_replacement() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let mut trunk = RoundTrunk {
            summary: serde_json::from_value(serde_json::json!({
                "index": 4, "firstItemId": "body", "blobCount": 0, "title": "original"
            }))
            .unwrap(),
            batches: Vec::new(),
        };
        let batch: RoundBatchSummary = serde_json::from_value(serde_json::json!({
            "index": 0, "firstItemId": "body", "blobCount": 0, "text": "original"
        }))
        .unwrap();
        trunk.batches.push(RoundBatch {
            summary: batch,
            monologue: None,
            blobs: Vec::new(),
        });
        store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk)
            .unwrap();
        let index = store.round_paths("w1", "s1", 0).unwrap()[0]
            .clone()
            .join(TRUNK_INDEX_FILE);
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, [0xff]).unwrap();
        trunk.batches[0].summary.text = "new body".into();
        store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk)
            .unwrap();
        let rows = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rows[0].title, trunk.summary.title);
        assert_eq!(
            store.load_trunk("w1", "s1", 0, &rows[0]).unwrap().batches[0]
                .summary
                .text,
            "new body"
        );
    }

    #[test]
    fn a_legacy_lookup_uses_strict_decoding_after_a_headed_trunk_replaces_the_body() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        let dir = store.round_paths("w1", "s1", 0).unwrap()[0].clone();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(trunk_file_name(0));
        let old = make_trunk("old", "old");
        let new = make_trunk("new", "new");
        let body = trunk_rows(&new, None, &HashMap::new()).unwrap();
        fs::write(&path, &body).unwrap();
        let read = || store.load_trunk("w1", "s1", 0, &old.summary);
        let confirmed = read().unwrap();
        assert_eq!(confirmed.summary.title, "new");
        assert_eq!(confirmed.batches[0].summary.text, "new");
        fs::write(&path, [body.as_slice(), b"{torn\n"].concat()).unwrap();
        assert!(
            read().is_err(),
            "legacy fallback must not skip damaged headed rows"
        );
    }

    #[test]
    fn the_trunk_index_lists_confirmed_trunks_with_five_digit_indexes() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes.clone());
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let mut trunk = make_trunk("later trunk", "later body");
        trunk.summary.index = 10_000;
        trunk.summary.batches = trunk
            .batches
            .iter()
            .map(|batch| batch.summary.clone())
            .collect();
        store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk)
            .unwrap();

        let reopened = Store::new(homes);
        let rows = reopened.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rows, [trunk.summary.clone()]);
        assert_eq!(reopened.load_trunk("w1", "s1", 0, &rows[0]).unwrap(), trunk);
    }

    fn make_trunk(title: &str, text: &str) -> RoundTrunk {
        let summary: RoundTrunkSummary = serde_json::from_value(serde_json::json!({
            "index": 0, "firstItemId": "body", "blobCount": 0, "title": title
        }))
        .unwrap();
        let batch: RoundBatchSummary = serde_json::from_value(serde_json::json!({
            "index": 0, "firstItemId": "body", "blobCount": 0, "text": text
        }))
        .unwrap();
        RoundTrunk {
            summary,
            batches: vec![RoundBatch {
                summary: batch,
                monologue: None,
                blobs: Vec::new(),
            }],
        }
    }

    #[test]
    fn a_trunk_body_must_belong_to_the_requested_index() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let trunk = make_trunk("matching", "matching body");
        store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk)
            .unwrap();
        let mut other = make_trunk("another index", "another body");
        other.summary.index = 1;
        let path = store.round_paths("w1", "s1", 0).unwrap()[1]
            .clone()
            .join(trunk_file_name(0));
        fs::write(path, trunk_rows(&other, None, &HashMap::new()).unwrap()).unwrap();

        let error = store.load_trunk("w1", "s1", 0, &trunk.summary).unwrap_err();
        assert!(error.to_string().contains("trunk header index mismatch"));
    }

    #[test]
    fn failed_trunk_commit_keeps_old_or_complete_new_round_after_reopen() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes.clone());
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let meta_path = root.path().join(".genethub/sessions/s1/meta.json");
        let mut old_format: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        old_format["format"] = Value::from(10);
        fs::write(&meta_path, serde_json::to_vec(&old_format).unwrap()).unwrap();

        let old = make_trunk("old", "old");
        let trunk_path = store.round_paths("w1", "s1", 0).unwrap()[1]
            .clone()
            .join(trunk_file_name(0));
        let index_path = store.round_paths("w1", "s1", 0).unwrap()[0]
            .clone()
            .join(TRUNK_INDEX_FILE);
        crate::config::fail_next_private_save(&meta_path);
        assert!(store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &old)
            .is_err());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&meta_path).unwrap()).unwrap()["format"],
            10
        );
        assert!(!trunk_path.exists());

        store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &old)
            .unwrap();
        let committed_body = fs::read(&trunk_path).unwrap();
        assert!(
            !index_path.exists(),
            "new trunk writes use one file commit point"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&meta_path).unwrap()).unwrap()["format"],
            SESSION_FORMAT
        );

        let next = make_trunk("new", "new");
        crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(
            &trunk_path,
            crate::config::tests::file_replace_test_hooks::Step::BeforeReplace,
        );
        assert!(store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &next)
            .is_err());
        assert_eq!(fs::read(&trunk_path).unwrap(), committed_body);
        let reopened = Store::new(homes);
        let old_summary = reopened.load_trunk_index("w1", "s1", 0).unwrap().remove(0);
        let still_old = reopened.load_trunk("w1", "s1", 0, &old_summary).unwrap();
        assert_eq!(still_old.summary.title, "old");
        assert_eq!(still_old.batches[0].summary.text, "old");

        let mut confirmed = String::from("old");
        for (index, step) in [
            crate::config::tests::file_replace_test_hooks::Step::TempCreated,
            crate::config::tests::file_replace_test_hooks::Step::PermissionsSet,
            crate::config::tests::file_replace_test_hooks::Step::BodyWritten,
            crate::config::tests::file_replace_test_hooks::Step::FileSynced,
            crate::config::tests::file_replace_test_hooks::Step::BeforeReplace,
            crate::config::tests::file_replace_test_hooks::Step::Replaced,
            crate::config::tests::file_replace_test_hooks::Step::DirectorySynced,
        ]
        .into_iter()
        .enumerate()
        {
            let candidate = make_trunk(&format!("step-{index}"), &format!("step-{index}"));
            let reached = Arc::new(std::sync::Barrier::new(2));
            let proceed = Arc::new(std::sync::Barrier::new(2));
            crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(
                &trunk_path,
                step,
            );
            crate::config::tests::file_replace_test_hooks::pause_next_file_replace_at(
                &trunk_path,
                step,
                reached.clone(),
                proceed.clone(),
            );
            let writer_store = reopened.clone();
            let writer = std::thread::spawn(move || {
                writer_store.write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &candidate)
            });
            reached.wait();
            let before_replace = matches!(
                step,
                crate::config::tests::file_replace_test_hooks::Step::TempCreated
                    | crate::config::tests::file_replace_test_hooks::Step::PermissionsSet
                    | crate::config::tests::file_replace_test_hooks::Step::BodyWritten
                    | crate::config::tests::file_replace_test_hooks::Step::FileSynced
                    | crate::config::tests::file_replace_test_hooks::Step::BeforeReplace
            );
            let visible = Store::new(reopened.homes.clone());
            let summary = visible.load_trunk_index("w1", "s1", 0).unwrap().remove(0);
            let observed = visible.load_trunk("w1", "s1", 0, &summary).unwrap();
            let expected = if before_replace {
                confirmed.clone()
            } else {
                format!("step-{index}")
            };
            assert_eq!(observed.summary.title, expected);
            assert_eq!(observed.batches[0].summary.text, expected);
            proceed.wait();
            let result = writer.join().unwrap();
            assert_eq!(result.is_ok(), !before_replace);
            if result.is_ok() {
                confirmed = expected;
            }
            let reopened_again = Store::new(reopened.homes.clone());
            let summary = reopened_again
                .load_trunk_index("w1", "s1", 0)
                .unwrap()
                .remove(0);
            let committed = reopened_again.load_trunk("w1", "s1", 0, &summary).unwrap();
            assert_eq!(committed.summary.title, confirmed);
            assert_eq!(committed.batches[0].summary.text, confirmed);
        }

        crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(
            &trunk_path,
            crate::config::tests::file_replace_test_hooks::Step::Replaced,
        );
        reopened
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &next)
            .unwrap();
        let after_commit = reopened.load_trunk("w1", "s1", 0, &old_summary).unwrap();
        assert_eq!(after_commit.summary.title, "new");
        assert_eq!(after_commit.batches[0].summary.text, "new");

        let after_directory_sync = make_trunk("directory-synced", "directory-synced");
        crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(
            &trunk_path,
            crate::config::tests::file_replace_test_hooks::Step::DirectorySynced,
        );
        reopened
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &after_directory_sync)
            .unwrap();
        let reopened_final = Store::new(reopened.homes.clone());
        let summary = reopened_final
            .load_trunk_index("w1", "s1", 0)
            .unwrap()
            .remove(0);
        let complete_new = reopened_final.load_trunk("w1", "s1", 0, &summary).unwrap();
        assert_eq!(complete_new.summary.title, "directory-synced");
        assert_eq!(complete_new.batches[0].summary.text, "directory-synced");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn trunk_writer_killed_during_atomic_replace_never_tears() {
        use crate::config::tests::file_replace_test_hooks::{pause_next_file_replace_at, Step};
        use std::process::{Command, Stdio};
        use std::sync::Barrier;
        use std::time::{Duration, Instant};

        const ROOT: &str = "GENET_TEST_TRUNK_CRASH_ROOT";
        const STEP: &str = "GENET_TEST_TRUNK_CRASH_STEP";
        const STEPS: [Step; 7] = [
            Step::TempCreated,
            Step::PermissionsSet,
            Step::BodyWritten,
            Step::FileSynced,
            Step::BeforeReplace,
            Step::Replaced,
            Step::DirectorySynced,
        ];
        let open = |path: &Path| {
            let homes = WorkspaceHomes::default();
            homes.attach_project("w1", "folder", path);
            Store::new(homes)
        };
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let step = STEPS[std::env::var(STEP).unwrap().parse::<usize>().unwrap()];
            let store = open(&root);
            let file = store.round_paths("w1", "s1", 0).unwrap()[1]
                .clone()
                .join(trunk_file_name(0));
            let reached = Arc::new(Barrier::new(2));
            pause_next_file_replace_at(&file, step, reached.clone(), Arc::new(Barrier::new(2)));
            let failed = root.join("replace-failed");
            std::thread::spawn(move || {
                if let Err(error) = store.write_trunk_for_round(
                    "w1",
                    "s1",
                    0,
                    None,
                    &HashMap::new(),
                    &make_trunk("new", "new"),
                ) {
                    fs::write(failed, format!("{error:#}")).unwrap();
                }
            });
            reached.wait();
            fs::write(root.join("replace-paused"), b"ready").unwrap();
            loop {
                std::thread::park();
            }
        }

        for (index, step) in STEPS.into_iter().enumerate() {
            let root = tempfile::tempdir().unwrap();
            let store = open(root.path());
            store.save_meta(&meta("s1", "w1", root.path())).unwrap();
            store
                .write_trunk_for_round(
                    "w1",
                    "s1",
                    0,
                    None,
                    &HashMap::new(),
                    &make_trunk("old", "old"),
                )
                .unwrap();
            drop(store);
            let mut writer = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session::store::project_home_tests::trunk_writer_killed_during_atomic_replace_never_tears",
                ])
                .env(ROOT, root.path())
                .env(STEP, index.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let ready = root.path().join("replace-paused");
            let failed = root.path().join("replace-failed");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.is_file()
                && !failed.is_file()
                && Instant::now() < deadline
                && writer.try_wait().unwrap().is_none()
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let observe = || -> Result<(String, String)> {
                let reader = open(root.path());
                let summaries = reader.load_trunk_index("w1", "s1", 0)?;
                let summary = summaries.first().context("missing round index")?;
                let trunk = reader.load_trunk("w1", "s1", 0, summary)?;
                let batch = trunk.batches.first().context("missing trunk body")?;
                Ok((summary.title.clone(), batch.summary.text.clone()))
            };
            let before = ready.is_file().then(observe);
            let killed = writer.kill();
            let status = writer.wait().unwrap();
            assert!(
                before.is_some(),
                "writer never reached {step:?}: {status} {}",
                fs::read_to_string(failed).unwrap_or_default()
            );
            killed.unwrap();
            assert!(!status.success(), "writer must be killed at {step:?}");
            let expected = if matches!(step, Step::Replaced | Step::DirectorySynced) {
                "new"
            } else {
                "old"
            };
            let expected = (expected.to_owned(), expected.to_owned());
            assert_eq!(before.unwrap().unwrap(), expected, "reader during {step:?}");
            assert_eq!(
                observe().unwrap(),
                expected,
                "reopen after kill at {step:?}"
            );
        }
    }

    #[test]
    fn legacy_confirmation_prefix_and_new_frames_reopen_as_one_conversation() {
        let root = tempfile::tempdir().unwrap();
        let open = || {
            let homes = WorkspaceHomes::default();
            homes.attach_project("w1", "folder", root.path());
            Store::new(homes)
        };
        let store = open();
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let dir = store.session_dir("w1", "s1").unwrap();
        let message = |id: &str| TimelineItem::UserMessage {
            id: id.into(),
            text: id.into(),
            attachments: vec![],
            origin: None,
        };
        let old = message("confirmed before upgrade");
        let mut legacy = Vec::new();
        write_history_rows(&mut legacy, narrative_rows(std::slice::from_ref(&old))).unwrap();
        fs::write(
            dir.join(LEGACY_CHAT_PENDING),
            (legacy.len() as u64).to_le_bytes(),
        )
        .unwrap();
        write_history_rows(
            &mut legacy,
            narrative_rows(&[message("unconfirmed old tail")]),
        )
        .unwrap();
        fs::write(dir.join(LEGACY_CHAT), &legacy).unwrap();

        let first = message("first after upgrade");
        store
            .append_chat_items(None, "w1", "s1", std::slice::from_ref(&first))
            .unwrap();
        drop(store);
        let second = message("second after restart");
        let reopened = open();
        reopened
            .append_chat_items(None, "w1", "s1", std::slice::from_ref(&second))
            .unwrap();
        assert_eq!(
            reopened.load_chat("w1", "s1").unwrap().items,
            [old, first, second]
        );
        assert_eq!(fs::read(dir.join(LEGACY_CHAT)).unwrap(), legacy);
    }

    #[test]
    fn legacy_digest_trunk_body_remains_readable_and_verified() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let summary: RoundTrunkSummary = serde_json::from_value(serde_json::json!({
            "index": 0, "firstItemId": "body", "blobCount": 0, "title": "confirmed"
        }))
        .unwrap();
        let batch: RoundBatchSummary = serde_json::from_value(serde_json::json!({
            "index": 0, "firstItemId": "body", "blobCount": 0, "text": "confirmed"
        }))
        .unwrap();
        let trunk = RoundTrunk {
            summary,
            batches: vec![RoundBatch {
                summary: batch,
                monologue: None,
                blobs: Vec::new(),
            }],
        };
        let combined = trunk_rows(&trunk, None, &HashMap::new()).unwrap();
        let header_end = combined
            .iter()
            .position(|byte| *byte == b'\n')
            .expect("header row");
        let legacy_body = &combined[header_end + 1..];
        let digest = format!("{:x}", Sha256::digest(legacy_body));
        let mut index_row = serde_json::to_value(&trunk.summary).unwrap();
        index_row["bodySha256"] = Value::String(digest.clone());
        let index_path = store.round_paths("w1", "s1", 0).unwrap()[0]
            .clone()
            .join(TRUNK_INDEX_FILE);
        fs::create_dir_all(index_path.parent().unwrap()).unwrap();
        fs::write(&index_path, format!("{}\n", index_row)).unwrap();
        let path = index_path.with_file_name(format!("t-0000-{digest}.jsonl"));
        fs::write(&path, legacy_body).unwrap();
        let summary = store.load_trunk_index("w1", "s1", 0).unwrap().remove(0);
        let expanded = store.load_trunk("w1", "s1", 0, &summary).unwrap();
        assert_eq!(expanded.summary.index, summary.index);
        assert_eq!(expanded.summary.title, summary.title);
        assert_eq!(expanded.summary.batches, [trunk.batches[0].summary.clone()]);
        assert_eq!(expanded.batches[0].summary.text, "confirmed");
        fs::write(&path, b"tampered\n").unwrap();
        let error = store.load_trunk("w1", "s1", 0, &summary).unwrap_err();
        assert!(error.to_string().contains("trunk body digest mismatch"));

        for invalid in [Value::Null, Value::String("z".repeat(64))] {
            index_row["bodySha256"] = invalid;
            fs::write(&index_path, format!("{index_row}\n")).unwrap();
            assert_eq!(
                store.load_trunk_index("w1", "s1", 0).unwrap(),
                [summary.clone()]
            );
            let error = store.load_trunk("w1", "s1", 0, &summary).unwrap_err();
            assert!(error.to_string().contains("invalid bodySha256"));
        }

        // The older, unheaded body is indexed separately and has always
        // tolerated unknown or torn JSON rows after its readable facts.
        fs::write(
            &index_path,
            format!("{}\n", serde_json::to_value(&trunk.summary).unwrap()),
        )
        .unwrap();
        let plain = index_path.with_file_name(trunk_file_name(summary.index));
        fs::write(plain, [legacy_body, b"{torn\n"].concat()).unwrap();
        let expanded = store.load_trunk("w1", "s1", 0, &summary).unwrap();
        assert_eq!(expanded.batches[0].summary.text, "confirmed");
    }

    #[test]
    fn concurrent_round_reads_never_mix_committed_summary_and_body_versions() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Barrier,
        };

        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let make_trunk = |version: usize| {
            let value = format!("version-{version}");
            let summary: RoundTrunkSummary = serde_json::from_value(serde_json::json!({
                "index": 0, "firstItemId": "body", "blobCount": 0, "title": value
            }))
            .unwrap();
            let batch: RoundBatchSummary = serde_json::from_value(serde_json::json!({
                "index": 0, "firstItemId": "body", "blobCount": 0, "text": value
            }))
            .unwrap();
            RoundTrunk {
                summary,
                batches: vec![RoundBatch {
                    summary: batch,
                    monologue: None,
                    blobs: Vec::new(),
                }],
            }
        };
        // Start on the legacy representation while readers and the writer
        // race the upgrade to a trunk with a header.
        let legacy = make_trunk(0);
        let dir = store.round_paths("w1", "s1", 0).unwrap()[0].clone();
        fs::create_dir_all(&dir).unwrap();
        let bytes = trunk_rows(&legacy, None, &HashMap::new()).unwrap();
        let body = bytes.splitn(2, |byte| *byte == b'\n').nth(1).unwrap();
        fs::write(dir.join(trunk_file_name(0)), body).unwrap();
        fs::write(
            dir.join(TRUNK_INDEX_FILE),
            format!("{}\n", serde_json::to_value(&legacy.summary).unwrap()),
        )
        .unwrap();
        let store = Arc::new(store);
        let start = Arc::new(Barrier::new(3));
        let done = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let writer_store = store.clone();
            let writer_start = start.clone();
            let writer_done = done.clone();
            let writer = scope.spawn(move || {
                writer_start.wait();
                for version in 1..=100 {
                    writer_store
                        .write_trunk_for_round(
                            "w1",
                            "s1",
                            0,
                            None,
                            &HashMap::new(),
                            &make_trunk(version),
                        )
                        .unwrap();
                    std::thread::yield_now();
                }
                writer_done.store(true, Ordering::Release);
            });
            let reader_store = store.clone();
            let reader_start = start.clone();
            let reader_done = done.clone();
            let reader = scope.spawn(move || {
                reader_start.wait();
                loop {
                    for summary in reader_store.load_trunk_index("w1", "s1", 0).unwrap() {
                        let trunk = reader_store.load_trunk("w1", "s1", 0, &summary).unwrap();
                        assert_eq!(trunk.batches[0].summary.text, trunk.summary.title);
                    }
                    if reader_done.load(Ordering::Acquire) {
                        break;
                    }
                }
            });
            start.wait();
            writer.join().unwrap();
            reader.join().unwrap();
        });
    }

    #[test]
    fn concurrent_trunk_commits_publish_all_stable_summary_files() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        store.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let store = std::sync::Arc::new(store);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let store = store.clone();
                scope.spawn(move || {
                    for index in (worker..100).step_by(4) {
                        let summary: RoundTrunkSummary =
                            serde_json::from_value(serde_json::json!({
                                "index": index, "firstItemId": format!("item-{index}"),
                                "blobCount": 0, "title": format!("trunk-{index}")
                            }))
                            .unwrap();
                        let trunk = RoundTrunk {
                            summary,
                            batches: Vec::new(),
                        };
                        store
                            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk)
                            .unwrap();
                    }
                });
            }
        });
        let rows = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rows.len(), 100);
        for (index, summary) in rows.iter().enumerate() {
            assert_eq!(summary.index, index as u32);
            assert_eq!(summary.title, format!("trunk-{index}"));
            assert_eq!(
                store
                    .load_trunk("w1", "s1", 0, summary)
                    .unwrap()
                    .summary
                    .title,
                summary.title
            );
        }
    }

    #[tokio::test]
    async fn checks_pending_interactions_under_one_confirmation_across_homes() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let last = root.path().join("last");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&last).unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "owner-1", &first);
        homes.attach_project("w2", "owner-2", &last);
        let store = Store::new(homes);
        let mut session = meta("s_first", "w1", &first);
        store.save_meta(&session).unwrap();
        store.save_meta(&meta("s_last", "w2", &last)).unwrap();

        let gate = Arc::new(tokio::sync::Mutex::new(()));
        store.catalog().unwrap().sweep_locks.insert(
            Some(store.homes.sessions_dir("w2").unwrap()),
            Arc::downgrade(&gate),
        );
        let held = gate.lock().await;
        let reading = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .pending_interactions(&["w1".into(), "w2".into()])
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while Arc::strong_count(&gate) == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the observation reached the second home");

        session.interaction = HumanInteraction::Waiting(PermissionRequest {
            id: "permission".into(),
            kind: genehub_proto::PermissionRequestKind::Permission,
            title: "Continue?".into(),
            detail: None,
            tool_call_id: None,
            options: Vec::new(),
            questions: None,
        });
        store.save_meta(&session).unwrap();
        drop(held);
        let pending = tokio::time::timeout(std::time::Duration::from_secs(5), reading)
            .await
            .expect("the observation restarted and finished")
            .unwrap()
            .unwrap();
        assert_eq!(pending, ["s_first"]);
    }

    fn meta(id: &str, workspace_id: &str, cwd: &Path) -> SessionMeta {
        SessionMeta {
            inbox: Default::default(),
            execution_retired: false,
            execution_cleanup: None,
            checkpoint: Default::default(),
            drafts: vec![],
            id: id.into(),
            workspace_id: workspace_id.into(),
            format: SESSION_FORMAT,
            agent_id: "genet".into(),
            tag_routing: false,
            routing_tags: Vec::new(),
            media_tags: Vec::new(),
            title: Some(id.into()),
            title_locked: false,
            labels: Vec::new(),
            description: None,
            cwd: cwd.to_path_buf(),
            model_id: None,
            mode_id: None,
            effort_id: None,
            fast: None,
            runtime_values: Default::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived: false,
            context_seed_generation: None,
            interaction: HumanInteraction::None,
            lineage: None,
            history_only: false,
            imported: None,
        }
    }

    #[tokio::test]
    async fn durable_metadata_validation_does_not_join_an_older_observation() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let reader = Store::new(homes.clone());
        let writer = Store::new(homes);
        let mut session = meta("s_observed", "w1", root.path());
        writer.save_meta(&session).unwrap();

        let sampled = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let old_read = {
            let reader = reader.clone();
            let sampled = sampled.clone();
            let release = release.clone();
            tokio::spawn(async move {
                let revision = reader.homes_revision();
                let key = serde_json::to_string(&(revision, Some("w1"))).unwrap();
                reader
                    .summary_source
                    .query(Some(&key), |_| async {
                        let observed = reader.fresh_metadata_scan(Some(&["w1"])).await?;
                        sampled.notify_one();
                        release.notified().await;
                        anyhow::Ok(Arc::new(observed))
                    })
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), sampled.notified())
            .await
            .expect("the older validation sampled the disk");
        let revision = reader.summary_source.revision();
        session.title = Some("written by another daemon".into());
        session.imported = Some(ImportedSessionMeta {
            source_key: "durable-import".into(),
            agent_id: session.agent_id.clone(),
            continuation: ImportContinuation::Native,
            warnings: vec![],
            coverage: None,
        });
        writer.save_meta(&session).unwrap();
        assert_eq!(reader.summary_source.revision(), revision);

        let current = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.imported_source_keys("w1"),
        )
        .await;
        release.notify_one();
        let previous = old_read.await.unwrap().unwrap();
        assert_eq!(
            previous
                .iter()
                .find_map(|row| row.as_ref().ok())
                .unwrap()
                .title
                .as_deref(),
            Some("s_observed")
        );
        assert_eq!(
            current
                .expect("this validation must read the current file")
                .unwrap(),
            HashSet::from(["durable-import".into()])
        );
    }

    #[test]
    fn metadata_commit_cannot_publish_after_its_workspace_moves() {
        let original = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", original.path());
        let store = Store::new(homes.clone());
        let candidate = meta("s_rebind", "w1", original.path());
        let before = store.summary_source.revision();
        let old_session = sessions_dir(original.path()).join(&candidate.id);

        std::thread::scope(|scope| {
            let catalog = store.catalog().unwrap();
            let writer = scope.spawn(|| store.save_meta(&candidate));
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !old_session.join(WRITER_NAME).exists() {
                assert!(
                    std::time::Instant::now() < until,
                    "metadata writer never acquired its original home"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            homes.attach("w1", replacement.path());
            drop(catalog);
            let error = writer.join().unwrap().unwrap_err();
            assert!(error.to_string().contains("workspace registration changed"));
        });

        assert!(!old_session.join("meta.json").exists());
        assert!(!sessions_dir(replacement.path())
            .join(&candidate.id)
            .join("meta.json")
            .exists());
        assert!(store.confirmed_metadata(&candidate.catalog_ref()).is_none());
        assert_eq!(store.summary_source.revision(), before);
        store.save_meta(&candidate).unwrap();
        assert!(sessions_dir(replacement.path())
            .join(&candidate.id)
            .join("meta.json")
            .is_file());
    }

    #[test]
    fn workspace_remains_bound_while_confirmed_metadata_is_installed() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes.clone());
        let candidate = meta("s_install_binding", "w1", root.path());
        let key = candidate.catalog_ref();
        let path = sessions_dir(root.path())
            .join(&candidate.id)
            .join("meta.json");
        let before = store.summary_source.revision();
        store
            .commit_metadata(candidate, None, None, None, |installed| {
                assert!(path.is_file());
                assert_eq!(installed.catalog_ref(), key);
                assert_eq!(store.summary_source.revision(), before);
                let could_rebind = std::thread::scope(|scope| {
                    scope
                        .spawn(|| homes.homes.try_write().is_ok())
                        .join()
                        .unwrap()
                });
                assert!(
                    !could_rebind,
                    "the workspace binding retired before publication"
                );
            })
            .unwrap();
        assert!(homes.homes.try_write().is_ok());
        assert_eq!(store.summary_source.revision(), before + 1);
        assert!(store.confirmed_metadata(&key).is_some());
    }

    #[test]
    fn deleting_a_session_cannot_commit_against_a_retired_workspace_binding() {
        let original = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", original.path());
        let store = Store::new(homes.clone());
        let session = meta("s_delete_rebind", "w1", original.path());
        store.save_meta(&session).unwrap();
        let original_path = store.raw_session_dir("w1", &session.id).unwrap();
        let tombstone = store.tombstone_path("w1", &session.id).unwrap();
        let before = store.summary_source.revision();

        let result = std::thread::scope(|scope| {
            let catalog = store.catalog().unwrap();
            let deletion = scope.spawn(|| store.delete("w1", &session.id));
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !tombstone.parent().unwrap().is_dir() {
                assert!(
                    std::time::Instant::now() < until,
                    "deletion did not prepare its workspace"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            homes.attach("w1", replacement.path());
            drop(catalog);
            deletion.join().unwrap()
        });

        assert!(
            original_path.join("meta.json").is_file(),
            "retired workspace lost its session"
        );
        assert!(!tombstone.exists());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("workspace registration changed"));
        assert_eq!(store.summary_source.revision(), before);
    }

    #[test]
    fn uses_one_catalog_epoch_for_a_confirmed_workspace_group() {
        let first = Path::new("first");
        let second = Path::new("second");
        let homes = WorkspaceHomes::default();
        homes.attach("retired", first);
        homes.attach("unchanged", second);
        let mut source = homes.registration_source.subscribe();
        let revision = *source.borrow();
        let home = |root: &Path| WorkspaceHome {
            root: root.to_owned(),
            project_key: "folder".into(),
            aliases: Vec::new(),
        };
        let group = || [("child-a", home(first)), ("child-b", home(second))];
        homes.update_registration(group(), ["retired"]);
        assert!(source.has_changed().unwrap());
        assert_eq!(*source.borrow_and_update(), revision + 1);
        assert!(homes.root("retired").is_err());
        assert_eq!(homes.root("unchanged").unwrap(), second);
        assert_eq!(homes.root("child-a").unwrap(), first);
        assert_eq!(homes.root("child-b").unwrap(), second);
        homes.update_registration(group(), ["retired"]);
        assert!(!source.has_changed().unwrap());
        assert_eq!(*source.borrow(), revision + 1);
    }

    #[tokio::test]
    async fn a_cold_project_page_does_not_scan_another_home() {
        let first = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", first.path());
        homes.attach("w2", other.path());
        let owned = titled("s_first", "first", first.path());
        let unrelated = titled("s_other", "other", other.path());
        write_elsewhere(first.path(), &owned, None);
        write_elsewhere(other.path(), &unrelated, None);
        let store = Store::new(homes);

        assert_eq!(
            store
                .metadata_page(
                    &SessionPageScope::new(Some("w1".into()), true, false),
                    None,
                    10,
                    None
                )
                .await
                .unwrap()
                .0[0]
                .id,
            owned.id
        );
        assert!(store.confirmed_metadata(&unrelated.catalog_ref()).is_none());
        assert_eq!(
            store
                .metadata_page(&SessionPageScope::new(None, true, false), None, 10, None)
                .await
                .unwrap()
                .0
                .len(),
            2
        );
        assert!(store.catalog().unwrap().reconciled.is_some());
    }

    #[tokio::test]
    async fn a_new_owner_cut_reports_disappeared_physical_entries() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes.clone());
        let gone = titled("s_gone", "gone", root.path());
        let keep = titled("s_keep", "keep", root.path());
        write_elsewhere(root.path(), &gone, None);
        write_elsewhere(root.path(), &keep, None);
        store.reconcile_observation(None).await.unwrap();
        assert!(store.confirmed_metadata(&gone.catalog_ref()).is_some());

        let path = store.session_dir("w1", &gone.id).unwrap();
        fs::rename(path, root.path().join("session.moved")).unwrap();
        homes.attach_project("w2", "second", root.path());
        store.reconcile_observation(None).await.unwrap();
        assert!(store.confirmed_metadata(&gone.catalog_ref()).is_none());
        assert!(store.confirmed_metadata(&keep.catalog_ref()).is_some());
    }

    #[test]
    fn a_failed_tombstone_save_keeps_the_confirmed_row_and_version() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        let meta = meta("s1", "w1", root.path());
        store.save_meta(&meta).unwrap();
        let source = &store.summary_source;
        let revision = source.revision();
        let directory = store.raw_session_dir("w1", "s1").unwrap();
        let marker = store.tombstone_path("w1", "s1").unwrap();

        fail_next_file_replace_at(&marker, Step::BeforeReplace);
        assert!(store.delete("w1", "s1").is_err());
        assert!(!marker.exists());
        assert_eq!(source.revision(), revision);
        assert_eq!(
            store.confirmed_metadata(&meta.catalog_ref()).as_deref(),
            Some(&meta)
        );
        assert!(directory.join("meta.json").exists());

        fail_next_file_replace_at(&marker, Step::Replaced);
        store.delete("w1", "s1").unwrap();
        assert!(marker.is_file());
        assert_eq!(source.revision(), revision + 1);
        assert!(store.confirmed_metadata(&meta.catalog_ref()).is_none());
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        assert!(Store::new(homes).load_meta("w1", "s1").is_err());
    }

    #[test]
    fn reconstructed_context_only_advances_to_the_confirmed_seed() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        let meta = meta("s1", "w1", root.path());
        let owner = meta.catalog_ref();
        store.save_meta(&meta).unwrap();
        let path = store.session_dir("w1", "s1").unwrap().join("seed.json");
        let pending = ContextSeed {
            state: ContextSeedState::Pending,
            generation: None,
            text: "inherited context".into(),
            target_agent_id: Some("agent".into()),
            target_model_id: None,
        };
        store.save_seed(&owner, &pending).unwrap();
        let applying = ContextSeed {
            state: ContextSeedState::Applying,
            ..pending.clone()
        };
        fail_next_file_replace_at(&path, Step::BeforeReplace);
        assert!(store.save_seed(&owner, &applying).is_err());
        assert_eq!(store.load_seed("w1", "s1").unwrap(), Some(pending));
        fail_next_file_replace_at(&path, Step::Replaced);
        store.save_seed(&owner, &applying).unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        assert_eq!(
            Store::new(homes).load_seed("w1", "s1").unwrap(),
            Some(applying)
        );
    }

    #[test]
    fn operation_intent_recovers_the_exact_id_after_replacement() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        let parameters = serde_json::json!({"agent": "agent"});
        let (id, directory, _) = store
            .creation_intent("w1", "operation", &parameters)
            .unwrap();
        let path = directory.join("creation.json");
        fail_next_file_replace_at(&path, Step::Replaced);
        let (reserved, summary) = store
            .reserve_creation("w1", "operation", &parameters)
            .unwrap();
        assert_eq!(reserved, id);
        assert!(summary.is_none());
        assert_eq!(
            store
                .reserve_creation("w1", "operation", &parameters)
                .unwrap()
                .0,
            id
        );
        assert!(store
            .reserve_creation(
                "w1",
                "operation",
                &serde_json::json!({"agent": "different"})
            )
            .is_err());
    }

    #[tokio::test]
    async fn authoritative_lookup_finds_a_newer_copy_before_its_directory_is_indexed() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w_first", "folder", first.path());
        homes.attach_project("w_second", "folder", second.path());
        let store = Store::new(homes);
        let mut original = meta("s_copy", "w_first", first.path());
        original.updated_at_ms = 10;
        store.save_meta(&original).unwrap();
        store.read_catalog(None, |_, _| ()).await.unwrap();

        let mut copy = meta("s_copy", "w_second", second.path());
        copy.updated_at_ms = 20;
        write_elsewhere(second.path(), &copy, None);

        assert_eq!(
            store.find_meta("s_copy").await.unwrap().workspace_id,
            "w_first"
        );
        assert_eq!(
            store.find_meta_latest("s_copy").await.unwrap().workspace_id,
            "w_second"
        );
        assert!(store.find_meta_latest("../s_copy").await.is_none());
        for id in ["", "."] {
            assert!(store.find_meta(id).await.is_none());
            assert!(store.session_dir("w_first", id).is_err());
            assert!(store.tombstone_path("w_first", id).is_err());
        }
        assert_eq!(
            store
                .find_bound_meta(&original.catalog_ref())
                .await
                .unwrap()
                .workspace_id,
            "w_first"
        );

        let original_file = store
            .session_dir("w_first", "s_copy")
            .unwrap()
            .join("meta.json");
        std::fs::remove_file(original_file).unwrap();
        assert!(store
            .find_bound_meta(&original.catalog_ref())
            .await
            .is_none());
        assert_eq!(
            store.find_meta("s_copy").await.unwrap().workspace_id,
            "w_second",
            "a stale index hit still falls back to the unobserved home"
        );
    }

    #[tokio::test]
    async fn project_views_share_one_physical_lock_but_not_session_ownership() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w_folder", "folder", root.path());
        homes.attach_project("w_workspace", "workspace:suite", root.path());
        let store = Store::new(homes.clone());

        store
            .save_meta(&meta("s_folder", "w_folder", root.path()))
            .unwrap();
        store
            .save_meta(&meta("s_workspace", "w_workspace", root.path()))
            .unwrap();

        let listed = store.list_meta_for_recovery().await.unwrap();
        assert_eq!(listed.len(), 2, "the shared directory is scanned once");
        assert!(listed.iter().any(|meta| meta.workspace_id == "w_folder"));
        assert!(listed.iter().any(|meta| meta.workspace_id == "w_workspace"));
        assert!(store.load_meta("w_workspace", "s_folder").is_err());

        homes.detach("w_folder");
        let listed = store.list_meta_for_recovery().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspace_id, "w_workspace");
        assert!(root
            .path()
            .join(".genethub/sessions/s_folder/meta.json")
            .is_file());

        homes.attach_project("w_folder", "folder", root.path());
        assert_eq!(store.list_meta_for_recovery().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_legacy_workspace_file_key_is_claimed_by_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w_old", "workspace:filehash", root.path());
        let store = Store::new(homes.clone());
        store
            .save_meta(&meta("s_old", "w_old", root.path()))
            .unwrap();

        homes.detach("w_old");
        homes.attach_project_aliased(
            "w_dir",
            "folder",
            &["workspace:filehash".into()],
            root.path(),
        );
        let listed = store.list_meta_for_recovery().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "s_old");
        assert_eq!(listed[0].workspace_id, "w_dir");
    }

    #[test]
    fn a_meta_written_before_title_lock_reads_back_unlocked() {
        let raw = r#"{
            "id": "s1",
            "agentId": "genet",
            "title": "旧会话",
            "cwd": "/tmp",
            "modelId": null,
            "modeId": null,
            "createdAtMs": 1,
            "updatedAtMs": 1
        }"#;
        let meta: SessionMeta = serde_json::from_str(raw).unwrap();
        assert!(!meta.title_locked);
        assert_eq!(meta.title.as_deref(), Some("旧会话"));
    }

    #[test]
    fn latin_agent_title_does_not_replace_a_cjk_prompt_title() {
        assert!(!agent_title_fits_current(
            Some("生成三张风景画，简笔风"),
            "Sketchy Scenery Creator"
        ));
        assert!(agent_title_fits_current(
            Some("Fix the login redirect"),
            "修复登录跳转"
        ));
        assert!(agent_title_fits_current(
            Some("生成三张风景画，简笔风"),
            "简笔风景"
        ));
    }

    #[test]
    fn catalog_headings_are_not_session_names() {
        assert!(is_catalog_noise_title("Skill Selection Guidance"));
        assert!(is_catalog_noise_title("  genehub-html-preview  "));
        assert!(is_catalog_noise_title("  genehub-preview  "));
        assert!(is_catalog_noise_title("GeneHub Introspect"));
        assert!(!is_catalog_noise_title("修复登录跳转"));
        assert!(!is_catalog_noise_title("genet-beta 更新到最新"));
    }

    #[test]
    fn catalog_noise_title_is_replaced_by_the_first_user_line() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach_project("w1", "folder", root.path());
        let store = Store::new(homes);
        let mut session = meta("s1", "w1", root.path());
        session.title = Some("Skill Selection Guidance".into());
        store.save_meta(&session).unwrap();
        store
            .append_chat_items(
                None,
                "w1",
                "s1",
                &[TimelineItem::UserMessage {
                    origin: None,
                    id: "u1".into(),
                    text: "genet-beta 更新到最新".into(),
                    attachments: vec![],
                }],
            )
            .unwrap();

        let stale = session;
        let mut session = store.repair_catalog_noise_title(&stale, None).unwrap();
        assert_eq!(session.title.as_deref(), Some("genet-beta 更新到最新"));
        assert_eq!(session.updated_at_ms, 1, "a title repair is not activity");
        let loaded = store.load_meta("w1", "s1").unwrap();
        assert_eq!(loaded.title.as_deref(), Some("genet-beta 更新到最新"));
        assert_eq!(loaded.updated_at_ms, 1);

        session.title = Some("User's concurrent rename".into());
        session.title_locked = true;
        session.description = Some("Keep edited fields".into());
        store.save_meta(&session).unwrap();
        let revision = store.summary_source.revision();
        assert!(store.repair_catalog_noise_title(&stale, None).is_none());
        assert_eq!(stale.title.as_deref(), Some("Skill Selection Guidance"));
        assert_eq!(store.load_meta("w1", "s1").unwrap(), session);
        assert_eq!(store.summary_source.revision(), revision);
    }

    #[test]
    fn session_contention_and_deletion_leave_feedback_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let holder_homes = WorkspaceHomes::default();
        holder_homes.attach_project("w1", "folder", root.path());
        let holder = Store::new(holder_homes);
        let other_homes = WorkspaceHomes::default();
        other_homes.attach_project("w1", "folder", root.path());
        let other = Store::new(other_homes);
        holder.save_meta(&meta("s1", "w1", root.path())).unwrap();
        let contention = other
            .save_meta(&meta("s1", "w1", root.path()))
            .unwrap_err()
            .to_string();
        holder.delete("w1", "s1").unwrap();

        assert!(contention.contains(crate::channel::PRODUCT));
        assert!(!root.path().join(".genethub/sessions/s1").exists());
        // Runtime capture through a scoped tracing subscriber is racy when
        // workspace test binaries rebuild tracing's process-global callsite
        // interest cache in parallel. Keep the behavior assertions above and
        // pin the structured diagnostics at their source instead.
        let source = include_str!("store.rs");
        for event in [
            "session_writer_contended",
            "session_tombstoned",
            "session_cleanup_succeeded",
        ] {
            assert!(
                source.contains(&format!("event = \"{event}\"")),
                "missing structured {event} diagnostic"
            );
        }
    }

    /// Writes `meta.json` the way another GeneHub process would: a temporary
    /// file renamed into place, optionally with an old modification time.
    fn write_elsewhere(root: &Path, meta: &SessionMeta, modified: Option<std::time::SystemTime>) {
        let dir = root.join(".genethub/sessions").join(&meta.id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut value = serde_json::to_value(meta).unwrap();
        value["projectKey"] = Value::String("folder".into());
        let temporary = dir.join(".meta.json.tmp");
        std::fs::write(&temporary, serde_json::to_vec(&value).unwrap()).unwrap();
        if let Some(modified) = modified {
            std::fs::File::options()
                .write(true)
                .open(&temporary)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        std::fs::rename(&temporary, dir.join("meta.json")).unwrap();
    }

    fn hour_ago() -> Option<std::time::SystemTime> {
        Some(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
    }

    fn titled(id: &str, title: &str, root: &Path) -> SessionMeta {
        SessionMeta {
            title: Some(title.into()),
            ..meta(id, "w1", root)
        }
    }

    async fn title_of(store: &Store, workspace: Option<&str>, id: &str) -> Option<String> {
        store
            .read_catalog(workspace, |_, rows| {
                rows.window(None)
                    .find(|meta| {
                        meta.id == id
                            && workspace.is_none_or(|workspace| workspace == meta.workspace_id)
                    })?
                    .title
                    .clone()
            })
            .await
            .unwrap()
    }

    impl Store {
        /// Everything comes due, as if the cold period had passed.
        fn age_catalog(&self) {
            let mut cache = self.page_catalog.lock().unwrap();
            let now = std::time::Instant::now();
            cache.invalidate_reconciliation();
            for watch in cache
                .files
                .values_mut()
                .filter_map(|file| file.watch.as_mut())
            {
                watch.hurry(now);
            }
            for home in cache.homes.values_mut() {
                home.watch.hurry(now);
                home.validated = None;
            }
        }

        fn forget_validation(&self) {
            let mut cache = self.page_catalog.lock().unwrap();
            cache.invalidate_reconciliation();
            for home in cache.homes.values_mut() {
                home.validated = None;
            }
        }
    }

    #[tokio::test]
    async fn an_unscoped_read_serves_the_index_and_a_scoped_read_sees_another_writer() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        write_elsewhere(
            root.path(),
            &titled("s_cold", "aa", root.path()),
            hour_ago(),
        );
        assert_eq!(
            title_of(&store, None, "s_cold").await.as_deref(),
            Some("aa")
        );

        write_elsewhere(
            root.path(),
            &titled("s_cold", "bb", root.path()),
            hour_ago(),
        );
        store.forget_validation();
        store.reconcile_observation(None).await.unwrap();
        assert_eq!(
            title_of(&store, None, "s_cold").await.as_deref(),
            Some("aa"),
            "a background pass must not walk paths that are not due"
        );
        assert_eq!(
            title_of(&store, Some("w1"), "s_cold").await.as_deref(),
            Some("bb")
        );
    }

    #[tokio::test]
    async fn an_unreadable_tombstone_directory_cannot_admit_metadata() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes.clone());
        let before = titled("s1", "confirmed", root.path());
        write_elsewhere(root.path(), &before, None);
        store.reconcile_observation(None).await.unwrap();

        let tombstones = root.path().join(".genethub/tombstones");
        fs::write(&tombstones, b"unreadable as a directory").unwrap();
        let external = titled("s1", "awaiting confirmation", root.path());
        write_elsewhere(root.path(), &external, None);
        store.age_catalog();
        assert!(store
            .metadata_page(
                &SessionPageScope::new(Some("w1".into()), true, false),
                None,
                10,
                None
            )
            .await
            .is_err());
        assert_eq!(
            store
                .confirmed_metadata(&before.catalog_ref())
                .unwrap()
                .title,
            before.title
        );
        let cold = Store::new(homes);
        cold.reconcile_observation(None).await.unwrap();
        assert!(cold.confirmed_metadata(&before.catalog_ref()).is_none());

        fs::remove_file(tombstones).unwrap();
        store.age_catalog();
        assert_eq!(title_of(&store, Some("w1"), "s1").await, external.title);
    }

    #[tokio::test]
    async fn a_tombstone_hides_a_session_until_its_writer_releases_the_files() {
        let root = tempfile::tempdir().unwrap();
        let store = || {
            let homes = WorkspaceHomes::default();
            homes.attach("w1", root.path());
            Store::new(homes)
        };
        let writer = store();
        let session = titled("s1", "written", root.path());
        writer.save_meta(&session).unwrap();
        let observer = store();
        let path = root.path().join(".genethub/sessions/s1/meta.json");
        let tombstones = root.path().join(".genethub/tombstones");
        fs::create_dir_all(&tombstones).unwrap();
        fs::write(tombstones.join("s1.json"), b"{}").unwrap();

        let scope = SessionPageScope::new(Some("w1".into()), true, false);
        assert!(observer
            .metadata_page(&scope, None, 10, None)
            .await
            .unwrap()
            .0
            .is_empty());
        assert!(observer.find_meta("s1").await.is_none());
        assert!(
            path.exists(),
            "observation must not remove the other writer's files"
        );

        writer.release_session("w1", "s1").unwrap();
        let observer = store();
        assert!(observer
            .metadata_page(&scope, None, 10, None)
            .await
            .unwrap()
            .0
            .is_empty());
        assert!(
            !path.exists(),
            "a subsequent observation may reap the tombstoned files"
        );
    }

    #[tokio::test]
    async fn directory_window_keeps_reporting_a_registered_nested_homes_error() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join(".genethub/sessions/project-root");
        let homes = WorkspaceHomes::default();
        homes.attach("outer", root.path());
        homes.attach("nested", &nested);
        let store = Store::new(homes.clone());
        for workspace in ["outer", "nested"] {
            let directory = store.session_dir(workspace, "broken").unwrap();
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("meta.json"), b"{missing JSON").unwrap();
        }
        let reported = async || {
            store.observe_catalog().await.unwrap();
            let (_, _, _, errors) = store
                .confirmed_window(
                    None,
                    Vec::new(),
                    Vec::new(),
                    Some(true),
                    20,
                    &Default::default(),
                )
                .await
                .unwrap();
            errors
                .into_iter()
                .filter_map(|error| error.workspace_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(reported().await, ["nested", "outer"]);
        homes.detach("outer");
        assert_eq!(reported().await, ["nested"]);
    }

    fn ids(changes: &ChangePage<CatalogSessionRef, Arc<SessionMeta>>) -> Vec<&str> {
        changes
            .changed
            .iter()
            .map(|meta| meta.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn a_change_cursor_returns_only_what_changed_since_it() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        homes.attach("w2", other.path());
        let store = Store::new(homes);
        for id in ["s_a", "s_b", "s_c"] {
            store.save_meta(&titled(id, id, root.path())).unwrap();
        }
        store
            .save_meta(&SessionMeta {
                title: Some("elsewhere".into()),
                ..meta("s_other", "w2", other.path())
            })
            .unwrap();
        let scope = ["w1"].into();
        let read = SourceRead::test_source("root");

        let first = store.catalog_changes(&read, &scope, None, 2).await.unwrap();
        assert_eq!(first.changed.len(), 2);
        assert!(!first.complete && !first.reset);
        let rest = store
            .catalog_changes(&read, &scope, Some(&first.cursor), 2)
            .await
            .unwrap();
        assert!(rest.complete);
        let mut all: Vec<_> = ids(&first).into_iter().chain(ids(&rest)).collect();
        all.sort_unstable();
        assert_eq!(all, ["s_a", "s_b", "s_c"], "pages cover the scope once");

        let quiet = store
            .catalog_changes(&read, &scope, Some(&rest.cursor), 50)
            .await
            .unwrap();
        assert!(quiet.changed.is_empty() && quiet.removed.is_empty());
        assert_eq!(quiet.cursor, rest.cursor);

        store
            .save_meta(&titled("s_b", "edited", root.path()))
            .unwrap();
        let key = CatalogSessionRef {
            workspace_id: "w1".into(),
            id: "s_c".into(),
        };
        let source = store.metadata_source(key.clone());
        let activity = (store.summary_source.revision(), source.revision());
        let mut directory = store.summary_source.subscribe();
        store.note_activity(key.clone(), &source, true, true);
        assert_eq!(*directory.borrow_and_update(), activity.0 + 1);
        assert_eq!(source.revision(), activity.1 + 1);
        store.note_activity(key.clone(), &source, false, true);
        assert!(!directory.has_changed().unwrap());
        assert_eq!(store.summary_source.revision(), activity.0 + 2);
        assert_eq!(source.revision(), activity.1 + 2);
        store.note_activity(key, &source, false, false);
        assert!(!directory.has_changed().unwrap());
        assert_eq!(store.summary_source.revision(), activity.0 + 3);
        assert_eq!(source.revision(), activity.1 + 2);
        store.delete("w1", "s_a").unwrap();
        let next = store
            .catalog_changes(&read, &scope, Some(&quiet.cursor), 50)
            .await
            .unwrap();
        assert_eq!(ids(&next), ["s_b", "s_c"]);
        assert_eq!(next.changed[0].title.as_deref(), Some("edited"));
        assert_eq!(
            next.removed,
            [genehub_proto::CatalogSessionRef {
                workspace_id: "w1".into(),
                id: "s_a".into(),
            }]
        );

        let unrelated = SourceRead::test_source("other").encode("another-daemon:3");
        let foreign = store
            .catalog_changes(&read, &scope, Some(&unrelated), 50)
            .await
            .unwrap();
        assert!(foreign.reset && foreign.removed.is_empty());
        let mut restarted = ids(&foreign);
        restarted.sort_unstable();
        assert_eq!(restarted, ["s_b", "s_c"]);
        let malformed = read.encode("invalid");
        assert!(store
            .catalog_changes(&read, &scope, Some(&malformed), 50)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn quiet_activity_retries_a_pending_catalog_cut_without_waking_directory() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        store
            .save_meta(&titled("s1", "active", root.path()))
            .unwrap();
        let key = CatalogSessionRef {
            workspace_id: "w1".into(),
            id: "s1".into(),
        };
        let session = store.metadata_source(key.clone());
        let scopes = HashSet::from(["w1"]);
        let read = SourceRead::test_source("root");
        let initial = store
            .catalog_changes(&read, &scopes, None, 10)
            .await
            .unwrap();
        let directory = store.summary_source.subscribe();
        let before = store.summary_source.revision();
        let (revision, after) = store
            .summary_source
            .confirmed_read(|revision| {
                let (store, read, scopes, initial, key, session) =
                    (&store, &read, &scopes, &initial, &key, &session);
                async move {
                    let page = store
                        .catalog_changes(read, scopes, Some(&initial.cursor), 10)
                        .await
                        .unwrap();
                    if revision == before {
                        assert!(page.changed.is_empty());
                        store.note_activity(key.clone(), session, false, false);
                    }
                    page
                }
            })
            .await;
        assert_eq!(revision, before + 1);
        assert_eq!(after.changed[0].id, key.id);
        assert!(!directory.has_changed().unwrap());
    }

    #[tokio::test]
    async fn a_cold_change_is_found_once_it_comes_due() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        write_elsewhere(
            root.path(),
            &titled("s_cold", "aa", root.path()),
            hour_ago(),
        );
        store.reconcile_observation(None).await.unwrap();

        write_elsewhere(
            root.path(),
            &titled("s_cold", "bb", root.path()),
            hour_ago(),
        );
        store.age_catalog();
        store.reconcile_observation(None).await.unwrap();
        assert_eq!(
            title_of(&store, None, "s_cold").await.as_deref(),
            Some("bb")
        );
    }

    #[tokio::test]
    async fn sessions_created_and_deleted_elsewhere_follow_a_scoped_read() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        store
            .save_meta(&titled("s_own", "own", root.path()))
            .unwrap();
        store.reconcile_observation(None).await.unwrap();

        write_elsewhere(root.path(), &titled("s_new", "new", root.path()), None);
        store.forget_validation();
        assert_eq!(
            title_of(&store, Some("w1"), "s_new").await.as_deref(),
            Some("new")
        );

        let tombstones = root.path().join(".genethub").join(TOMBSTONES_DIR);
        std::fs::create_dir_all(&tombstones).unwrap();
        std::fs::write(tombstones.join("s_new.json"), b"{}").unwrap();
        store.forget_validation();
        assert_eq!(title_of(&store, Some("w1"), "s_new").await, None);
        assert_eq!(
            title_of(&store, None, "s_own").await.as_deref(),
            Some("own")
        );
    }

    #[tokio::test]
    async fn a_second_write_within_the_same_timestamp_is_not_missed() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        write_elsewhere(root.path(), &titled("s_racy", "aa", root.path()), None);
        assert_eq!(
            title_of(&store, None, "s_racy").await.as_deref(),
            Some("aa")
        );

        // Same length, rewritten in place, modification time put back.
        let path = root.path().join(".genethub/sessions/s_racy/meta.json");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"aa\"", "\"bb\"");
        std::fs::write(&path, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        store.forget_validation();
        assert_eq!(
            title_of(&store, Some("w1"), "s_racy").await.as_deref(),
            Some("bb")
        );
    }

    #[tokio::test]
    async fn find_meta_uses_the_index_and_still_finds_an_unindexed_session() {
        let root = tempfile::tempdir().unwrap();
        let homes = WorkspaceHomes::default();
        homes.attach("w1", root.path());
        let store = Store::new(homes);
        store
            .save_meta(&titled("s_known", "known", root.path()))
            .unwrap();
        store.reconcile_observation(None).await.unwrap();
        write_elsewhere(root.path(), &titled("s_known", "edited", root.path()), None);
        write_elsewhere(root.path(), &titled("s_late", "late", root.path()), None);
        assert_eq!(
            store
                .find_meta("s_known")
                .await
                .and_then(|m| m.title)
                .as_deref(),
            Some("edited"),
            "an indexed lookup reads the file again"
        );
        assert_eq!(
            store
                .find_meta("s_late")
                .await
                .and_then(|m| m.title)
                .as_deref(),
            Some("late")
        );
        assert!(store.find_meta("s_none").await.is_none());
    }
}

#[cfg(test)]
mod prompt_title_tests {
    use super::prompt_title;

    #[test]
    fn keeps_an_ordinary_first_line() {
        assert_eq!(prompt_title("说的啥？").as_deref(), Some("说的啥？"));
    }

    #[test]
    fn names_a_forward_after_each_source_session() {
        let text = "\
<genehub-chat-history>
Source session: s-1
Source title: 坦克复盘
</genehub-chat-history>

<genehub-chat-history>
Source session: s-2
</genehub-chat-history>

说的啥？";
        assert_eq!(
            prompt_title(text).as_deref(),
            Some("转发自「坦克复盘」、「s-2」")
        );
    }
}
