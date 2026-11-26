//! Session events: the push side of the client protocol.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::timeline::{TimelineItem, ToolCallDetail, ToolImage, ToolStatus};

/// Availability of provider token accounting, independently of its numbers.
/// Partial numbers are a known subtotal, not the complete cost of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum TokenUsageStatus {
    Reported,
    Partial,
    Unavailable,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct Usage {
    /// Absent on older adapters/logs: positive counts are known, while all
    /// zero legacy counts cannot distinguish missing accounting from zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token_usage_status: Option<TokenUsageStatus>,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    #[ts(type = "number")]
    pub cache_write_tokens: u64,
    /// Completed LLM calls in this GeneHub turn. One completion that fires
    /// several tools in parallel is still one round; those tools are not
    /// extra rounds.
    #[serde(default)]
    #[ts(type = "number")]
    pub llm_rounds: u64,
    /// Estimated tokens in tool *results* (chars/4). This is not
    /// `input - cached`: uncached input also contains the prompt, history
    /// and tool schemas, so the two numbers are compared, never equated.
    #[serde(default)]
    #[ts(type = "number")]
    pub tool_output_tokens: u64,
    /// Context compactions that happened during this turn. Counted from the
    /// timeline markers the agent emitted, so it is exact even when the
    /// provider reports no token totals.
    #[serde(default)]
    #[ts(type = "number")]
    pub compaction_count: u64,
    /// Mean time from one LLM round's request to its first token, across the
    /// rounds of this turn. `None` when no adapter timing was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub avg_ttft_ms: Option<u64>,
    /// Mean output tokens per second while the turn was streaming. `None`
    /// when no tokens were observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub avg_output_rate_tps: Option<f64>,
    /// True when `avg_output_rate_tps` was estimated from the visible output
    /// text (chars/4) because the provider reported no output tokens. The
    /// footer prefixes such a rate with `~` so it is never mistaken for a
    /// provider-reported figure.
    #[serde(default)]
    #[ts(type = "boolean")]
    pub output_rate_estimated: bool,
    #[ts(optional)]
    pub cost_usd: Option<f64>,
}

impl Usage {
    pub fn token_status(&self) -> TokenUsageStatus {
        self.token_usage_status.unwrap_or(
            if self.input_tokens > 0
                || self.output_tokens > 0
                || self.cache_read_tokens > 0
                || self.cache_write_tokens > 0
            {
                TokenUsageStatus::Reported
            } else {
                TokenUsageStatus::Unavailable
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum TurnOutcome {
    Completed,
    Failed,
    Canceled,
}

/// Metrics retained with the turn rather than only with the latest event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct TurnStats {
    pub turn_id: String,
    pub outcome: TurnOutcome,
    #[ts(type = "number")]
    pub started_at_ms: i64,
    #[ts(type = "number")]
    pub finished_at_ms: i64,
    #[ts(type = "number")]
    pub duration_ms: u64,
    pub usage: Usage,
    #[ts(type = "number")]
    pub tool_calls: u64,
    /// Exact runtime that produced this turn. Optional for histories written
    /// before in-session Agent switching existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_id: Option<String>,
    /// Opaque Agent checkpoint used only when that Agent supports true forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fork_checkpoint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PermissionRequest {
    pub id: String,
    /// Permissions resume with elevated authority; questions resume with the
    /// selected answer but keep the session's chosen permission mode.
    #[serde(default)]
    pub kind: PermissionRequestKind,
    pub title: String,
    #[ts(optional)]
    pub detail: Option<String>,
    /// The tool call this approval gates, when it gates one.
    #[ts(optional)]
    pub tool_call_id: Option<String>,
    pub options: Vec<PermissionOption>,
    /// Structured questions carried by Agent-native interaction tools. Empty
    /// for the original one-row approval card, so older stored sessions keep
    /// their exact behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub questions: Option<Vec<InteractionQuestion>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum PermissionRequestKind {
    #[default]
    Permission,
    Question,
    PlanApproval,
    /// Daemon-owned configuration; secret is submitted through provider.operation.
    ProviderConfiguration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct InteractionQuestion {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub allow_multiple: bool,
    #[serde(default)]
    pub allow_freeform: bool,
    pub options: Vec<InteractionOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct InteractionOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct InteractionAnswer {
    pub question_id: String,
    #[serde(default)]
    pub selected_option_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub freeform_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    pub kind: PermissionOptionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "outcome", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, export_to = "index.ts", rename_all_fields = "camelCase")]
pub enum PermissionOutcome {
    Selected {
        option_id: String,
    },
    /// Answers to one or more structured questions. Kept separate from
    /// `Selected` so permission decisions cannot accidentally be interpreted
    /// as free-form Agent input.
    Answered {
        answers: Vec<InteractionAnswer>,
    },
    /// Legacy wire outcome retained so older peers can still decode it. The
    /// daemon no longer creates approval timers: stopped interactions persist
    /// until a user responds.
    TimedOut {
        applied_default: String,
    },
    Canceled,
}

/// Streaming increment for an item already on the timeline.
///
/// Deltas are transport-only: they are never written to the session log, which
/// keeps file size proportional to final content rather than to token count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, export_to = "index.ts", rename_all_fields = "camelCase")]
pub enum ItemDelta {
    Text { delta: String },
    ToolStatus {
        status: ToolStatus,
        #[ts(optional)]
        detail: Option<ToolCallDetail>,
        /// Images the tool result carried. Adapters fill this when the result
        /// arrives (which is delta time, not item time); the daemon sheds it
        /// like `TimelineItem::ToolCall.images`.
        #[serde(default)]
        images: Vec<ToolImage>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub struct TurnError {
    pub code: TurnErrorCode,
    /// Already user-facing. §4.4 of `docs/testing.md` requires every failure
    /// mode to surface something actionable rather than a blank screen.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum TurnErrorCode {
    /// No API key, or the configured one was rejected.
    MissingCredentials,
    RateLimited,
    Upstream,
    Timeout,
    /// The agent process died mid-turn.
    AgentCrashed,
    Canceled,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, export_to = "index.ts", rename_all_fields = "camelCase")]
pub enum SessionEvent {
    TurnStarted {
        turn_id: String,
        /// Zero is accepted from adapters; the session boundary replaces it
        /// with its own wall clock before the event reaches a client.
        #[serde(default)]
        #[ts(type = "number")]
        started_at_ms: i64,
    },
    Item { turn_id: String, item: TimelineItem },
    ItemDelta {
        turn_id: String,
        item_id: String,
        delta: ItemDelta,
    },
    /// In-flight totals for the turn still running. Transport-only: the
    /// durable footer is `TurnSummary` / `TurnCompleted`.
    TurnProgress { turn_id: String, usage: Usage },
    TurnCompleted {
        turn_id: String,
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        fork_checkpoint: Option<String>,
    },
    TurnFailed { turn_id: String, error: TurnError },
    TurnCanceled { turn_id: String },
    PermissionRequested { request: PermissionRequest },
    PermissionResolved {
        request_id: String,
        outcome: PermissionOutcome,
    },
    ModelChanged { model_id: String },
    ModeChanged { mode_id: String },
    EffortChanged { effort_id: String },
    FastChanged { fast: bool },
    RuntimeAxisChanged { axis_id: String, value_id: String },
    /// An adapter's proposed title. A successful metadata commit publishes
    /// the confirmed title through the summary view.
    TitleChanged { title: String },
    /// The agent's own history was compacted or the session became read-only.
    SessionStatusChanged { status: SessionStatus },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "index.ts")]
pub enum SessionStatus {
    Idle,
    Running,
    /// The turn has stopped and can be resumed after a person responds.
    Waiting,
    /// History is viewable but the underlying agent cannot resume it.
    ReadOnly,
    Failed,
    Closed,
}
