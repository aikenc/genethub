//! Session lifecycle: create, run and persist.
//!
//! Everything here is agent-agnostic. The manager holds a `dyn AgentSession`
//! and never learns which adapter produced it. Sessions persist across
//! reloads, so a Live update swaps the binary under a running conversation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::dataplane::live::{LiveDelta, LiveFeed, LiveReader, SessionPublication};
use crate::dataplane::object_versions::{object_version, ObjectRows, ObjectView};
use crate::dataplane::sync::{Projection, SessionPageScope, Snapshot, SourceRead};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine as _;
use genehub_proto::{
    Attachment, BlobOverview, BlobPayload, BlobRef, Catalog, CatalogSessionRef, ForkMethod,
    ForkTarget, ForkTransfer, HistoryCoverage, ImportContinuation, InputOrigin, ItemDelta,
    PermissionOptionKind, PermissionOutcome, PermissionRequest, PermissionRequestKind, ProbeState,
    RetrievalCapability, RoundLayer, RoundLayerOutcome, RoundSummary, RoundTrunk,
    SessionAgentTarget, SessionContext, SessionDraft, SessionDraftEdit, SessionDraftRow,
    SessionEvent, SessionImportCandidate, SessionImportListing, SessionImportSource,
    SessionInspection, SessionLineage, SessionMetaPatch, SessionNarrativePage, SessionReadSource,
    SessionRoundPage, SessionRuntimeChange, SessionSnapshot, SessionStatus, SessionSummary,
    TimelineItem, ToolStatus, TrunkLocator, TurnErrorCode, TurnOutcome, TurnStats, Usage,
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Mutex, OnceCell, RwLock};

use super::context_seed::{
    build_context_seed, prompt_with_seed, seed_token_budget, ContextSeedOptions,
};
use super::images;
use super::overview;
use super::rounds::{self, RoundOutcome, RoundRecord, TrunkBuilder, TrunkItem, TrunkSummary};
use super::store::{
    self, agent_title_fits_current, is_catalog_noise_title, normalize_session_title, now_ms,
    prompt_title, title_from, ChatLog, ContextSeed, ContextSeedState, HumanContinuation,
    ImportedSessionMeta, OpenTurnMarker, SessionMeta, Store, SESSION_FORMAT,
};
use crate::adapter::registry::Registry;
use crate::adapter::usage::{self as token_usage};
use crate::adapter::{
    AgentAdapter, AgentSession, PersistHandle, PromptInput, ProviderMap, SessionConfig,
};
use crate::diagnostics::Diagnostics;

#[path = "activity.rs"]
mod activity;
#[path = "inbox.rs"]
mod inbox;
#[path = "managed_update.rs"]
mod managed_update;

const IMPORT_CANDIDATE_TTL_MS: i64 = 10 * 60 * 1000;
/// Upper bound for one `*.batchGet` call. Abuse control, not a security
/// boundary: keeps a single request from turning into an unbounded scan.
const MAX_BATCH_GET: usize = 64;
/// How often a running session's activity reaches the change log, so a
/// change cursor sees a fresh `lastActivityAtMs` without one entry per event.
const ACTIVITY_NOTED_EVERY_MS: i64 = 5_000;
const DIRECTORY_ACTIVITY: &[SessionStatus] = &[
    SessionStatus::Running,
    SessionStatus::Waiting,
    SessionStatus::Failed,
];

/// A session id that matches nothing in memory or on disk. The router maps
/// this typed error to `notFound`; the Display text is user-facing and free
/// to change without touching the wire classification.
#[derive(Debug, thiserror::Error)]
#[error("会话不存在：{0}")]
pub struct SessionMissing(pub String);

/// The user terminated the project this would run in (`workspace.terminate`),
/// or the project it belongs to. The router maps it to `conflict`. The person
/// and the Agent that hit it read the same words: retrying cannot help, and
/// lifting it is the user's call.
#[derive(Debug)]
pub struct ProjectTerminated {
    pub workspace_id: String,
    pub by: String,
}

impl std::fmt::Display for ProjectTerminated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scope = if self.by == self.workspace_id {
            format!("项目 {}", self.by)
        } else {
            format!("项目 {} 所属的项目 {}", self.workspace_id, self.by)
        };
        write!(
            f,
            "{scope} 已被用户终止，平台不会在其中运行 Agent 或定时任务；恢复运行（`genet workspace resume {}`）后才能继续。Agent 只在用户明确要求时恢复，不要重试或绕过。",
            self.by
        )
    }
}

impl std::error::Error for ProjectTerminated {}

/// A snapshot is one RPC body (`MAX_RPC_BODY_BYTES` is 2.9 MiB). Leave room for
/// summary/round metadata and JSON escaping instead of importing a transcript
/// that can be written successfully but never opened.
const IMPORT_VISIBLE_BYTES: usize = 1_800_000;
const IMPORT_VISIBLE_ITEMS: usize = 4_000;

#[derive(Debug, Clone)]
struct CachedImportCandidate {
    workspace_id: String,
    cwd: PathBuf,
    agent_id: String,
    source_id: String,
    source_key: String,
    title: String,
    expires_at_ms: i64,
}

/// LLM request round counter for one round. `turn` is the current adapter
/// turn's high-water mark — the adapter counts from zero every turn — and
/// `round_base` folds in every earlier turn of the round, so the value handed
/// to the trunk builder stays cumulative across permission resumes.
///
/// Turn boundaries are explicit: a progress event whose `turn_id` differs
/// from the current one opens a new turn and folds the previous mark into the
/// base. A progress event from an already-finished turn (a late frame still
/// sitting in the channel) is ignored, so it cannot double-fold the base.
#[derive(Default)]
struct LlmRounds {
    round_base: u32,
    turn: u32,
    turn_id: Option<String>,
    finished_turns: Vec<String>,
}

impl LlmRounds {
    /// Records the current turn's merged counter.
    fn observe(&mut self, turn_id: &str, turn_rounds: u32) {
        if self.turn_id.as_deref() == Some(turn_id) {
            self.turn = turn_rounds;
            return;
        }
        if self.finished_turns.iter().any(|id| id == turn_id) {
            return;
        }
        if let Some(previous) = self.turn_id.take() {
            self.round_base = self.round_base.saturating_add(self.turn);
            self.finished_turns.push(previous);
        }
        self.turn = turn_rounds;
        self.turn_id = Some(turn_id.to_string());
    }

    fn cumulative(&self) -> u32 {
        self.round_base.saturating_add(self.turn)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Mutable execution checkpoints stage edits without replacing the last
/// installed metadata, even after its directory row is removed.
struct LiveMeta {
    installed: Arc<SessionMeta>,
    staged: Option<Arc<SessionMeta>>,
}

impl std::ops::Deref for LiveMeta {
    type Target = SessionMeta;
    fn deref(&self) -> &SessionMeta {
        self.staged.as_deref().unwrap_or(&self.installed)
    }
}

impl std::ops::DerefMut for LiveMeta {
    fn deref_mut(&mut self) -> &mut SessionMeta {
        Arc::make_mut(self.staged.get_or_insert_with(|| self.installed.clone()))
    }
}

impl LiveMeta {
    fn confirmed(&self, store: &Store) -> Arc<SessionMeta> {
        store
            .confirmed_metadata(&self.installed.catalog_ref())
            .unwrap_or_else(|| self.installed.clone())
    }

    /// Preserve live execution fields while preparing an edit to durable user facts.
    fn editing(&self, published: &Arc<SessionMeta>) -> SessionMeta {
        let candidate = self.staged.as_ref().unwrap_or(&self.installed);
        let mut next = (**candidate).clone();
        if !Arc::ptr_eq(published, candidate) {
            next.title.clone_from(&published.title);
            next.title_locked = published.title_locked;
            next.archived = published.archived;
            next.labels.clone_from(&published.labels);
            next.description.clone_from(&published.description);
            next.drafts.clone_from(&published.drafts);
        }
        next
    }
}

struct ExecutionFacts {
    status: SessionStatus,
    pending: Vec<PermissionRequest>,
}

impl ExecutionFacts {
    fn present_permission(&mut self, request: PermissionRequest) {
        self.pending = vec![request];
        self.status = SessionStatus::Waiting;
    }
}

struct Live {
    projection: Projection,
    round_records_source: Projection,
    /// A fork's captured ancestor rounds are immutable for its lifetime. Keep
    /// their memoization key independent from ordinary metadata changes.
    inherited_rounds_source: Projection,
    /// The sole execution claim. Round identity is archival and may span many
    /// of these claims. This lock never covers a call into an agent.
    execution: Mutex<Option<Execution>>,
    next_execution: AtomicU64,
    inbox_lock: Mutex<()>,
    delivery_dispatching: AtomicBool,
    closing: AtomicBool,
    retirement: Mutex<()>,
    cleanup: crate::adapter::SessionTasks,
    /// Where this session's own directory is. Held here so the trunk writer
    /// can run from inside the event pump, which is the only place that knows
    /// when a trunk closed.
    store: Store,
    meta: Mutex<LiveMeta>,
    execution_facts: Mutex<ExecutionFacts>,
    /// The session narrative, plus the work items of the trunk currently being
    /// built. Bounded on both counts: narrative grows with what was said, and
    /// a trunk rolls over at a semantic batch boundary after its tool-call
    /// threshold. Work items are dropped as soon
    /// as their trunk is written, which is what keeps a round that runs for a
    /// day from keeping a day of tool output resident
    /// (`docs/session-storage.md` §4).
    items: ObjectView<String, u64, Arc<TimelineItem>>,
    /// Confirmed round records and pending writes share one ledger.
    rounds: Mutex<RoundLedger>,
    /// When this session last published anything.
    ///
    /// Reported to clients while a turn is running, and only then, so that a
    /// person waiting can see how long it has been quiet. Nothing in the daemon
    /// reads it: silence is not evidence of death, and the only party who can
    /// tell a long thought from a wedged process is the one who asked.
    last_activity_ms: AtomicI64,
    /// When activity was last reported to the change log.
    activity_noted_ms: AtomicI64,
    events: LiveFeed<LiveDelta>,
    /// Shared rather than owned so a caller can take a handle to the agent and
    /// let go of the lock before awaiting it. Everything that reaches an agent
    /// crosses a process boundary, and holding this across one of those awaits
    /// is what turns "the agent stopped answering" into "the session stopped
    /// answering": stop, close, and every read of the session queue behind it.
    agent: Mutex<Option<Arc<dyn AgentSession>>>,
    /// Built-in Skills already pointed at in this process (proposal §6.4).
    reminded_skills: Mutex<HashSet<String>>,
    /// Serializes presentation, Human decisions and continuation dispatch.
    interaction_lock: Mutex<()>,
    /// Execution guard only. The decision and delivery obligation live in meta.
    continuation_dispatched: std::sync::atomic::AtomicBool,
    /// Derived from the existing durable update continuation, not from having
    /// opened history. Ordinary cached sessions never poll missing records.
    update_waiting: AtomicBool,
    /// Item ids settled during the current turn, flushed to disk when it ends.
    turn_items: Mutex<Vec<String>>,
    /// When the turn in progress last had its narrative written out, which
    /// paces that write rather than doing it per streamed token.
    open_turn_written_ms: AtomicI64,
    open_trunk_written_ms: AtomicI64,
    open_turn_dirty: AtomicBool,
    open_trunk: Mutex<OpenTrunk>,
    /// LLM request round counter feeding trunk pagination, mirrored from the
    /// pump's `TurnProgress` merge. The adapter's counter is cumulative within
    /// one turn only, but a round spans several turns (permission resumes,
    /// client-declared continuations), so each finished turn's high-water mark
    /// is folded into a round base the moment the counter is seen resetting.
    llm_rounds: Mutex<LlmRounds>,
    pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pump_stop: tokio::sync::watch::Sender<bool>,
    /// Daemon-owned round bookkeeping — one user request, possibly several
    /// adapter turns (`docs/agent-analysis-substrate-proposal.md` §3.2).
    /// `None` before the first `session.send` on this session. Kept around
    /// (not cleared) once a round settles, so the last one stays inspectable
    /// in memory until the next round replaces it; the durable copy lives in
    /// the round ledger (`session/rounds.rs`, §8 step 2).
    active_round: Mutex<Option<ActiveRound>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionPhase {
    Starting,
    Running,
    Stopping,
    Saving,
    CleanupFailed,
}

#[derive(Clone)]
struct Execution {
    id: u64,
    phase: ExecutionPhase,
    consultation: bool,
    input_ids: Vec<String>,
    human_request_id: Option<String>,
    turn_id: Option<String>,
    turn_observation: TrackedTurn,
    cancel: tokio::sync::watch::Sender<bool>,
    ready: tokio::sync::watch::Sender<bool>,
    terminal: tokio::sync::watch::Sender<bool>,
    pending_finish: Option<(SessionEvent, bool)>,
}

impl Execution {
    fn new(id: u64) -> Self {
        Self {
            id,
            phase: ExecutionPhase::Starting,
            consultation: false,
            input_ids: Vec::new(),
            human_request_id: None,
            turn_id: None,
            turn_observation: TrackedTurn::default(),
            cancel: tokio::sync::watch::channel(false).0,
            ready: tokio::sync::watch::channel(false).0,
            terminal: tokio::sync::watch::channel(false).0,
            pending_finish: None,
        }
    }
}

/// A transport may drop a request future while initialize/send is pending.
/// The execution still owns the cleanup, regardless of the caller's lifetime.
struct Handover {
    live: Arc<Live>,
    id: u64,
    cancel: tokio::sync::watch::Receiver<bool>,
    complete: bool,
}

impl Handover {
    async fn run<T>(
        mut self,
        action: impl Future<Output = Result<T>>,
        stopped: &str,
        expired: impl FnOnce() -> String,
    ) -> Result<T> {
        let result = tokio::select! {
            biased;
            _ = self.cancel.wait_for(|canceled| *canceled) => Err(anyhow!("{stopped}")),
            result = tokio::time::timeout(HANDOVER_BUDGET, action) =>
                result.unwrap_or_else(|_| Err(anyhow!(expired()))),
        };
        if let Err(error) = &result {
            retire_execution(&self.live, self.id, Some(error.to_string()), false).await?;
        }
        self.complete = true;
        result
    }
}

impl Drop for Handover {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        let live = self.live.clone();
        let id = self.id;
        self.live.cleanup.spawn(async move {
            if let Err(error) = retire_execution(
                &live,
                id,
                Some("handover was abandoned; delivery may be unknown".into()),
                false,
            )
            .await
            {
                tracing::error!(id, %error, "could not retire abandoned handover");
            }
        });
    }
}

/// One user request's lifecycle, possibly spanning several adapter turns.
///
/// `round_id` is minted by the daemon before the first adapter turn starts
/// and never changes across an auto-stitched interruption (approval,
/// guidance) or an explicitly continued one (`continuesRound`). Adapter turn
/// ids are upstream labels only — see §3.2's "今天的 turn 不等于 round".
///
/// Deliberately narrower than the proposal's full shape: `contended` and
/// `workspaceStart` need the workspace-observation step (§8 step 5) to mean
/// anything, and adding fields nobody populates yet would be exactly the
/// "看起来完整却是假的" mistake the proposal itself warns against (rule D).
/// Who is ending a round, and therefore whether the turn id has to match.
#[derive(Clone, Copy, Debug)]
enum Settling<'a> {
    /// A terminal event from the agent. It must name the turn still running.
    Turn(&'a str),
    /// The kernel ending the round from its own side — an escalation past a
    /// deaf agent, a channel that closed, an approval the user declined. There
    /// is no turn id to match against because no turn reported anything.
    Kernel,
}

#[derive(Debug, Clone)]
struct ActiveRound {
    record: RoundRecord,
    /// The current and completed Human waits are tracked while the round runs.
    blocked_since_ms: Option<i64>,
    blocked_intervals: Vec<(i64, i64)>,
    /// This round's still-open trunk — a bounded slice of its tool-call-
    /// and-thinking stream (`docs/agent-analysis-substrate-proposal.md`
    /// §3.2 direction three, §8 step 3). Exists because a round can run
    /// long enough that "every item carries an overview" alone re-blows the
    /// byte budget the round layer itself exists to avoid.
    current_trunk: TrunkBuilder,
    /// The LLM round delta attributed to each recorded item, so the open
    /// trunk's rebuild reports the same rounds the builder counted while
    /// streaming. Deltas are absolute: a rebuild needs no base counter.
    round_deltas: HashMap<String, u32>,
    /// The cumulative round counter as of the last recorded trunk item — the
    /// next item's delta is measured from here.
    last_attributed_rounds: u32,
}

/// A confirmed round with its physical owner. Only selected rounds open trunks.
#[derive(Debug, Clone)]
struct RoundView {
    owner: Arc<CatalogSessionRef>,
    inherited: bool,
    ord: u32,
    summary: RoundSummary,
}

impl RoundView {
    fn from_record(record: &RoundRecord, owner: &Arc<CatalogSessionRef>, inherited: bool) -> Self {
        Self {
            owner: owner.clone(),
            inherited,
            ord: record.ord,
            summary: RoundSummary {
                round_id: record.round_id.clone(),
                user_item_id: record.user_item_id.clone(),
                started_at_ms: record.started_at_ms,
                ended_at_ms: record.ended_at_ms,
                // Only an active in-memory round can confirm an unfinished record.
                outcome: match record.outcome {
                    Some(RoundOutcome::Completed) => RoundLayerOutcome::Completed,
                    Some(RoundOutcome::Canceled) => RoundLayerOutcome::Canceled,
                    Some(RoundOutcome::Superseded) => RoundLayerOutcome::Superseded,
                    _ => RoundLayerOutcome::Failed,
                },
                trunk_count: record.trunk_count,
            },
        }
    }

    fn load_index(&self, store: &Store) -> Result<Vec<TrunkSummary>> {
        store.load_trunk_index(&self.owner.workspace_id, &self.owner.id, self.ord)
    }

    fn load_trunk(&self, store: &Store, summary: &TrunkSummary) -> Result<RoundTrunk> {
        store.load_trunk(&self.owner.workspace_id, &self.owner.id, self.ord, summary)
    }
}

#[derive(Default)]
struct RoundLedger {
    pending: BTreeMap<(u32, String), RoundRecord>,
}

impl RoundLedger {
    fn next_ordinal(&self, confirmed: Option<u32>) -> Result<u32> {
        let pending = self.pending.last_key_value().map(|((ord, _), _)| *ord);
        match confirmed.max(pending) {
            Some(last) => last.checked_add(1).context("session round limit reached"),
            None => Ok(0),
        }
    }

    fn stage(&mut self, record: RoundRecord) {
        // Starting a round assigns its ordinal once. Retry and settlement
        // replace the same pending record without changing its position.
        self.pending
            .insert((record.ord, record.round_id.clone()), record);
    }

    fn flush(&mut self, live: &Live, owner: &genehub_proto::CatalogSessionRef) -> Result<()> {
        live.store.append_history_confirmed(
            Some(&live.round_records_source),
            &owner.workspace_id,
            &owner.id,
            self.pending
                .values()
                .map(|round| store::ChatRow::Round { round }),
            || {},
        )?;
        self.pending.clear();
        Ok(())
    }
}

/// The open trunk's ordered items and the addresses and search hints they own.
#[derive(Default)]
struct OpenTrunk {
    items: Vec<String>,
    refs: HashMap<String, BlobRef>,
    hints: HashMap<String, rounds::BlobSearchHint>,
}

fn timeline_rows(items: Vec<TimelineItem>) -> Vec<(String, Arc<TimelineItem>)> {
    items
        .into_iter()
        .map(|item| (item.id().to_owned(), Arc::new(item)))
        .collect()
}

type TimelineRows = ObjectRows<String, u64, Arc<TimelineItem>>;

fn narrative_window(
    items: &TimelineRows,
    before: Option<u64>,
) -> impl DoubleEndedIterator<Item = &Arc<TimelineItem>> {
    items
        .window(before)
        .filter(|item| !store::is_work_item(item))
}

/// Reserve a due checkpoint only after the caller has prepared work to save.
fn checkpoint_slot(clock: &AtomicI64, interval_ms: i64) -> Option<impl FnOnce() -> bool + '_> {
    let now = now_ms();
    let last = clock.load(Ordering::SeqCst);
    (now.saturating_sub(last) >= interval_ms).then_some(move || {
        clock
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoryQuery {
    session_id: String,
    through_round_id: Option<String>,
    layer: HistoryLayer,
    cursor: Option<String>,
    limit: Option<u32>,
    item_id: Option<String>,
    token_budget: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum HistoryLayer {
    Inspect,
    Narrative,
    Rounds,
    Context,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum HistoryRead {
    Snapshot(Box<SessionSnapshot>),
    Inspection(SessionInspection),
    Narrative(SessionNarrativePage),
    Rounds(SessionRoundPage),
    Context(SessionContext),
}

#[derive(Clone)]
struct ForkCut {
    meta: Arc<SessionMeta>,
    busy: bool,
    round_id: Option<String>,
    items: Vec<TimelineItem>,
    checkpoint: Option<String>,
}

struct SessionReadView {
    items: Vec<Arc<TimelineItem>>,
    rounds: Vec<RoundSummary>,
    coverage: HistoryCoverage,
    summary: SessionSummary,
    source: OnceCell<SessionReadSource>,
}

impl SessionReadView {
    async fn source(&self) -> Result<SessionReadSource> {
        self.source
            .get_or_try_init(|| async {
                let mut hasher = Sha256::new();
                let narrative: Vec<_> = self.items.iter().map(Arc::as_ref).collect();
                serde_json::to_writer(&mut hasher, &(&narrative, &self.rounds))?;
                Ok(SessionReadSource {
                    session_id: self.summary.id.clone(),
                    through_round_id: self.rounds.last().map(|round| round.round_id.clone()),
                    digest: format!("sha256:{:x}", hasher.finalize()),
                    untrusted: true,
                })
            })
            .await
            .cloned()
    }
}

impl ActiveRound {
    fn new(record: RoundRecord, blocked_since_ms: Option<i64>) -> Self {
        Self {
            record,
            blocked_since_ms,
            blocked_intervals: Vec::new(),
            current_trunk: TrunkBuilder::default(),
            round_deltas: HashMap::new(),
            last_attributed_rounds: 0,
        }
    }

    fn include_turn(&mut self, turn_id: &str) {
        if !self.record.adapter_turn_ids.iter().any(|id| id == turn_id) {
            self.record.adapter_turn_ids.push(turn_id.to_owned());
        }
    }

    fn resume_clock(&mut self) {
        if let Some(since) = self.blocked_since_ms.take() {
            let now = now_ms();
            self.record.blocked_ms += (now - since).max(0);
            self.blocked_intervals.push((since, now));
        }
    }

    /// Assigns the newly observed LLM rounds to the item that opened them.
    fn record_trunk_item(
        &mut self,
        item: &TimelineItem,
        cumulative_rounds: u32,
    ) -> Option<rounds::ClosedTrunk> {
        let kind = TrunkItem::from_item(item)?;
        // The rounds this item answers for are the counter's movement since
        // the previous recorded item; adapters emit progress before the item
        // that opens a round, so that item carries the round.
        let delta = cumulative_rounds.saturating_sub(self.last_attributed_rounds);
        self.last_attributed_rounds = cumulative_rounds;
        self.round_deltas.insert(item.id().to_string(), delta);
        self.current_trunk
            .push(item.id(), kind, rounds::item_timing(item), delta)
    }
}

/// Opens the file `asset.preview` already resolved.
///
/// The workbench path is `<root handle>/<relative>`. Looking that string up
/// under the primary folder reports the file missing even though preview
/// itself succeeded. A resolver failure falls back to the plain relative
/// path used by single-folder tests.
async fn open_annotation_source(
    workspaces: Option<&crate::workspace::Workspaces>,
    workspace_id: &str,
    fallback_root: &std::path::Path,
    virtual_path: &str,
) -> std::result::Result<crate::files::PreviewFile, crate::files::PreviewFailure> {
    if let Some(workspaces) = workspaces {
        if let Ok(resolved) = workspaces.resolve(workspace_id, virtual_path).await {
            let relative = resolved.relative.to_string_lossy().replace('\\', "/");
            if relative.is_empty() {
                return Err(crate::files::PreviewFailure::Unsupported);
            }
            return crate::files::preview(&resolved.root, &relative).await;
        }
    }
    crate::files::preview(fallback_root, virtual_path).await
}

#[derive(Default)]
pub(crate) struct CreationContext<'a> {
    pub(crate) receipt: Option<(&'a str, &'a serde_json::Value)>,
    pub(crate) started_by_session: bool,
}

pub struct SessionManager {
    store: Store,
    registry: Arc<Registry>,
    diagnostics: Arc<Diagnostics>,
    sessions: RwLock<HashMap<String, Arc<Live>>>,
    creation_gate: Mutex<()>,
    /// What each session's agent has left running. Owned here because that is
    /// where the ownership is: a stray process belongs to the conversation
    /// whose agent started it, and there is no such thing as one without a
    /// session to answer for it (`crate::processes`).
    processes: Arc<crate::processes::Processes>,
    import_candidates: Mutex<HashMap<String, CachedImportCandidate>>,
    /// Daemon data-dir Skills root. Absent in unit tests that only need
    /// artifact-link guidance.
    skills_dir: Option<PathBuf>,
    /// Exact channel front door supplied by the launcher. This is a runtime
    /// binding, never inferred from a product or channel name.
    front_door_cli: Option<PathBuf>,
    /// Ephemeral daemon secret for session-bound controller proofs. Reopened
    /// Agent processes receive a fresh proof, so it never becomes project
    /// source or durable user data.
    controller_secret: String,
    /// The workspace registry's config, read for project ancestry; the
    /// termination itself is the project's own marker. Unset in unit tests.
    workspace_config: std::sync::OnceLock<Arc<tokio::sync::RwLock<crate::config::Config>>>,
}

fn require_openable(meta: &SessionMeta) -> Result<()> {
    ensure!(
        meta.openable(),
        "session {} was written in format {} by a newer version of GeneHub; \
         this one reads up to format {SESSION_FORMAT}",
        meta.id,
        meta.format
    );
    Ok(())
}

fn summary_is_active(s: &SessionSummary) -> bool {
    matches!(
        s.status,
        SessionStatus::Running | SessionStatus::Waiting | SessionStatus::Failed
    ) || s.interaction_summary.as_ref().is_some_and(|i| i.count > 0)
        || s.coordination
            .as_ref()
            .is_some_and(|c| c.active || c.pending > 0 || c.ready > 0 || c.unknown > 0 || c.stale)
}
fn lean_summary(summary: &mut SessionSummary) {
    summary.lineage = None;
    if let Some(preview) = summary
        .message_preview
        .as_mut()
        .filter(|preview| preview.text.chars().count() > 200)
    {
        preview.text = preview.text.chars().take(200).collect::<String>() + "…";
    }
}

pub(crate) fn summary_version(summary: &SessionSummary) -> Result<(bool, String)> {
    let active = summary_is_active(summary);
    let mut stable = summary.clone();
    stable.last_activity_at_ms = None;
    lean_summary(&mut stable);
    Ok((
        active,
        format!("{}:{}", object_version(&stable)?, u8::from(active)),
    ))
}
fn summary_row(summary: SessionSummary) -> Result<genehub_proto::CatalogSessionRow> {
    let (active, version) = summary_version(&summary)?;
    Ok(genehub_proto::CatalogSessionRow {
        summary,
        active,
        version,
    })
}
impl SessionManager {
    pub fn new(store: Store, registry: Arc<Registry>) -> Self {
        Self::new_with_diagnostics(store, registry, Arc::new(Diagnostics::new()))
    }

    pub fn new_with_diagnostics(
        store: Store,
        registry: Arc<Registry>,
        diagnostics: Arc<Diagnostics>,
    ) -> Self {
        SessionManager {
            store,
            registry,
            diagnostics,
            sessions: RwLock::new(HashMap::new()),
            creation_gate: Mutex::new(()),
            processes: crate::processes::Processes::new(),
            import_candidates: Mutex::new(HashMap::new()),
            skills_dir: None,
            front_door_cli: None,
            controller_secret: uuid::Uuid::new_v4().simple().to_string(),
            workspace_config: Default::default(),
        }
    }

    pub fn with_builtin_skills(
        mut self,
        dir: impl Into<PathBuf>,
        front_door_cli: Option<PathBuf>,
    ) -> Self {
        self.skills_dir = Some(dir.into());
        self.front_door_cli = front_door_cli;
        self
    }

    /// A handle for the parts of the daemon that answer questions about
    /// processes without going through a session.
    pub fn processes(&self) -> Arc<crate::processes::Processes> {
        self.processes.clone()
    }

    /// A committed creation is a read even if its former execution route was
    /// disabled. Do not claim a writer lock or reapply the creation.
    pub(crate) async fn creation_receipt(
        &self,
        workspace_id: &str,
        operation: &str,
        parameters: &serde_json::Value,
    ) -> Result<Option<SessionSummary>> {
        let meta = self
            .store
            .committed_creation(workspace_id, operation, parameters)?;
        match meta {
            Some(meta) => Ok(Some(self.project_meta(&meta, false).await)),
            None => Ok(None),
        }
    }

    pub(crate) async fn create_durable(
        &self,
        workspace_id: &str,
        cwd: PathBuf,
        target: SessionAgentTarget,
        title: Option<String>,
        routing: Option<(Vec<String>, Vec<String>)>,
        context: CreationContext<'_>,
    ) -> Result<SessionSummary> {
        // Fail before creating anything if the agent is not real.
        self.registry.require(&target.agent_id)?;

        let _creation = if context.receipt.is_some() {
            Some(self.creation_gate.lock().await)
        } else {
            None
        };
        let id = if let Some((operation, parameters)) = context.receipt {
            let (id, existing) =
                self.store
                    .reserve_creation(workspace_id, operation, parameters)?;
            if let Some(meta) = existing {
                return Ok(self.project_meta(&meta, false).await);
            }
            id
        } else {
            format!("s_{}", uuid::Uuid::new_v4().simple())
        };
        let (tag_routing, routing_tags, media_tags) = match routing {
            Some((tags, media)) => (true, tags, media),
            None => (false, Vec::new(), Vec::new()),
        };
        let now = now_ms();
        let meta = SessionMeta {
            tag_routing,
            routing_tags,
            media_tags,
            labels: if context.started_by_session {
                vec![store::SESSION_STARTED_LABEL.into()]
            } else {
                Vec::new()
            },
            title,
            ..SessionMeta::initial(id, workspace_id.to_string(), target, cwd, now)
        };
        let cwd = meta.cwd.to_string_lossy().into_owned();
        let summary =
            self.commit_new_session(&mut *self.sessions.write().await, meta, Vec::new())?;
        let host = crate::guest_paths::host_form(&cwd);
        // Windows callers sometimes need both spellings to diagnose adapter paths.
        tracing::info!(
            session = %summary.id, agent = %summary.agent_id, cwd = %cwd,
            cwd_host = (cwd.as_str() != &*host).then_some(&*host), "session created"
        );
        Ok(summary)
    }

    /// Authenticates a local Agent CLI as exactly one durable Session. The
    /// proof becomes invalid when the Session no longer exists or is unreadable.
    pub async fn authenticate_controller(&self, session_id: &str, token: &str) -> bool {
        let Ok(presented) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token) else {
            return false;
        };
        if self
            .controller_mac(session_id)
            .verify_slice(&presented)
            .is_err()
        {
            return false;
        }
        matches!(self.live(session_id).await, Ok(live) if !live.meta.lock().await.history_only)
    }

    fn controller_token(&self, session_id: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(self.controller_mac(session_id).finalize().into_bytes())
    }

    fn controller_mac(&self, session_id: &str) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.controller_secret.as_bytes())
            .expect("HMAC accepts every secret length");
        mac.update(b"genehub.session-controller.v1\0");
        mac.update(session_id.as_bytes());
        mac
    }

    pub(crate) async fn fork_source_location(&self, session_id: &str) -> Result<(String, PathBuf)> {
        let live = self.live(session_id).await?;
        let meta = live.meta.lock().await;
        Ok((meta.workspace_id.clone(), meta.cwd.clone()))
    }

    pub async fn fork(
        &self,
        session_id: &str,
        turn_id: &str,
        target: Option<ForkTarget>,
        providers: &ProviderMap,
    ) -> Result<SessionSummary> {
        self.fork_with_routing(session_id, turn_id, target, providers, None)
            .await
    }

    pub(crate) async fn fork_with_routing(
        &self,
        session_id: &str,
        turn_id: &str,
        target: Option<ForkTarget>,
        providers: &ProviderMap,
        routing: Option<(Vec<String>, Vec<String>)>,
    ) -> Result<SessionSummary> {
        let source = self.live(session_id).await?;
        let ForkCut {
            meta: source_meta,
            busy,
            round_id: source_round_id,
            items,
            checkpoint,
        } = source
            .read_history(None, || source.fork_cut(turn_id))
            .await?;
        let source_adapter = self.registry.require(&source_meta.agent_id)?;
        let explicit_target = target.is_some() || source_meta.history_only;
        let ForkTarget {
            runtime: mut target,
            workspace_id,
        } = target.unwrap_or_else(|| ForkTarget {
            workspace_id: None,
            runtime: source_meta.agent_target(),
        });
        let same_agent = target.agent_id == source_meta.agent_id;
        // A live turn still has usable history, but the agent is mid-prompt.
        // Reconstruct from the selected boundary instead of asking it to fork.
        let native_candidate = !source_meta.history_only
            && !busy
            && same_agent
            && source_adapter.capabilities().fork
            && checkpoint.is_some();
        let native = if native_candidate {
            match self
                .store
                .claim_session(&source_meta.workspace_id, &source_meta.id)
            {
                Ok(()) => true,
                Err(error)
                    if error
                        .downcast_ref::<super::store::SessionWriteContended>()
                        .is_some() =>
                {
                    tracing::info!(
                        event = "fork_fallback_reconstructed",
                        workspace = %source_meta.workspace_id,
                        session = %source_meta.id,
                        turn = %turn_id,
                        "native fork was unavailable because another daemon owns the source session"
                    );
                    false
                }
                Err(error) => return Err(error),
            }
        } else {
            false
        };
        if !explicit_target && !source_adapter.capabilities().fork {
            anyhow::bail!(
                "the {} agent does not support forking",
                source_meta.agent_id
            );
        }
        if !explicit_target && checkpoint.is_none() {
            anyhow::bail!("that turn has no Agent fork checkpoint");
        }

        let target_adapter = self.registry.require(&target.agent_id)?;
        if !native {
            require_available_agent(target_adapter.as_ref(), &target.agent_id).await?;
        }

        if same_agent {
            target.model_id = target.model_id.or_else(|| source_meta.model_id.clone());
            target.mode_id = target.mode_id.or_else(|| source_meta.mode_id.clone());
            target.effort_id = target.effort_id.or_else(|| source_meta.effort_id.clone());
        }
        target.fast = target.fast.or(source_meta.fast);

        let (persist, method, context_seed, context) = if native {
            self.ensure_started(&source, providers).await?;
            let checkpoint = checkpoint.expect("native was selected only with a checkpoint");
            let persist = source
                .agent
                .lock()
                .await
                .as_ref()
                .ok_or_else(|| anyhow!("the source session has no running agent"))?
                .fork(&checkpoint)
                .await?;
            (Some(persist), ForkMethod::NativeCheckpoint, None, None)
        } else {
            let catalog = target_adapter.catalog(providers).await;
            let window = seed_window(
                &catalog,
                [target.model_id.as_deref(), catalog.default_model.as_deref()],
            );
            let built = build_context_seed(
                session_id,
                turn_id,
                source_round_id.as_deref(),
                &source_meta.agent_id,
                &items,
                seed_token_budget(window),
                coverage_for_meta(&source_meta, items.len()).into(),
            );
            (
                None,
                ForkMethod::ReconstructedContext,
                Some(built.seed),
                Some(built.stats),
            )
        };

        let now = now_ms();
        let title = source_meta
            .title
            .as_deref()
            .and_then(|title| title_from(&format!("{title} · 分支")));
        let (tag_routing, routing_tags, media_tags) = match routing {
            Some((routing_tags, media_tags)) => (true, routing_tags, media_tags),
            None if explicit_target => (false, Vec::new(), source_meta.media_tags.clone()),
            None => (
                source_meta.tag_routing,
                source_meta.routing_tags.clone(),
                source_meta.media_tags.clone(),
            ),
        };
        let meta = SessionMeta {
            tag_routing,
            routing_tags,
            media_tags,
            title,
            title_locked: source_meta.title_locked,
            persist,
            lineage: Some(SessionLineage {
                source_session_id: session_id.to_string(),
                source_turn_id: turn_id.to_string(),
                source_agent_id: source_meta.agent_id.clone(),
                method,
                context,
            }),
            ..SessionMeta::initial(
                format!("s_{}", uuid::Uuid::new_v4().simple()),
                workspace_id.unwrap_or_else(|| source_meta.workspace_id.clone()),
                target,
                source_meta.cwd.clone(),
                now,
            )
        };
        self.commit_restored_session(meta, items, context_seed.as_ref(), &[])
            .await
    }

    pub async fn fork_export(&self, session_id: &str, turn_id: &str) -> Result<ForkTransfer> {
        let source = self.live(session_id).await?;
        let (
            ForkCut {
                meta,
                round_id,
                items,
                ..
            },
            refs,
        ) = source
            .read_history(None, || async {
                let cut = source.fork_cut(turn_id).await?;
                Ok::<_, anyhow::Error>((cut, source.open_trunk.lock().await.refs.clone()))
            })
            .await?;
        let through_boundary = items.len();
        let portable = items.into_iter().map(portable_fork_item).collect();
        let (selected, omitted, altered) = bound_imported_items(portable);
        let mut coverage = coverage_for_meta(&meta, through_boundary);
        let prior_omitted = coverage.omitted_item_count;
        coverage.retained_item_count =
            u64::try_from(through_boundary.saturating_sub(omitted)).unwrap_or(u64::MAX);
        coverage.omitted_item_count =
            prior_omitted.saturating_add(u64::try_from(omitted).unwrap_or(u64::MAX));
        coverage.source_item_count = Some(
            coverage
                .retained_item_count
                .saturating_add(coverage.omitted_item_count),
        );
        if omitted > 0 || altered > 0 {
            coverage.reason =
                Some("the portable fork retained a bounded recent visible-history window".into());
        }
        // Thumbnails and blob references cross; payloads never do. A produced
        // image's original stays in the source session's blob layer and is
        // drilled into through its ref while the source remains reachable.
        let mut blob_appendix: Vec<BlobOverview> =
            selected.iter().flat_map(rounds::blob_overviews).collect();
        for row in &mut blob_appendix {
            row.blob = refs.get(&row.item_id).cloned();
        }
        Ok(ForkTransfer {
            source_session_id: session_id.to_string(),
            source_turn_id: turn_id.to_string(),
            source_agent_id: meta.agent_id.clone(),
            source_round_id: round_id,
            title: meta.title.clone(),
            coverage,
            items: selected,
            blob_appendix,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fork_import_with_routing(
        &self,
        workspace_id: &str,
        cwd: PathBuf,
        mut transfer: ForkTransfer,
        target: ForkTarget,
        providers: &ProviderMap,
        source_accessible: bool,
        routing: Option<(Vec<String>, Vec<String>)>,
    ) -> Result<SessionSummary> {
        let blob_appendix = std::mem::take(&mut transfer.blob_appendix);
        if target.workspace_id.as_deref() != Some(workspace_id) {
            anyhow::bail!("the fork target workspace does not match the validated workspace");
        }
        let mut target = target.runtime;
        if !matches!(
            transfer.items.last(),
            Some(TimelineItem::TurnSummary { stats, .. })
                if stats.turn_id == transfer.source_turn_id
        ) {
            anyhow::bail!("the portable fork does not end at its declared completed turn");
        }
        let raw_count = transfer.items.len();
        let portable = transfer.items.into_iter().map(portable_fork_item).collect();
        let (items, omitted, altered) = bound_imported_items(portable);
        let mut coverage = transfer.coverage;
        if omitted > 0 || altered > 0 {
            coverage.retained_item_count = coverage
                .retained_item_count
                .min(u64::try_from(raw_count.saturating_sub(omitted)).unwrap_or(u64::MAX));
            coverage.omitted_item_count = coverage
                .omitted_item_count
                .saturating_add(u64::try_from(omitted).unwrap_or(u64::MAX));
            coverage.source_item_count = Some(
                coverage.source_item_count.unwrap_or(0).max(
                    coverage
                        .retained_item_count
                        .saturating_add(coverage.omitted_item_count),
                ),
            );
            coverage.reason =
                Some("the destination bounded the portable fork before reconstruction".into());
        }
        if !source_accessible {
            coverage.retrieval = RetrievalCapability::Unavailable;
            if coverage.reason.is_none() {
                coverage.reason =
                    Some("the source session remains on another machine after this fork".into());
            }
        }
        let adapter = self.registry.require(&target.agent_id)?;
        require_available_agent(adapter.as_ref(), &target.agent_id).await?;
        let catalog = adapter.catalog(providers).await;
        target.model_id = target.model_id.or_else(|| catalog.default_model.clone());
        let window = seed_window(&catalog, [target.model_id.as_deref()]);
        let built = build_context_seed(
            &transfer.source_session_id,
            &transfer.source_turn_id,
            transfer.source_round_id.as_deref(),
            &transfer.source_agent_id,
            &items,
            seed_token_budget(window),
            ContextSeedOptions {
                base_coverage: coverage,
                source_accessible,
            },
        );
        let now = now_ms();
        let tag_routing = routing.is_some();
        let (routing_tags, media_tags) = routing.unwrap_or_default();
        let meta = SessionMeta {
            tag_routing,
            routing_tags,
            media_tags,
            title: transfer
                .title
                .as_deref()
                .and_then(|title| title_from(&format!("{title} · 分支"))),
            lineage: Some(SessionLineage {
                source_session_id: transfer.source_session_id,
                source_turn_id: transfer.source_turn_id,
                source_agent_id: transfer.source_agent_id,
                method: ForkMethod::ReconstructedContext,
                context: Some(built.stats),
            }),
            ..SessionMeta::initial(
                format!("s_{}", uuid::Uuid::new_v4().simple()),
                workspace_id.to_string(),
                target,
                cwd,
                now,
            )
        };
        self.commit_restored_session(meta, items, Some(&built.seed), &blob_appendix)
            .await
    }

    /// Lightweight discovery pass. Every provider is asked in parallel and
    /// returns only descriptors; the full selected transcript is read later.
    pub async fn list_imports(
        &self,
        workspace_id: &str,
        cwd: PathBuf,
        limit: Option<u32>,
    ) -> Result<SessionImportListing> {
        let limit = limit.unwrap_or(20).clamp(1, 100) as usize;
        let now = now_ms();
        let expires_at_ms = now.saturating_add(IMPORT_CANDIDATE_TTL_MS);
        let duplicate_keys = self.store.imported_source_keys(workspace_id).await?;
        let discovered = self.registry.import_candidates(&cwd, limit).await;
        let mut filtered_duplicates = 0_u32;
        let mut cached = self.import_candidates.lock().await;
        cached.retain(|_, candidate| {
            candidate.expires_at_ms > now && candidate.workspace_id != workspace_id
        });
        let mut sources = Vec::new();
        for (agent_id, label, result) in discovered {
            match result {
                Ok(Some(candidates)) => {
                    let mut public = Vec::new();
                    for candidate in candidates {
                        let source_key = import_source_key(&agent_id, &cwd, &candidate.source_id);
                        if duplicate_keys.contains(&source_key) {
                            filtered_duplicates = filtered_duplicates.saturating_add(1);
                            continue;
                        }
                        let candidate_id = format!("ic_{}", uuid::Uuid::new_v4().simple());
                        cached.insert(
                            candidate_id.clone(),
                            CachedImportCandidate {
                                workspace_id: workspace_id.to_string(),
                                cwd: cwd.clone(),
                                agent_id: agent_id.clone(),
                                source_id: candidate.source_id,
                                source_key,
                                title: candidate.title.clone(),
                                expires_at_ms,
                            },
                        );
                        public.push(SessionImportCandidate {
                            candidate_id,
                            agent_id: agent_id.clone(),
                            title: candidate.title,
                            preview: candidate.preview,
                            updated_at_ms: candidate.updated_at_ms,
                            continuation: candidate.continuation,
                        });
                    }
                    sources.push(SessionImportSource {
                        agent_id,
                        label,
                        supported: true,
                        candidates: public,
                        error: None,
                    });
                }
                Ok(None) => sources.push(SessionImportSource {
                    agent_id,
                    label,
                    supported: false,
                    candidates: Vec::new(),
                    error: None,
                }),
                Err(error) => {
                    tracing::warn!(agent = %agent_id, %error, "session import discovery failed");
                    sources.push(SessionImportSource {
                        agent_id,
                        label,
                        supported: true,
                        candidates: Vec::new(),
                        // Provider paths and native handles stay out of RPC
                        // errors; the daemon log retains the detailed cause.
                        error: Some("读取失败，请查看日志".into()),
                    });
                }
            }
        }
        Ok(SessionImportListing {
            sources,
            expires_at_ms,
            filtered_duplicates,
        })
    }

    /// Full-history pass for exactly one expiring candidate. The candidate is
    /// consumed before provider I/O, so a retry always starts with a fresh
    /// discovery result rather than accidentally importing twice.
    pub async fn import(
        &self,
        workspace_id: &str,
        cwd: PathBuf,
        candidate_id: &str,
    ) -> Result<SessionSummary> {
        let candidate = self
            .import_candidates
            .lock()
            .await
            .remove(candidate_id)
            .ok_or_else(|| anyhow!("that import candidate expired; refresh the list"))?;
        if candidate.expires_at_ms <= now_ms()
            || candidate.workspace_id != workspace_id
            || candidate.cwd != cwd
        {
            anyhow::bail!("that import candidate expired; refresh the list");
        }
        if self
            .store
            .imported_source_keys(workspace_id)
            .await?
            .contains(&candidate.source_key)
        {
            anyhow::bail!("that Agent session has already been imported");
        }
        let mut history = self
            .registry
            .import_history(&candidate.agent_id, &cwd, &candidate.source_id)
            .await?;
        let source_item_count = history.items.len();
        let (bounded_items, omitted_items, altered_items) = bound_imported_items(history.items);
        history.items = bounded_items;
        let unavailable_items = omitted_items.saturating_add(altered_items);
        if unavailable_items > 0 {
            history.warnings.push(format!(
                "历史过长：GeneHub 完整保留 {} 项，省略或裁剪 {unavailable_items} 项；原 Agent 会话可能仍保留完整上下文",
                source_item_count.saturating_sub(unavailable_items)
            ));
        }
        let mut continuation = history.continuation;
        if continuation == ImportContinuation::Native && history.persist.is_none() {
            continuation = ImportContinuation::ReadOnly;
            history
                .warnings
                .push("Agent 没有返回可恢复句柄，已按只读历史导入".into());
        }
        let now = now_ms();
        let created_at_ms = if history.created_at_ms > 0 {
            history.created_at_ms
        } else {
            now
        };
        let updated_at_ms = if history.updated_at_ms > 0 {
            history.updated_at_ms
        } else {
            now
        };
        let agent_id = candidate.agent_id.clone();
        let meta = SessionMeta {
            title: history.title.or(Some(candidate.title)),
            created_at_ms,
            updated_at_ms,
            persist: history.persist,
            imported: Some(ImportedSessionMeta {
                source_key: candidate.source_key,
                agent_id: candidate.agent_id,
                continuation,
                warnings: history.warnings,
                coverage: Some(HistoryCoverage {
                    source_item_count: Some(u64::try_from(source_item_count).unwrap_or(u64::MAX)),
                    retained_item_count: u64::try_from(
                        source_item_count.saturating_sub(unavailable_items),
                    )
                    .unwrap_or(u64::MAX),
                    omitted_item_count: u64::try_from(unavailable_items).unwrap_or(u64::MAX),
                    retrieval: if unavailable_items == 0 {
                        RetrievalCapability::Genehub
                    } else if continuation == ImportContinuation::Native {
                        RetrievalCapability::NativeOnly
                    } else {
                        RetrievalCapability::Unavailable
                    },
                    reason: (unavailable_items > 0).then(|| {
                        "the import retained a recent bounded window and clipped oversized records to finish promptly".into()
                    }),
                }),
            }),
            ..SessionMeta::initial(
                format!("s_{}", uuid::Uuid::new_v4().simple()),
                workspace_id.to_string(),
                SessionMeta::unconfigured_agent(agent_id),
                cwd,
                now,
            )
        };
        self.commit_restored_session(meta, history.items, None, &[])
            .await
    }

    async fn commit_restored_session(
        &self,
        meta: SessionMeta,
        items: Vec<TimelineItem>,
        seed: Option<&ContextSeed>,
        blob_appendix: &[BlobOverview],
    ) -> Result<SessionSummary> {
        // No cancellation point between staging the body and publishing it.
        let mut sessions = self.sessions.write().await;
        let owner = meta.catalog_ref();
        let result = (|| {
            self.store
                .append_chat_items(None, &owner.workspace_id, &owner.id, &items)?;
            if let Some(seed) = seed {
                self.store.save_seed(&owner, seed)?;
            }
            if !blob_appendix.is_empty() {
                self.store
                    .save_fork_appendix(&owner.workspace_id, &owner.id, blob_appendix)?;
            }
            self.commit_new_session(&mut sessions, meta, items)
        })();
        if result.is_err() {
            let _ = self.store.delete(&owner.workspace_id, &owner.id);
        }
        result
    }

    /// The caller holds the session map write guard through publication,
    /// fencing concurrent rehydration against the new in-memory session.
    fn commit_new_session(
        &self,
        sessions: &mut HashMap<String, Arc<Live>>,
        meta: SessionMeta,
        items: Vec<TimelineItem>,
    ) -> Result<SessionSummary> {
        self.store.save_meta(&meta)?;
        let summary = meta.summary(SessionStatus::Idle);
        let chat = ChatLog {
            items,
            rounds: Vec::new(),
        };
        let live = Live::new_with_history(meta, self.store.clone(), chat, None);
        sessions.insert(summary.id.clone(), Arc::new(live));
        Ok(summary)
    }

    async fn live(&self, session_id: &str) -> Result<Arc<Live>> {
        self.bound_live(session_id, None).await
    }

    async fn bound_live(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<Arc<Live>> {
        let cached = async || self.sessions.read().await.get(session_id).cloned();
        if let Some(live) = cached().await {
            return self.check_live_binding(live, bound).await;
        }
        let _loading = self.rehydration_gate(session_id).lock_owned().await;
        if let Some(live) = cached().await {
            return self.check_live_binding(live, bound).await;
        }
        // Not in memory: rehydrate from disk so a restart does not lose access
        // to past conversations.
        let mut meta = match bound {
            Some(key) => self.store.find_bound_meta(key).await,
            None => self.store.find_meta(session_id).await,
        }
        .ok_or_else(|| SessionMissing(session_id.to_string()))?;
        require_openable(&meta)?;
        let observed = self.store.chat_version(&meta.workspace_id, &meta.id);
        let mut chat = self.store.load_chat(&meta.workspace_id, &meta.id)?;
        if let Some(repaired) = self.store.repair_catalog_noise_title(&meta, Some(&chat)) {
            meta = repaired;
        }
        let unsaved = self.recover_interrupted_turn(&meta, &mut chat).await?;
        let restored_round = if meta.has_pending_interaction() {
            chat.rounds
                .last()
                .map(|record| -> Result<ActiveRound> {
                    let mut record = record.clone();
                    record.outcome = None;
                    record.trunk_count = self
                        .store
                        .load_trunk_index(&meta.workspace_id, &meta.id, record.ord)?
                        .len() as u32;
                    Ok(ActiveRound::new(record, Some(meta.updated_at_ms)))
                })
                .transpose()?
        } else {
            None
        };
        // Reuse the decoded rounds only if the log and its append marker still
        // match the version seen before opening the chat.
        let version = observed.filter(|tag| {
            tag.1.is_some()
                && self
                    .store
                    .chat_version(&meta.workspace_id, &meta.id)
                    .as_ref()
                    == Some(tag)
        });
        let live = Arc::new(Live::new_with_history(
            meta,
            self.store.clone(),
            chat,
            version,
        ));
        *live.turn_items.lock().await = unsaved;
        *live.active_round.lock().await = restored_round;
        let admitted = self
            .sessions
            .write()
            .await
            .entry(session_id.to_string())
            .or_insert(live)
            .clone();
        self.check_live_binding(admitted, bound).await
    }

    /// Share concurrent opens of the same ID without blocking other sessions.
    fn rehydration_gate(&self, session_id: &str) -> Arc<Mutex<()>> {
        let source = self.summary_source();
        let gates = source.source_entry("session.rehydration", std::sync::Mutex::default);
        let mut gates = gates.lock().expect("session rehydration gates");
        crate::blocking::shared_entry(&mut gates, session_id.to_owned())
    }

    fn require_bound_workspace(&self, key: &CatalogSessionRef) -> Result<()> {
        self.store
            .workspace_root(&key.workspace_id)
            .map(drop)
            .map_err(|_| SessionMissing(key.id.clone()).into())
    }

    async fn check_live_binding(
        &self,
        live: Arc<Live>,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<Arc<Live>> {
        let owner = live.meta.lock().await.catalog_ref();
        if let Some(key) = bound.filter(|key| *key != &owner) {
            return Err(SessionMissing(key.id.clone()).into());
        }
        self.require_bound_workspace(&owner)?;
        Ok(live)
    }

    /// Moves the narrative of a turn that never finished into the log.
    ///
    /// Reached when the previous process died with an answer in flight. The
    /// items are promoted rather than merely displayed, so the log is the one
    /// durable home again and the next start does not have to know any of this
    /// happened. Anything already in the log wins: a crash between the append
    /// and the removal below would otherwise show the answer twice.
    async fn recover_interrupted_turn(
        &self,
        meta: &SessionMeta,
        chat: &mut ChatLog,
    ) -> Result<Vec<String>> {
        let recovered = self.store.load_open_turn(&meta.workspace_id, &meta.id)?;
        if recovered.is_empty() {
            return Ok(Vec::new());
        }
        let known: HashSet<_> = chat.items.iter().map(TimelineItem::id).collect();
        let fresh: Vec<_> = recovered
            .into_iter()
            .filter(|item| !known.contains(item.id()))
            .collect();
        let source = self.store.metadata_source(meta.catalog_ref());
        let unsaved = match self.store.append_chat_items(
            Some(&source),
            &meta.workspace_id,
            &meta.id,
            &fresh,
        ) {
            Ok(()) => {
                self.store.clear_open_turn(&meta.workspace_id, &meta.id);
                Vec::new()
            }
            Err(error) => {
                // Keep the only copy for the next durable retry.
                tracing::warn!(session = %meta.id, %error, "could not recover the interrupted turn");
                fresh.iter().map(|item| item.id().to_owned()).collect()
            }
        };
        chat.items.extend(fresh);
        Ok(unsaved)
    }

    async fn loaded_binding(&self, session_id: &str) -> Option<(Arc<Live>, CatalogSessionRef)> {
        let live = self.sessions.read().await.get(session_id).cloned()?;
        let key = live.meta.lock().await.catalog_ref();
        Some((live, key))
    }

    /// Select the same durable owner for metadata views and conversation admission.
    async fn session_metadata(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<(Option<Arc<Live>>, Arc<SessionMeta>)> {
        let loaded = self.loaded_binding(session_id).await;
        let owner = bound.or(loaded.as_ref().map(|(_, key)| key));
        if let Some(key) = owner {
            self.require_bound_workspace(key)?;
        }
        let meta = match owner {
            Some(key) => match self.store.confirmed_metadata(key) {
                Some(meta) => Some(meta),
                None if bound.is_some() => self.store.find_bound_meta(key).await.map(Arc::new),
                None => self
                    .store
                    .load_meta(&key.workspace_id, &key.id)
                    .ok()
                    .map(Arc::new),
            },
            None => self.store.find_meta(session_id).await.map(Arc::new),
        }
        .ok_or_else(|| SessionMissing(session_id.to_string()))?;
        let live =
            loaded.and_then(|(live, key)| bound.is_none_or(|bound| bound == &key).then_some(live));
        Ok((live, meta))
    }

    pub(crate) async fn metadata_summary(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<SessionSummary> {
        let (live, meta) = self.session_metadata(session_id, bound).await?;
        Ok(self.project_summary(&meta, live.as_deref()).await)
    }

    /// Resolve a session's workspace for CLI project selection without loading its history.
    pub(crate) async fn workspace_of(&self, session_id: &str) -> Option<String> {
        // Retain the executing owner's binding when multiple homes have this ID.
        if let Some((_, key)) = self.loaded_binding(session_id).await {
            return Some(key.workspace_id);
        }
        self.store
            .find_meta(session_id)
            .await
            .map(|meta| meta.workspace_id)
    }

    /// Returns the durable Human tags plus media requirements observed anywhere
    /// in the visible history. Scanning also upgrades sessions written before
    /// `mediaTags` existed without a migration pass over every workspace.
    pub(crate) async fn routing_requirements(
        &self,
        session_id: &str,
    ) -> Result<(bool, Vec<String>, Vec<String>)> {
        let live = self.live(session_id).await?;
        let meta = live.meta.lock().await.clone();
        let historical = live.items.read(|items| {
            crate::agent_routing::media_tags_for_timeline(items.ordered().map(Arc::as_ref))
        });
        let enabled =
            meta.tag_routing || !meta.routing_tags.is_empty() || !meta.media_tags.is_empty();
        let media_tags =
            crate::agent_routing::normalize_tags(meta.media_tags.into_iter().chain(historical));
        Ok((enabled, meta.routing_tags, media_tags))
    }

    /// A route switch deliberately clears the old Agent's native handle. It
    /// can continue only while a fresh, route-bound history seed is waiting to
    /// be handed to the replacement Agent for the first time.
    fn has_pending_migration_seed(&self, meta: &SessionMeta) -> Result<bool> {
        Ok(self.store.context_seed(meta)?.is_some_and(|seed| {
            seed.state == ContextSeedState::Pending
                && seed.target_agent_id.is_some()
                && !seed.text.trim().is_empty()
                && context_seed_targets_route(&seed, &meta.agent_id, &meta.model_id)
        }))
    }

    pub(crate) async fn artifact_storage(
        &self,
        session_id: &str,
    ) -> Result<super::artifacts::ArtifactStorage> {
        let live = self.live(session_id).await?;
        let workspace_id = live.meta.lock().await.workspace_id.clone();
        self.store.artifact_storage(&workspace_id, session_id)
    }

    pub async fn has_blocking_workspace_sessions(&self, workspace_ids: &[String]) -> Result<bool> {
        let active = self
            .live_session_refs(&[SessionStatus::Running, SessionStatus::Waiting])
            .await;
        if active
            .iter()
            .any(|session| workspace_ids.contains(&session.workspace_id))
        {
            return Ok(true);
        }
        Ok(!self
            .store
            .pending_interactions(workspace_ids)
            .await?
            .is_empty())
    }

    pub fn follow_workspace_config(&self, config: Arc<tokio::sync::RwLock<crate::config::Config>>) {
        let _ = self.workspace_config.set(config);
    }

    /// Every way input reaches an Agent passes here: accepting it, handing a
    /// turn over, and continuing after a Human answer. Creating an idle
    /// session runs nothing, so it is not checked.
    pub(crate) async fn refuse_if_terminated(&self, workspace_id: &str) -> Result<()> {
        let Some(config) = self.workspace_config.get() else {
            return Ok(());
        };
        let config = config.read().await;
        let lineage = crate::workspace::lineage(&config, workspace_id);
        match crate::workspace::terminated_by(lineage, crate::workspace::read_termination) {
            Some((entry, _)) => Err(ProjectTerminated {
                workspace_id: workspace_id.to_string(),
                by: entry.id.clone(),
            }
            .into()),
            None => Ok(()),
        }
    }

    /// Ends every session of these projects. Called once the registry has
    /// recorded the termination, so from here on every way a turn starts
    /// refuses, whoever asks. Each session is closed
    /// as `session.close` does: its turn and the processes it left are
    /// stopped, a question it is waiting on is canceled and queued input stays
    /// paused. A session loaded only to be stopped is let go again, so another
    /// channel can continue it after a resume. Returns how many sessions were
    /// closed.
    ///
    /// One wedged Agent must not leave the others running, so every session
    /// is tried and the first failure is returned afterwards.
    pub async fn stop_workspaces(&self, workspace_ids: &[String]) -> Result<usize> {
        let loaded: Vec<Arc<Live>> = self.sessions.read().await.values().cloned().collect();
        let mut targets = std::collections::BTreeSet::new();
        for live in loaded {
            let meta = live.meta.lock().await;
            if workspace_ids.contains(&meta.workspace_id) {
                targets.insert(meta.id.clone());
            }
        }
        targets.extend(self.store.pending_interactions(workspace_ids).await?);
        let mut closed = 0;
        let mut first_error = None;
        for session_id in targets {
            let result = match self.live(&session_id).await {
                Ok(live) => {
                    let workspace_id = live.meta.lock().await.workspace_id.clone();
                    let held = self.store.writes_session(&workspace_id, &session_id);
                    match self.close(&session_id).await {
                        Ok(()) if !held => self.store.release_session(&workspace_id, &session_id),
                        result => result,
                    }
                }
                Err(error) if error.downcast_ref::<SessionMissing>().is_some() => continue,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => closed += 1,
                // Another channel has it open; that daemon sees the
                // termination in the project and stops it itself.
                Err(error)
                    if error
                        .downcast_ref::<store::SessionWriteContended>()
                        .is_some() =>
                {
                    tracing::info!(session = %session_id, %error, "left to the channel that has it open");
                }
                Err(error) => {
                    tracing::error!(session = %session_id, %error, "could not terminate session");
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(closed),
        }
    }

    pub(crate) async fn session_counts(
        &self,
        workspace: &str,
    ) -> Result<genehub_proto::SessionCounts> {
        self.store.session_counts(workspace).await
    }

    async fn project_catalog_summary(
        &self,
        meta: &SessionMeta,
        repair_title: bool,
    ) -> SessionSummary {
        let repaired = repair_title
            .then(|| self.store.repair_catalog_noise_title(meta, None))
            .flatten();
        self.project_meta(repaired.as_ref().unwrap_or(meta), true)
            .await
    }

    /// Project existing execution and collaboration facts without reading message bodies.
    async fn project_meta(&self, meta: &SessionMeta, lean: bool) -> SessionSummary {
        let live = self.sessions.read().await.get(&meta.id).cloned();
        let live = match live {
            Some(live) if live.meta.lock().await.workspace_id == meta.workspace_id => Some(live),
            _ => None,
        };
        let mut summary = self.project_summary(meta, live.as_deref()).await;
        if lean {
            lean_summary(&mut summary);
        }
        summary
    }

    async fn project_summary(&self, meta: &SessionMeta, live: Option<&Live>) -> SessionSummary {
        if let Some(live) = live {
            return live
                .with_published_summary(meta, |summary, _| summary)
                .await;
        }
        // A suspended approval survives without a live agent or connection.
        self.store
            .published_summary(meta, meta.restored_status(), None, None)
    }

    /// `session.changes`: rows that changed in `workspace_ids` after `since`,
    /// each the same summary `session get --summary` returns.
    pub(crate) async fn changes(
        &self,
        read: &SourceRead<'_>,
        workspaces: &HashSet<&str>,
        query: &genehub_proto::SessionChangesQuery,
    ) -> Result<genehub_proto::SessionChangesResult> {
        let (since, limit) = (query.since.as_deref(), query.limit as usize);
        let changes = self
            .store
            .catalog_changes(read, workspaces, since, limit)
            .await?;
        let mut removed = changes.removed;
        let mut sessions = Vec::with_capacity(changes.changed.len());
        let mut budget = crate::blocking::WorkBudget::new();
        for indexed in changes.changed {
            budget.checkpoint().await;
            if indexed.archived && !query.include_archived {
                if !changes.reset {
                    removed.push(indexed.catalog_ref());
                }
                continue;
            }
            sessions.push(self.project_meta(&indexed, query.lean).await);
        }
        Ok(genehub_proto::SessionChangesResult {
            sessions,
            removed,
            cursor: changes.cursor,
            complete: changes.complete,
            reset: changes.reset,
        })
    }

    /// Loaded Agents remain visible even when their durable catalog is unavailable.
    pub(crate) async fn live_session_refs(
        &self,
        states: &[SessionStatus],
    ) -> Vec<CatalogSessionRef> {
        let lives: Vec<_> = self.sessions.read().await.values().cloned().collect();
        let mut ids = Vec::new();
        for live in lives {
            let status = live.status().await;
            if states.contains(&status) {
                ids.push(live.meta.lock().await.catalog_ref());
            }
        }
        ids
    }

    pub(crate) fn summary_source(&self) -> &crate::dataplane::sync::Projection {
        &self.store.summary_source
    }

    pub(crate) async fn observe_summary_facts(&self) -> Result<()> {
        self.store.observe_catalog().await
    }

    pub(crate) async fn query_directory(
        &self,
        read: &SourceRead<'_>,
        keys: &crate::dataplane::sync::ConfirmedObjects,
        after: Option<u64>,
        history: Option<bool>,
    ) -> Result<Snapshot> {
        let mut known = Vec::new();
        for (raw, version) in keys {
            let parts: Vec<String> = serde_json::from_str(raw)?;
            match parts.as_slice() {
                [kind, workspace_id, id]
                    if kind == "session" && id.len() <= 200 && workspace_id.len() <= 200 =>
                {
                    let key = CatalogSessionRef {
                        workspace_id: workspace_id.clone(),
                        id: id.clone(),
                    };
                    known.push((
                        raw.as_str(),
                        key,
                        version.version().is_some_and(|value| value.ends_with(":1")),
                    ));
                }
                [kind, id] if kind == "workspace" && id.len() <= 200 => {}
                [kind] if kind == "errors" || kind == "page" => {}
                _ => anyhow::bail!("invalid directory cache reference"),
            }
        }
        const HEAD_LIMIT: usize = 100;
        let (rows, head, cursor, errors) = self
            .store
            .confirmed_window(
                after,
                known,
                self.live_session_refs(DIRECTORY_ACTIVITY).await,
                history,
                HEAD_LIMIT,
                keys,
            )
            .await?;
        let mut selected = read.directory(rows.revision);
        for key in rows.retained {
            selected.retain(key);
        }
        if history.is_some() {
            let cursor = cursor.map(|raw| read.encode(&raw));
            selected.put("[\"page\"]".into(), &cursor, object_version(&cursor)?)?;
        }
        let mut budget = crate::blocking::WorkBudget::new();
        for meta in rows.rows {
            budget.checkpoint().await;
            let key = meta.directory_key()?;
            let row = summary_row(
                self.project_catalog_summary(&meta, head.contains(&key))
                    .await,
            )?;
            selected.put(key, &row, row.version.clone())?;
        }
        selected.put(
            serde_json::to_string(&["errors"])?,
            &errors,
            object_version(&errors)?,
        )?;
        Ok(selected)
    }

    pub(crate) async fn read_page(
        &self,
        read: &SourceRead<'_>,
        request: &genehub_proto::SessionPageRequest,
        include_archived: bool,
    ) -> Result<genehub_proto::SessionPageResult> {
        let active_only = request.active_only.unwrap_or(false);
        let scope =
            SessionPageScope::new(request.workspace_id.clone(), include_archived, active_only);
        let cursor = scope.decode(read.decode(request.cursor.as_deref())?.as_deref())?;
        let workspace = request.workspace_id.as_deref();
        let limit = request.limit as usize;
        let (metadata, next_cursor) =
            crate::diagnostics::read::observe("page_metadata", workspace, None, async {
                let live = if active_only {
                    Some(self.live_session_refs(DIRECTORY_ACTIVITY).await)
                } else {
                    None
                };
                self.store
                    .metadata_page(&scope, cursor.as_ref(), limit, live)
                    .await
            })
            .await?;
        let mut budget = crate::blocking::WorkBudget::new();
        let mut selected = Vec::with_capacity(metadata.len());
        for meta in metadata {
            budget.checkpoint().await;
            let summary = if active_only {
                self.project_meta(&meta, false).await
            } else {
                self.project_catalog_summary(&meta, true).await
            };
            if !active_only || summary_is_active(&summary) {
                selected.push(summary);
            }
        }
        let (records, next_cursor) = if active_only {
            scope.activity_page(selected, cursor.as_ref(), limit)?
        } else {
            (selected, next_cursor)
        };
        let mut rows = Vec::with_capacity(records.len());
        for summary in records {
            budget.checkpoint().await;
            rows.push(summary_row(summary)?);
        }
        read.page(request, include_archived, rows, next_cursor)
    }

    pub(crate) async fn select_workspace_narrative<T: Clone + Send + Sync + 'static>(
        &self,
        session_id: &str,
        workspace_id: &str,
        select: impl Fn(&mut dyn DoubleEndedIterator<Item = &TimelineItem>) -> T,
    ) -> Result<T> {
        let live = self.live(session_id).await?;
        live.read_history(None, || async {
            let meta = live.meta.lock().await.confirmed(&self.store);
            ensure!(
                meta.workspace_id == workspace_id,
                "session is not a member of this workspace"
            );
            Ok(live
                .items
                .read(|items| select(&mut items.ordered().map(Arc::as_ref))))
        })
        .await
    }

    /// The same history cut serves views and live admission.
    pub async fn history_snapshot(
        &self,
        session_id: &str,
        recent_rounds: Option<u32>,
        before_item_id: Option<&str>,
    ) -> Result<SessionSnapshot> {
        let live = self.live(session_id).await?;
        let read = || async {
            let mut snapshot = live.snapshot_fields().await;
            let Some(limit) = recent_rounds else {
                snapshot.items = live.items.ordered().map(Arc::unwrap_or_clone).collect();
                return Ok(snapshot);
            };
            // The conversation CLI only needs the current status and live cut.
            if limit == 0 && before_item_id.is_none() {
                return Ok(snapshot);
            }
            let views = self.round_views(&live).await?;
            live.items.read(|items| {
                Self::select_history_window(&mut snapshot, &views, items, limit, before_item_id)
            })?;
            Ok(snapshot)
        };
        live.read_history(None, read).await
    }

    fn select_history_window(
        snapshot: &mut SessionSnapshot,
        views: &[RoundView],
        items: &TimelineRows,
        recent_rounds: u32,
        before_item_id: Option<&str>,
    ) -> Result<()> {
        let position = |id: &str| {
            items.get(id).filter(|item| !store::is_work_item(item))?;
            items.sort_key(id).copied()
        };
        let end = before_item_id
            .map(|id| position(id).context("history cursor no longer exists; reopen the session"))
            .transpose()?;
        let mut boundaries = views
            .iter()
            .rev()
            .filter_map(|view| {
                let id = view.summary.user_item_id.as_deref()?;
                let position = position(id)?;
                end.is_none_or(|end| position < end).then_some(id)
            })
            .peekable();
        let rounds_limit = recent_rounds.clamp(1, 100) as usize;
        let item_limit = if boundaries.peek().is_none() {
            (rounds_limit * 4).min(128)
        } else {
            128
        };
        let start = boundaries
            .nth(rounds_limit - 1)
            .filter(|_| boundaries.next().is_some());
        let (page, more) = crate::dataplane::sync::take_page(
            narrative_window(items, end),
            item_limit,
            |item| start == Some(item.id()),
            std::convert::identity,
        );
        snapshot.history_before = page
            .last()
            .filter(|_| more)
            .map(|item| item.id().to_owned());
        let mut page: Vec<_> = page
            .into_iter()
            .rev()
            .map(|item| item.as_ref().clone())
            .collect();
        let included: HashSet<_> = page.iter().map(TimelineItem::id).collect();
        snapshot.rounds = Some(
            views
                .iter()
                .filter_map(|view| {
                    let round = &view.summary;
                    included
                        .contains(round.user_item_id.as_deref()?)
                        .then(|| round.clone())
                })
                .collect(),
        );
        for item in &mut page {
            if serde_json::to_vec(item)?.len() <= 16 * 1024 {
                continue;
            }
            let (id, text) = match item {
                TimelineItem::UserMessage {
                    id,
                    text,
                    attachments,
                    ..
                } => {
                    attachments.clear();
                    (id, text)
                }
                TimelineItem::AssistantMessage { id, text, .. } => (id, text),
                _ => continue,
            };
            snapshot
                .history_excerpt_ids
                .get_or_insert_with(Vec::new)
                .push(id.clone());
            *text = text.chars().take(2048).collect();
        }
        snapshot.items = page;
        snapshot.history_windowed = Some(true);
        Ok(())
    }

    /// Which Space this Session instantiates, and the two directories its
    /// Component Instances write to. The caller supplies the Space's
    /// composition, so this stays ignorant of the project registry.
    pub async fn component_scope(&self, session_id: &str) -> Result<(String, PathBuf, PathBuf)> {
        let live = self.live(session_id).await?;
        let workspace_id = live.meta.lock().await.workspace_id.clone();
        let space_home = self.store.space_home(&workspace_id)?;
        let session_dir = self.store.session_dir(&workspace_id, session_id)?;
        Ok((workspace_id, space_home, session_dir))
    }

    /// A bounded-reader view frozen at an optional round boundary. This is the
    /// single source for the CLI pages below, so inspect/narrative/rounds agree
    /// on both the digest and what "through round" means.
    async fn read_view(
        &self,
        session_id: &str,
        through_round_id: Option<&str>,
    ) -> Result<Arc<SessionReadView>> {
        let live = self.live(session_id).await?;
        let key = serde_json::to_string(&("session.history-facts", through_round_id))?;
        let read = || async {
            let views = self.round_views(&live).await?;
            let through = through_round_id
                .map(|id| {
                    views
                        .iter()
                        .position(|view| view.summary.round_id == id)
                        .map(|index| index + 1)
                        .ok_or_else(|| anyhow!("no such round: {id}"))
                })
                .transpose()?
                .unwrap_or(views.len());
            let rounds: Vec<_> = views[..through]
                .iter()
                .map(|view| view.summary.clone())
                .collect();
            // The next round's prompt, rather than the adapter turn count, bounds
            // historical reads from stitched and imported conversations.
            let items: Vec<_> = live.items.read(|items| {
                let end = views.get(through).and_then(|next| {
                    items
                        .sort_key(next.summary.user_item_id.as_deref()?)
                        .copied()
                });
                narrative_window(items, end).rev().cloned().collect()
            });
            let meta = live.meta.lock().await.confirmed(&self.store);
            let coverage = coverage_for_meta(&meta, items.len());
            let summary = self.project_summary(&meta, Some(&live)).await;
            Ok(Arc::new(SessionReadView {
                items,
                coverage,
                rounds,
                summary,
                source: OnceCell::new(),
            }))
        };
        live.read_history(Some(&key), read).await
    }

    pub(crate) async fn read_history_layer(&self, query: HistoryQuery) -> Result<HistoryRead> {
        use HistoryLayer::*;
        let view = self
            .read_view(&query.session_id, query.through_round_id.as_deref())
            .await?;
        let limit = query.limit.unwrap_or(20);
        let cursor = query.cursor.as_deref();
        Ok(match query.layer {
            Inspect => HistoryRead::Inspection(SessionInspection {
                summary: view.summary.clone(),
                source: view.source().await?,
                narrative_item_count: u64::try_from(view.items.len()).unwrap_or(u64::MAX),
                round_count: u64::try_from(view.rounds.len()).unwrap_or(u64::MAX),
                latest_round_id: view.rounds.last().map(|round| round.round_id.clone()),
                coverage: view.coverage.clone(),
                layers: ["narrative", "rounds", "trunks", "blobs", "context"]
                    .map(String::from)
                    .into(),
            }),
            Narrative => {
                let source = view.source().await?;
                let (items, next_cursor) = if let Some(item_id) = query.item_id {
                    ensure!(cursor.is_none(), "itemId and cursor are mutually exclusive");
                    let item = view
                        .items
                        .iter()
                        .find(|item| item.id() == item_id)
                        .cloned()
                        .ok_or_else(|| anyhow!("no such narrative item: {item_id}"))?;
                    (vec![item], None)
                } else {
                    crate::dataplane::sync::before_page(&view.items, cursor, limit)?
                };
                HistoryRead::Narrative(SessionNarrativePage {
                    source,
                    items: items.into_iter().map(Arc::unwrap_or_clone).collect(),
                    next_cursor,
                })
            }
            Rounds => {
                let source = view.source().await?;
                let (rounds, next_cursor) =
                    crate::dataplane::sync::before_page(&view.rounds, cursor, limit)?;
                HistoryRead::Rounds(SessionRoundPage {
                    source,
                    rounds,
                    next_cursor,
                })
            }
            Context => {
                let through = view.rounds.last().map(|round| round.round_id.as_str());
                let built = build_context_seed(
                    &query.session_id,
                    through.unwrap_or("latest"),
                    through,
                    &view.summary.agent_id,
                    &view.items.iter().map(Arc::as_ref).collect::<Vec<_>>(),
                    query
                        .token_budget
                        .unwrap_or(super::context_seed::DEFAULT_SEED_TOKEN_BUDGET)
                        .clamp(2_048, 64_000),
                    view.coverage.clone().into(),
                );
                HistoryRead::Context(built.context)
            }
        })
    }

    /// Read round identities from the confirmed ledger and overlay the active count.
    async fn round_views(&self, live: &Live) -> Result<Vec<RoundView>> {
        let (owner, lineage) = {
            let meta = live.meta.lock().await;
            (Arc::new(meta.catalog_ref()), meta.lineage.clone())
        };
        let has_open_trunk = !live.open_trunk.lock().await.items.is_empty();
        let records = live.confirmed_round_records().await?;
        let mut views = {
            let active = live.active_round.lock().await;
            let running = active
                .as_ref()
                .filter(|round| round.record.outcome.is_none());
            // Opening and recovery install the round record before admitting it as active.
            records
                .iter()
                .map(|record| {
                    let mut view = RoundView::from_record(record, &owner, false);
                    if let Some(round) =
                        running.filter(|round| round.record.round_id == record.round_id)
                    {
                        view.summary.outcome = RoundLayerOutcome::Running;
                        view.summary.trunk_count =
                            round.record.trunk_count + u32::from(has_open_trunk);
                    }
                    view
                })
                .collect::<Vec<_>>()
        };
        // A fork owns its new rounds, while its inherited narrative refers to
        // immutable completed turns in its ancestry. Resolve those rounds from
        // the current workspace registration without widening captured turns.
        if lineage.is_some() {
            let registration = || async { Some(self.store.homes_revision()) };
            let inherited = live
                .inherited_rounds_source
                .snapshot_if("session.inherited-rounds", registration, || async {
                    let mut inherited = Vec::new();
                    let mut known: HashSet<String> = views
                        .iter()
                        .map(|view| view.summary.round_id.clone())
                        .collect();
                    let captured: HashSet<String> = live.items.read(|rows| {
                        rows.ordered()
                            .filter_map(|item| match item.as_ref() {
                                TimelineItem::TurnSummary { stats, .. } => {
                                    Some(stats.turn_id.clone())
                                }
                                _ => None,
                            })
                            .collect()
                    });
                    let mut lineage = lineage.clone();
                    let mut visited = HashSet::from([owner.id.clone()]);
                    while let Some(origin) = lineage {
                        if !visited.insert(origin.source_session_id.clone()) {
                            break;
                        }
                        let Some(parent) =
                            self.store.find_meta_latest(&origin.source_session_id).await
                        else {
                            return Ok((inherited, false));
                        };
                        let Ok(rounds) = self
                            .store
                            .load_round_records(&parent.workspace_id, &parent.id)
                        else {
                            return Ok((inherited, false));
                        };
                        let parent_owner = Arc::new(parent.catalog_ref());
                        inherited.extend(
                            rounds
                                .iter()
                                .filter(|record| {
                                    record.outcome.is_some()
                                        && !record.adapter_turn_ids.is_empty()
                                        && record
                                            .adapter_turn_ids
                                            .iter()
                                            .all(|id| captured.contains(id))
                                        && known.insert(record.round_id.clone())
                                })
                                .map(|record| RoundView::from_record(record, &parent_owner, true)),
                        );
                        lineage = parent.lineage;
                    }
                    Ok::<_, anyhow::Error>((inherited, true))
                })
                .await?;
            views.extend(inherited.iter().cloned());
        }
        views.sort_by_key(|view| (view.summary.started_at_ms, view.ord));
        Ok(views)
    }

    /// Overlay the open body and suppress duplicate old display markers.
    async fn trunk_index(
        &self,
        live: &Live,
        view: &RoundView,
    ) -> Result<(Vec<TrunkSummary>, Option<RoundTrunk>)> {
        let mut summaries = view.load_index(&self.store)?;
        let open = if !view.inherited {
            live.project_open_trunks(&view.summary.round_id, None, false)
                .await
                .and_then(|(trunks, _)| trunks.into_iter().next())
        } else {
            None
        };
        if let Some(trunk) = &open {
            let summary = &trunk.summary;
            match summaries.iter_mut().find(|row| row.index == summary.index) {
                Some(existing) => *existing = summary.clone(),
                None => summaries.push(summary.clone()),
            }
        }
        // Codex builds that emitted both the started and completed
        // `contextCompaction` item could persist the same marker twice. The
        // first marker closed the real trunk; the second became a marker-only
        // trunk. Keep old sessions readable without rewriting their ledger.
        let mut marker_ids = HashSet::new();
        summaries.retain(|summary| {
            let duplicate_marker_only = summary.blob_count == 0
                && summary.batches.len() == 1
                && summary.batches[0].marker.is_some()
                && marker_ids.contains(&summary.batches[0].first_item_id);
            for batch in &summary.batches {
                if batch.marker.is_some() {
                    marker_ids.insert(batch.first_item_id.clone());
                }
            }
            !duplicate_marker_only
        });
        Ok((summaries, open))
    }

    /// One trunk's contents: a single small file, or memory when it is the
    /// trunk still being written.
    fn build_round_trunk(
        &self,
        view: &RoundView,
        summary: &TrunkSummary,
        open: Option<&RoundTrunk>,
    ) -> Result<RoundTrunk> {
        let mut trunk = match open.filter(|open| open.summary.index == summary.index) {
            Some(open) => open.clone(),
            None => view.load_trunk(&self.store, summary)?,
        };
        let CatalogSessionRef { workspace_id, id } = &*view.owner;
        if let Ok(root) = self.store.workspace_root(workspace_id) {
            images::hydrate_produced_images(
                &root,
                id,
                |blob| self.store.get_blob(workspace_id, id, blob),
                &mut trunk,
            );
        }
        Ok(trunk)
    }

    pub(crate) async fn session_source(
        &self,
        session_id: &str,
    ) -> Result<(CatalogSessionRef, Projection)> {
        let (_, meta) = self.session_metadata(session_id, None).await?;
        require_openable(&meta)?;
        let key = meta.catalog_ref();
        let source = self.store.metadata_source(key.clone());
        Ok((key, source))
    }

    pub(crate) async fn read_round_layer(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
        round_id: Option<&str>,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Option<RoundLayer>> {
        let expand = round_id.is_none();
        ensure!(
            !expand || cursor.is_none() && limit.is_none(),
            "invalid view query"
        );
        let round_id = round_id.unwrap_or("latest");
        let live = self.bound_live(session_id, bound).await?;
        live.read_history(None, || async {
            let views = self.round_views(&live).await?;
            let Some(view) = (if round_id == "latest" {
                views.last()
            } else {
                views.iter().find(|view| view.summary.round_id == round_id)
            }) else {
                ensure!(expand, "no such round: {round_id}");
                return Ok(None);
            };
            let (index, open) = self.trunk_index(&live, view).await?;
            let mut round = view.summary.clone();
            round.trunk_count = index.len() as u32;
            let (mut trunks, next_cursor) =
                crate::dataplane::sync::before_page(&index, cursor, limit.unwrap_or(20))?;
            let expanded_trunk = match (expand, trunks.last_mut()) {
                (true, Some(summary)) => {
                    let trunk = self.build_round_trunk(view, summary, open.as_ref())?;
                    *summary = trunk.summary.clone();
                    Some(trunk)
                }
                _ => None,
            };
            Ok(Some(RoundLayer {
                round,
                trunks,
                next_cursor,
                expanded_trunk,
            }))
        })
        .await
    }

    /// Reads only visible trunks, in locator order. A missing trunk fails the whole batch.
    pub async fn round_trunks(
        &self,
        session_id: &str,
        refs: &[TrunkLocator],
    ) -> Result<Vec<RoundTrunk>> {
        if refs.len() > MAX_BATCH_GET {
            bail!("batch too large: {} refs (max {MAX_BATCH_GET})", refs.len());
        }
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let live = self.live(session_id).await?;
        live.read_history(None, || async {
            let views = self.round_views(&live).await?;
            let mut indexes = HashMap::new();
            let mut trunks = Vec::with_capacity(refs.len());
            for locator in refs {
                let (view, (index, open)) = match indexes.entry(&locator.round_id) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let view = views
                            .iter()
                            .find(|view| view.summary.round_id == locator.round_id)
                            .ok_or_else(|| anyhow!("no such round: {}", locator.round_id))?;
                        entry.insert((view, self.trunk_index(&live, view).await?))
                    }
                };
                let summary = index
                    .iter()
                    .find(|summary| summary.index == locator.trunk_index)
                    .ok_or_else(|| anyhow!("no such trunk: {}", locator.trunk_index))?;
                trunks.push(self.build_round_trunk(view, summary, open.as_ref())?);
            }
            Ok(trunks)
        })
        .await
    }

    /// Resolves an ordered set of locators through the session's visible object window.
    pub async fn blobs(&self, session_id: &str, blobs: &[BlobRef]) -> Result<Vec<BlobPayload>> {
        ensure!(
            blobs.len() <= MAX_BATCH_GET,
            "batch too large: {} blobs (max {MAX_BATCH_GET})",
            blobs.len()
        );
        if blobs.is_empty() {
            return Ok(Vec::new());
        }

        let live = self.live(session_id).await?;
        live.read_history(None, || async {
            let workspace = live.meta.lock().await.workspace_id.clone();
            let mut payloads: Vec<_> = blobs
                .iter()
                .map(|blob| self.store.get_blob(&workspace, session_id, blob))
                .collect::<Result<_>>()?;
            let mut missing = payloads.iter().filter(|payload| payload.is_none()).count();
            if missing != 0 {
                // A parent's blob bucket can only supply references in captured rounds.
                'views: for view in self
                    .round_views(&live)
                    .await?
                    .iter()
                    .filter(|view| view.inherited)
                {
                    let CatalogSessionRef { workspace_id, id } = &*view.owner;
                    for summary in view.load_index(&self.store)? {
                        let trunk = view.load_trunk(&self.store, &summary)?;
                        for visible in trunk
                            .batches
                            .iter()
                            .flat_map(|batch| &batch.blobs)
                            .filter_map(|row| row.blob.as_ref())
                        {
                            for (requested, payload) in blobs.iter().zip(&mut payloads) {
                                if payload.is_some() || visible != requested {
                                    continue;
                                }
                                *payload = Some(
                                    self.store
                                        .get_blob(workspace_id, id, visible)?
                                        .ok_or_else(|| anyhow!("no such blob: {}", visible.id))?,
                                );
                                missing -= 1;
                            }
                            if missing == 0 {
                                break 'views;
                            }
                        }
                    }
                }
            }
            payloads
                .into_iter()
                .zip(blobs)
                .map(|(payload, blob)| payload.ok_or_else(|| anyhow!("no such blob: {}", blob.id)))
                .collect()
        })
        .await
    }

    pub(crate) async fn open_live(&self, session_id: &str) -> Result<(u64, LiveReader<LiveDelta>)> {
        Ok(self.live(session_id).await?.events.subscribe())
    }

    /// Validates user-supplied attachments before the message is admitted.
    ///
    /// File bytes stay in the session's artifact tree; a client-supplied path
    /// is only allowed to name a file this session already uploads. The stat
    /// size becomes the authoritative `Attachment::bytes`.
    pub async fn validate_user_attachments(
        &self,
        session_id: &str,
        attachments: &mut [Attachment],
    ) -> Result<()> {
        if attachments.is_empty() {
            return Ok(());
        }
        let live = self.live(session_id).await?;
        let workspace_id = live.meta.lock().await.workspace_id.clone();
        let workspace_root = self.store.workspace_root(&workspace_id)?;
        let session_dir = self.store.session_dir(&workspace_id, session_id)?;
        super::chat_files::validate_attachments(attachments, &workspace_root, &session_dir)
    }

    /// Handover for both immediate prompts and durable inbox batches.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send(
        &self,
        session_id: &str,
        text: String,
        attachments: Vec<Attachment>,
        providers: &ProviderMap,
        continues_round: Option<String>,
        prepared: Option<(TimelineItem, Vec<String>)>,
        origin: Option<InputOrigin>,
    ) -> Result<String> {
        let live = self.live(session_id).await?;
        let workspace_id = live.meta.lock().await.workspace_id.clone();
        self.refuse_if_terminated(&workspace_id).await?;
        let meta = live.meta.lock().await.clone();
        anyhow::ensure!(
            !meta.history_only,
            "this is retired execution history; fork to continue"
        );
        if meta
            .imported
            .as_ref()
            .is_some_and(|imported| imported.continuation == ImportContinuation::ReadOnly)
        {
            anyhow::bail!(
                "this imported conversation is read-only because its Agent cannot resume it"
            );
        }
        let input_ids = prepared.as_ref().map(|(_, ids)| ids.clone());
        let human_request_id = input_ids.as_ref().and_then(|_| {
            meta.human_continuation
                .as_ref()
                .filter(|decision| !decision.completed && decision.grant_recorded)
                .map(|decision| decision.request.id.clone())
        });
        let handover = live
            .claim_execution(prepared.is_some(), input_ids, human_request_id)
            .await?;
        let execution_id = handover.id;
        let start = self.start_turn(
            &live,
            session_id,
            text,
            attachments,
            providers,
            continues_round,
            execution_id,
            prepared,
            origin,
        );
        handover
            .run(start, "the execution was stopped during handover", || {
                format!(
                    "the agent did not take this message within {}s; delivery may be unknown",
                    HANDOVER_BUDGET.as_secs()
                )
            })
            .await
    }

    // These are the already-separated protocol fields for one handoff; wrapping
    // them again would add a second request shape inside the session manager.
    #[allow(clippy::too_many_arguments)]
    async fn start_turn(
        &self,
        live: &Arc<Live>,
        session_id: &str,
        text: String,
        attachments: Vec<Attachment>,
        providers: &ProviderMap,
        continues_round: Option<String>,
        execution_id: u64,
        prepared: Option<(TimelineItem, Vec<String>)>,
        origin: Option<InputOrigin>,
    ) -> Result<String> {
        let human_id = live
            .execution
            .lock()
            .await
            .as_ref()
            .and_then(|execution| execution.human_request_id.clone());
        let elevated = match live
            .meta
            .lock()
            .await
            .human_continuation
            .as_ref()
            .filter(|decision| Some(&decision.request.id) == human_id.as_ref())
        {
            Some(decision) => continuation_for(&decision.request, &decision.outcome)?
                .is_some_and(|continuation| continuation.elevated),
            None => false,
        };
        self.ensure_started_with_permission(live, providers, elevated)
            .await?;

        // Use the running session's binding for its seed, route and files.
        let (owner, agent_id, model_id, cwd, seed) = {
            let meta = live.meta.lock().await;
            (
                meta.catalog_ref(),
                meta.agent_id.clone(),
                meta.model_id.clone(),
                meta.cwd.clone(),
                self.store.context_seed(&meta)?,
            )
        };
        let host_paths = self.host_form_payloads(&agent_id);
        let mut applying_seed = match seed {
            Some(seed) if !context_seed_targets_route(&seed, &agent_id, &model_id) => {
                tracing::warn!(
                    session = %session_id,
                    target_agent = ?seed.target_agent_id,
                    "ignored an uncommitted Agent migration context seed"
                );
                None
            }
            Some(mut seed) if seed.state == ContextSeedState::Pending => {
                seed.state = ContextSeedState::Applying;
                self.store.save_seed(&owner, &seed)?;
                Some(seed)
            }
            Some(seed) if seed.state == ContextSeedState::Applying => {
                anyhow::bail!(
                    "the reconstructed history may already have been handed to the Agent; \
                     create a new Fork instead of sending it twice"
                )
            }
            Some(_) | None => None,
        };
        let attributed = origin
            .as_ref()
            .map(|origin| format!("{}{text}", agent_input_preamble(origin)));
        let text_for_agent = attributed.as_ref().unwrap_or(&text);
        let mut agent_text = applying_seed
            .as_ref()
            .map(|seed| prompt_with_seed(&seed.text, text_for_agent))
            .unwrap_or_else(|| text_for_agent.clone());
        // §6.4: imported history counts, which is why this reads the text
        // with its seed. Only what reaches the Agent carries it; the timeline
        // keeps what the person wrote.
        if let Some(reminder) = self.skill_reminder(live, &agent_text, host_paths).await {
            agent_text = format!("{agent_text}\n\n{reminder}");
        }
        // Media attachments keep the provider's native path. Everything else
        // is a stored file: the Agent gets a bounded manifest instead, so a
        // non-media MIME can never reach a provider converter that rejects it.
        let (agent_attachments, file_attachments) =
            super::chat_files::split_for_agent(&attachments);
        if !file_attachments.is_empty() {
            let workspace_root = self.store.workspace_root(&owner.workspace_id)?;
            agent_text.push_str(&super::chat_files::manifest_block(
                &file_attachments,
                &cwd,
                &workspace_root,
                host_paths,
            ));
        }

        let item = if let Some((item, ids)) = &prepared {
            live.mark_inputs(ids, inbox::InputDelivery::Starting)
                .await?;
            item.clone()
        } else {
            // Record the prompt before handing it over: if the agent dies on the
            // next line, the user's question is still in the log.
            let item = TimelineItem::UserMessage {
                id: format!("u_{}", uuid::Uuid::new_v4().simple()),
                text: text.clone(),
                attachments: attachments.clone(),
                origin: origin.clone(),
            };
            live.commit_prompt(&item, Some(&live.projection), |next| {
                let title = match next.title.as_deref() {
                    Some(current) if next.title_locked || !is_catalog_noise_title(current) => None,
                    _ => prompt_title(&text),
                };
                if let Some(title) = title {
                    next.title = Some(title);
                    next.updated_at_ms = now_ms();
                }
            })
            .await?;
            item
        };

        if prepared.is_some() && live.meta.lock().await.inbox.paused {
            bail!("PM continuation was explicitly paused before handover");
        }
        let agent = live
            .agent()
            .await
            .ok_or_else(|| anyhow!("the session has no running agent"))?;
        let turn_id = agent
            .send(PromptInput {
                text: agent_text,
                attachments: agent_attachments,
            })
            .await;
        let turn_id = match turn_id {
            Ok(turn_id) => {
                if let Some(seed) = &mut applying_seed {
                    seed.state = ContextSeedState::Applied;
                    self.store
                        .save_seed(&owner, seed)
                        .context("marking reconstructed history as applied")?;
                }
                turn_id
            }
            Err(error) => {
                // An IO error can happen after the CLI accepted the bytes.
                // Keep Applying: an explicit retry must not duplicate context
                // on an outcome we could not observe.
                return Err(error).context("handing the prompt to the agent");
            }
        };
        // The pump waits until both the handover and its round are bound.
        // A terminal emitted synchronously by send cannot outrun this commit.
        let mut owner = live.execution.lock().await;
        let execution = owner
            .as_mut()
            .filter(|execution| execution.id == execution_id)
            .ok_or_else(|| anyhow!("this handover no longer owns the session"))?;
        execution.turn_id = Some(turn_id.clone());
        execution.phase = ExecutionPhase::Running;
        if execution.consultation || execution.human_request_id.is_some() {
            live.continue_round(&turn_id).await;
        } else {
            if let Some(superseded) = live
                .begin_round(continues_round.as_deref(), &turn_id, item.id())
                .await?
            {
                tracing::info!(
                    "round {} superseded by a new message ({} adapter turn(s), {}ms blocked)",
                    superseded.round_id,
                    superseded.adapter_turn_ids.len(),
                    superseded.blocked_ms
                );
                live.record_round(superseded).await?;
            }
        }
        if prepared.is_some() {
            live.edit_meta(|next| {
                for entry in &mut next.inbox.entries {
                    if execution.input_ids.contains(&entry.message_id) {
                        entry.turn_id = Some(turn_id.clone());
                    }
                }
            })
            .await?;
        }

        // The user message belongs to the turn it started.
        live.publish(SessionEvent::Item {
            turn_id: turn_id.clone(),
            item,
        })
        .await;
        execution.ready.send_replace(true);
        Ok(turn_id)
    }

    /// Starts the agent process if it is not already running.
    ///
    /// Lazily, on first send: creating a session should not cost a process, or
    /// clicking through the sidebar would spawn one per session.
    async fn ensure_started(&self, live: &Arc<Live>, providers: &ProviderMap) -> Result<()> {
        self.ensure_started_with_permission(live, providers, false)
            .await
    }

    /// The saved handle names a store the current adapter cannot read (Cursor
    /// ACP session ids after the move to print mode). The conversation goes on
    /// from GeneHub's own log, handed over once like an Agent switch.
    async fn seed_unresumable_history(
        &self,
        live: &Arc<Live>,
        meta: &mut SessionMeta,
        catalog: &Catalog,
    ) -> Result<()> {
        let window = seed_window(
            catalog,
            [meta
                .model_id
                .as_deref()
                .or(catalog.default_model.as_deref())],
        );
        let (seed, item_count) = live
            .binding_seed(meta, &meta.agent_id, meta.model_id.as_deref(), window)
            .await?;
        tracing::info!(
            agent = %meta.agent_id,
            session = %meta.id,
            items = item_count,
            "saved resume handle is not readable by this adapter; continuing from GeneHub history"
        );
        *meta = live
            .edit_seeded_meta(seed, |current| {
                current.persist = None;
                current.agent_pid = None;
                current.clone()
            })
            .await?;
        Ok(())
    }

    /// A stopped Agent may need its default mode to resume a Human-approved
    /// action. The saved mode remains the user's choice for future starts.
    async fn ensure_started_with_permission(
        &self,
        live: &Arc<Live>,
        providers: &ProviderMap,
        elevated: bool,
    ) -> Result<()> {
        if live.agent.lock().await.is_some() {
            return Ok(());
        }
        let mut meta = live.meta.lock().await.clone();
        anyhow::ensure!(
            !meta.history_only,
            "this is retired execution history; fork to continue"
        );
        let adapter = self.registry.require(&meta.agent_id)?;
        let offered = adapter.catalog(providers).await;
        let mode_override = if elevated {
            offered.default_mode.clone()
        } else {
            None
        };
        {
            // Pin the selected default unless a seed requires the original binding.
            let mut shared = live.meta.lock().await;
            let pin = !self.has_pending_migration_seed(&shared)?;
            live.edit_locked_meta(&mut shared, |_, _, next| {
                let pinned = pin && pin_default_model(next, &offered);
                let normalized =
                    !adapter.owns_runtime_selection() && normalize_runtime_selection(next, &offered);
                if normalized {
                    tracing::warn!(agent = %next.agent_id, session = %next.id, "recovered stale runtime selection against the current Agent catalog");
                }
                Ok(((), pinned || normalized))
            })?;
            meta = shared.clone();
        }
        if meta
            .persist
            .as_ref()
            .is_some_and(|handle| !adapter.accepts_resume(handle))
        {
            self.seed_unresumable_history(live, &mut meta, &offered)
                .await?;
        }

        // One start of this kind of agent at a time.
        //
        // Third-party CLIs do first-run work in one place for the whole machine:
        // OpenCode migrates a SQLite database under the user's data directory,
        // and two servers doing that at once lose the race — one exits on a
        // failed `CREATE TABLE` and the person is told "OpenCode stopped before
        // it was ready", with a SQL statement attached. Opening two sessions and
        // asking both a question is an ordinary thing to do, and whether it
        // works must not depend on which process reaches the schema first.
        //
        // Only the start, and only per kind: different agents still come up in
        // parallel, and once a process is running it is out of this path
        // entirely.
        let gate = {
            let mut gates = STARTING.lock().await;
            gates
                .entry(meta.agent_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        // Bounded, because this gate is the one place where one conversation can
        // stop another. Everything inside it has its own deadline; waiting for
        // it did not, so a single CLI that never finishes its first run took
        // every other session of that kind down with it — the caller sits here,
        // having already announced a running turn, with no round behind it and
        // no way to withdraw. That is the shape of the "状态坏了？" report.
        let Ok(_starting) = tokio::time::timeout(START_GATE_BUDGET, gate.lock()).await else {
            anyhow::bail!(
                "another {} session is still starting up; try again in a moment",
                meta.agent_id
            );
        };
        // Whoever held the gate may have been starting this very session.
        if live.agent.lock().await.is_some() {
            return Ok(());
        }

        let scratch = self.store.make_scratch_dir(&meta.workspace_id, &meta.id)?;
        let additional_system_prompt = Some(crate::skills::session_guidance(
            self.skills_dir.as_deref(),
            self.front_door_cli.as_deref(),
            self.registry.python().as_deref(),
            adapter.host_form_payloads(),
        ));
        let config = |resume: Option<PersistHandle>| SessionConfig {
            session_id: meta.id.clone(),
            cwd: meta.cwd.clone(),
            model_id: meta.model_id.clone(),
            mode_id: mode_override.clone().or_else(|| meta.mode_id.clone()),
            effort_id: meta.effort_id.clone(),
            fast: meta.fast,
            runtime_values: meta.runtime_values.clone(),
            additional_system_prompt: additional_system_prompt.clone(),
            skills_dir: self.skills_dir.clone(),
            front_door_cli: self.front_door_cli.clone(),
            python: self.registry.python(),
            controller_token: Some(self.controller_token(&meta.id)),
            scratch_dir: scratch.clone(),
            providers: providers.clone(),
            resume,
        };

        if meta.persist.is_none()
            && meta.inbox.has_delivered
            && !self.has_pending_migration_seed(&meta)?
        {
            bail!(
                "the accepted messages require the original Agent context, but no native resume handle is available"
            );
        }
        // A resume handle points at state the session directory does not own —
        // the agent CLI's own thread store, under the user's home. That store
        // can be pruned by the CLI, wiped by the user, or simply absent on the
        // machine the project was copied to. Refusing to start would strand the
        // conversation for good, so a fresh thread is started instead and the
        // timeline says plainly that the agent no longer remembers what is
        // above — which is the one thing the user must not have to guess.
        let mut abandoned_handle = false;
        let session = match adapter.start(config(meta.persist.clone())).await {
            Ok(session) => session,
            Err(error) if meta.persist.is_some() => {
                if meta
                    .inbox
                    .entries
                    .iter()
                    .any(|entry| entry.state != "handled")
                    || meta
                        .human_continuation
                        .as_ref()
                        .is_some_and(|c| !c.completed)
                {
                    return Err(error).context("cannot resume approved Session history; restore the Agent session before continuing");
                }
                abandoned_handle = true;
                tracing::warn!(
                    agent = %meta.agent_id,
                    session = %meta.id,
                    %error,
                    "could not resume the agent's thread, starting a fresh one"
                );
                let session = adapter
                    .start(config(None))
                    .await
                    .with_context(|| format!("starting the {} agent", meta.agent_id))?;
                let notice = SessionEvent::Item {
                    // Belongs to the session, not to a turn: nothing has been
                    // sent yet when the agent is started.
                    turn_id: String::new(),
                    item: TimelineItem::Error {
                        id: format!("resume-lost-{}", now_ms()),
                        message: format!(
                            "{} 找不到这个会话之前的线程了，已新开一个继续。上面的内容它不再记得，需要的话请重新说明。",
                            adapter.label()
                        ),
                    },
                };
                live.apply_update(notice).await;
                session
            }
            Err(error) => {
                return Err(error).with_context(|| format!("starting the {} agent", meta.agent_id));
            }
        };

        let receiver = session.events();
        // Written back when the agent produced a handle, and cleared when this
        // start had to abandon one that no longer resolves — otherwise every
        // later start would pay for the same discovery. Not touched otherwise:
        // several agents only learn their thread id after the first turn, and
        // a `None` there means "not yet", not "gone".
        let handle = session.persistence();
        if handle.is_some() || abandoned_handle {
            let mut meta = live.meta.lock().await;
            if meta.persist != handle {
                meta.persist = handle;
                live.checkpoint_meta(&mut meta)?;
            }
        }
        // Recorded before the pump starts, so that a turn which ends quickly
        // still finds an agent to attribute its leftovers to.
        if let Some(pid) = session.pid().await {
            let owner = live.meta.lock().await.catalog_ref();
            self.processes
                .set_owner(&owner.id, Some((&owner.workspace_id, pid)))
                .await;
            let mut meta = live.meta.lock().await;
            if meta.agent_pid != Some(pid) {
                meta.agent_pid = Some(pid);
                live.checkpoint_meta(&mut meta)?;
            }
        }
        live.stop_pump().await?;
        live.pump_stop.send_replace(false);
        *live.agent.lock().await = Some(Arc::from(session));
        let pump = tokio::spawn(pump_events(
            live.clone(),
            receiver,
            self.processes.clone(),
            self.diagnostics.clone(),
        ));
        *live.pump.lock().await = Some(pump);
        Ok(())
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<()> {
        let live = self.live(session_id).await?;
        inbox::pause_delivery(&live).await?;
        let _interaction = live.interaction_lock.lock().await;
        // Fieldless clients retain their historical stop-waiting contract.
        // A durable-input PM instead preserves the Human card during a stop.
        let provider_interaction = {
            let meta = live.meta.lock().await;
            meta.pending_permission
                .as_ref()
                .is_some_and(|request| request.kind == PermissionRequestKind::ProviderConfiguration)
                || meta.human_continuation.as_ref().is_some_and(|decision| {
                    !decision.completed
                        && decision.request.kind == PermissionRequestKind::ProviderConfiguration
                })
        };
        if provider_interaction || live.meta.lock().await.inbox.entries.is_empty() {
            let had_interaction = live.meta.lock().await.has_pending_interaction();
            if had_interaction {
                cancel_human_continuation(&live).await?;
                let owner = live.execution.lock().await;
                if owner.is_none() {
                    live.commit_round_outcome(Settling::Kernel, RoundOutcome::Canceled)
                        .await?;
                    live.change_status(SessionStatus::Idle).await;
                    return Ok(());
                }
            }
        }
        self.interrupt_execution(&live).await
    }

    fn host_form_payloads(&self, agent_id: &str) -> bool {
        self.registry
            .get(agent_id)
            .is_none_or(|adapter| adapter.host_form_payloads())
    }

    /// §6.4: a built-in Skill this text names, pointed at once per session.
    async fn skill_reminder(&self, live: &Live, text: &str, host_paths: bool) -> Option<String> {
        let root = self.skills_dir.as_deref()?;
        let mut reminded = live.reminded_skills.lock().await;
        crate::skills::mention_reminder(root, text, &mut reminded, host_paths)
    }

    async fn interrupt_execution(&self, live: &Arc<Live>) -> Result<()> {
        let mut owner = live.execution.lock().await;
        let Some(execution) = owner.as_mut() else {
            return Ok(());
        };
        if execution.phase == ExecutionPhase::Starting {
            execution.cancel.send_replace(true);
            return Ok(());
        }
        if execution.phase == ExecutionPhase::Stopping {
            return Ok(());
        }
        execution.phase = ExecutionPhase::Stopping;
        let execution = execution.clone();
        // Captured before any external await. The archival round may continue
        // later, but this task can only retire this one execution.
        let agent = live.agent().await;
        drop(owner);
        let task_live = live.clone();
        live.cleanup.spawn(async move {
            if let Some(agent) = agent {
                let mut terminal = execution.terminal.subscribe();
                let _ = tokio::time::timeout(INTERRUPT_ASK, agent.interrupt()).await;
                let _ = tokio::time::timeout(INTERRUPT_GRACE, terminal.wait_for(|seen| *seen)).await;
            }
            if let Err(error) = retire_execution(&task_live, execution.id, None, false).await {
                tracing::error!(execution = execution.id, %error, "could not retire interrupted execution");
            }
        });
        Ok(())
    }

    /// What this session's agent says it offers, for checking a choice against
    /// when there is no process to ask.
    ///
    /// Before the first prompt there is no agent running — the ordinary case, not
    /// an edge one — and without this a value nobody ever offered was stored, and
    /// then announced, as if it had taken.
    async fn offered(&self, live: &Arc<Live>, providers: &ProviderMap) -> Result<Catalog> {
        let agent_id = live.meta.lock().await.agent_id.clone();
        let adapter = self.registry.require(&agent_id)?;
        Ok(adapter.catalog(providers).await)
    }

    pub(crate) async fn drafts(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<Vec<SessionDraftRow>> {
        let (_, meta) = self.session_metadata(session_id, bound).await?;
        require_openable(&meta)?;
        meta.drafts
            .iter()
            .map(|draft| {
                Ok(SessionDraftRow {
                    draft: draft.clone(),
                    version: object_version(draft)?,
                })
            })
            .collect()
    }

    pub(crate) async fn edit_drafts(
        &self,
        session_id: &str,
        change: SessionDraftEdit,
    ) -> Result<()> {
        let live = self.live(session_id).await?;
        let edit = |known: &SessionMeta, _: &SessionMeta, next: &mut SessionMeta| match change {
            SessionDraftEdit::Save {
                draft,
                version,
                name_session,
            } => {
                ensure!(!draft.id.trim().is_empty(), "draft ids must be non-empty");
                ensure!(
                    !draft.text.trim().is_empty() || !draft.attachments.is_empty(),
                    "a draft needs text or an attachment"
                );
                if let Some(existing) = next.drafts.iter_mut().find(|row| row.id == draft.id) {
                    if *existing == draft {
                        return Ok(false);
                    }
                    if version.as_deref() != Some(object_version(existing)?.as_str()) {
                        return Err(DraftConflict.into());
                    }
                    *existing = draft;
                    return Ok(true);
                }
                ensure!(version.is_none(), DraftConflict);
                ensure!(next.drafts.len() < 5, "每个会话最多保存 5 条草稿");
                next.drafts.push(draft);
                if name_session
                    && (known.title.is_none() || known.title == draft_title(&known.drafts))
                {
                    if let Some(title) = draft_title(&next.drafts) {
                        next.title = Some(title);
                        next.title_locked = true;
                    }
                }
                Ok(true)
            }
            SessionDraftEdit::Remove { versions } => {
                for (id, version) in versions {
                    if let Some(index) = next.drafts.iter().position(|draft| draft.id == id) {
                        if object_version(&next.drafts[index])? != version {
                            return Err(DraftConflict.into());
                        }
                        next.drafts.remove(index);
                    }
                }
                Ok(next.drafts.len() != known.drafts.len())
            }
        };
        live.edit_user_meta(|| Some(now_ms()), edit).await.map(drop)
    }

    pub(crate) async fn preview_annotations(
        &self,
        session_id: &str,
        bound: Option<&CatalogSessionRef>,
    ) -> Result<genehub_proto::PreviewReviewDraft> {
        let (_, meta) = self.session_metadata(session_id, bound).await?;
        require_openable(&meta)?;
        let dir = self.store.session_dir(&meta.workspace_id, &meta.id)?;
        super::preview_review::read_draft(&dir)
    }

    pub(crate) async fn edit_preview_annotations(
        &self,
        workspaces: Option<&crate::workspace::Workspaces>,
        session_id: &str,
        change: genehub_proto::PreviewAnnotationEdit,
    ) -> Result<()> {
        use genehub_proto::PreviewAnnotationEdit::*;
        if let Upsert { annotation, .. } = &change {
            super::preview_review::validate_shape(annotation)?;
        }
        let live = self.live(session_id).await?;
        match change {
            Upsert {
                annotation,
                expected_revision,
            } => {
                let workspace_id = live.meta.lock().await.workspace_id.clone();
                let root = self.store.workspace_root(&workspace_id)?;
                let preview = open_annotation_source(
                    workspaces,
                    &workspace_id,
                    &root,
                    &annotation.source.relative_path,
                )
                .await
                .map_err(|error| anyhow!("无法核对预览源文件：{error}"))?;
                anyhow::ensure!(
                    preview.metadata.version == annotation.source.content_version,
                    "源文件版本已变化，请重新打开预览后再批注"
                );
                super::preview_review::ensure_kind(&annotation, preview.metadata.kind)?;
                let (_metadata, mut source, _) = preview.into_parts();
                self.commit_preview_edit(&live, |meta, dir, stored| {
                    anyhow::ensure!(
                        meta.workspace_id == workspace_id,
                        "工作区已变化，请重新打开预览后再批注"
                    );
                    let changed = super::preview_review::apply_upsert(
                        stored,
                        *annotation,
                        expected_revision,
                        now_ms(),
                        |stored, annotation| {
                            super::preview_review::ensure_image_snapshot(
                                dir,
                                &meta.id,
                                annotation,
                                &mut source,
                                stored,
                            )
                        },
                    )?;
                    Ok((changed, Vec::new()))
                })
                .await
            }
            Remove {
                ids,
                expected_revision,
            } => {
                self.commit_preview_edit(&live, |_meta, _dir, stored| {
                    super::preview_review::apply_remove(stored, &ids, expected_revision, now_ms())
                })
                .await
            }
        }
    }

    async fn commit_preview_edit(
        &self,
        live: &Live,
        apply: impl FnOnce(
            &SessionMeta,
            &Path,
            &mut super::preview_review::StoredReview,
        ) -> Result<(bool, Vec<PathBuf>)>,
    ) -> Result<()> {
        let meta = live.meta.lock().await;
        let dir = self.store.session_dir(&meta.workspace_id, &meta.id)?;
        let mut stored = super::preview_review::load(&dir)?;
        let (changed, released) = apply(&meta, &dir, &mut stored)?;
        if changed {
            live.projection
                .commit_confirmed(|| super::preview_review::save(&dir, &stored), |_| {})?;
            for relative in released {
                let path = dir.join(relative);
                if let Err(error) = std::fs::remove_file(&path) {
                    tracing::warn!(%error, path = %path.display(),
                        "could not remove an unused preview annotation image");
                }
            }
        }
        Ok(())
    }

    /// Rebinds one durable GeneHub Session to a different Agent-native
    /// context. The visible timeline and Session id remain unchanged; the next
    /// user message carries a bounded reconstruction of all completed history.
    pub async fn switch_agent(
        &self,
        session_id: &str,
        target: SessionAgentTarget,
        providers: &ProviderMap,
    ) -> Result<SessionSummary> {
        self.switch_agent_with_routing(session_id, target, providers, None)
            .await
    }

    pub(crate) async fn switch_agent_routed(
        &self,
        session_id: &str,
        target: SessionAgentTarget,
        providers: &ProviderMap,
        routing_tags: Vec<String>,
        media_tags: Vec<String>,
    ) -> Result<SessionSummary> {
        self.switch_agent_with_routing(
            session_id,
            target,
            providers,
            Some((routing_tags, media_tags)),
        )
        .await
    }

    async fn switch_agent_with_routing(
        &self,
        session_id: &str,
        target: SessionAgentTarget,
        providers: &ProviderMap,
        routing: Option<(Vec<String>, Vec<String>)>,
    ) -> Result<SessionSummary> {
        let live = self.live(session_id).await?;
        let _interaction = live.interaction_lock.lock().await;
        let _retirement = live.retirement.lock().await;

        {
            let mut execution = live.execution.lock().await;
            live.retry_execution_save(&mut execution).await?;
            if execution.is_some() {
                bail!("wait for the current Agent turn to finish before switching Agent");
            }
        }
        let status = live.status().await;
        if !matches!(status, SessionStatus::Idle | SessionStatus::Failed) {
            bail!("this Session cannot switch Agent while it is {status:?}");
        }

        let source_meta = live.meta.lock().await.clone();
        anyhow::ensure!(
            !source_meta.history_only,
            "this is retired execution history; fork to continue"
        );
        if source_meta
            .imported
            .as_ref()
            .is_some_and(|imported| imported.continuation == ImportContinuation::ReadOnly)
        {
            bail!("this imported conversation is read-only and cannot switch Agent");
        }
        let (tag_routing, routing_tags, media_tags) = match routing {
            Some((routing_tags, media_tags)) => (true, routing_tags, media_tags),
            None => (false, Vec::new(), source_meta.media_tags.clone()),
        };
        let same_runtime = source_meta.agent_target() == target;
        if same_runtime
            && source_meta.tag_routing == tag_routing
            && source_meta.routing_tags == routing_tags
            && source_meta.media_tags == media_tags
        {
            return Ok(source_meta.summary(status));
        }
        let mut next = source_meta.clone();
        next.tag_routing = tag_routing;
        next.routing_tags = routing_tags;
        next.media_tags = media_tags;
        // Keep the Agent-native context when only the routing intent changed.
        if same_runtime {
            return live.commit_agent_binding(next, status, None, None).await;
        }

        let adapter = self.registry.require(&target.agent_id)?;
        require_available_agent(adapter.as_ref(), &target.agent_id).await?;
        let catalog = adapter.catalog(providers).await;
        next.set_agent_target(target.clone());
        if normalize_runtime_selection(&mut next, &catalog) {
            bail!("the selected Agent runtime is no longer available; refresh the Agent list");
        }

        let window = seed_window(
            &catalog,
            [target.model_id.as_deref(), catalog.default_model.as_deref()],
        );
        let (target_seed, _) = live
            .binding_seed(
                &source_meta,
                &target.agent_id,
                target.model_id.as_deref(),
                window,
            )
            .await?;

        // Stop the event pump before closing the old process so its channel
        // closure cannot be mistaken for a failed turn after the new binding
        // has been committed.
        live.stop_pump().await?;
        close_current_agent(&live).await?;

        live.commit_agent_binding(next, status, Some(target), target_seed)
            .await
            .context("persisting the new Agent binding")
    }

    /// Apply an accepted selection to durable metadata before announcing it.
    /// A running Agent can refuse its native controls. For an idle Session
    /// the catalog supplies the allowable selections before first prompt.
    pub async fn configure_runtime(
        &self,
        session_id: &str,
        change: SessionRuntimeChange,
        providers: &ProviderMap,
    ) -> Result<SessionSummary> {
        use SessionRuntimeChange::*;
        let live = self.live(session_id).await?;
        if matches!(change, Mode { .. }) {
            ensure!(
                !live.has_pending_permission().await,
                "answer or cancel the pending Agent interaction before changing mode"
            );
        }
        let agent = live.agent().await;
        let catalog = if matches!(change, Mode { .. }) && agent.is_some() {
            None
        } else {
            Some(self.offered(&live, providers).await?)
        };
        let offered = || catalog.as_ref().expect("catalog required for this control");
        let event = match change {
            Model { model_id } => {
                listed(
                    "model",
                    &model_id,
                    offered().models.iter().map(|model| model.id.as_str()),
                )?;
                if let Some(agent) = &agent {
                    agent.set_model(&model_id).await?;
                }
                SessionEvent::ModelChanged { model_id }
            }
            Mode { mode_id } => {
                if let Some(agent) = &agent {
                    agent.set_mode(&mode_id).await?;
                } else {
                    listed(
                        "mode",
                        &mode_id,
                        offered().modes.iter().map(|mode| mode.id.as_str()),
                    )?;
                }
                SessionEvent::ModeChanged { mode_id }
            }
            Effort { effort_id } => {
                let current = live.meta.lock().await.model_id.clone();
                let model = current
                    .as_deref()
                    .or(offered().default_model.as_deref())
                    .and_then(|id| offered().models.iter().find(|model| model.id == id));
                let models = model.map(std::slice::from_ref).unwrap_or(&offered().models);
                listed(
                    "effort level",
                    &effort_id,
                    models
                        .iter()
                        .flat_map(|model| model.efforts.iter().map(String::as_str)),
                )?;
                if let Some(agent) = &agent {
                    agent.set_effort(&effort_id).await?;
                }
                SessionEvent::EffortChanged { effort_id }
            }
            Fast { fast } => {
                let meta = live.meta.lock().await;
                let adapter = self.registry.require(&meta.agent_id)?;
                ensure!(
                    !fast || adapter.capabilities().set_fast,
                    "the {} agent does not support fast mode",
                    adapter.label()
                );
                if let Some(model) = offered()
                    .models
                    .iter()
                    .find(|m| Some(m.id.as_str()) == meta.model_id.as_deref())
                {
                    ensure!(
                        !fast || model.supports_fast,
                        "the selected model '{}' does not support fast mode",
                        model.id
                    );
                }
                drop(meta);
                if let Some(agent) = &agent {
                    agent.set_fast(fast).await?;
                }
                SessionEvent::FastChanged { fast }
            }
            Axis { axis_id, value_id } => {
                let axis = offered()
                    .runtime_axes
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .find(|axis| axis.id == axis_id)
                    .ok_or_else(|| anyhow!("agent did not offer runtime axis '{axis_id}'"))?;
                listed(
                    &format!("value for {}", axis.label),
                    &value_id,
                    axis.values.iter().map(|value| value.id.as_str()),
                )?;
                if let Some(agent) = &agent {
                    agent.set_runtime_axis(&axis_id, &value_id).await?;
                }
                SessionEvent::RuntimeAxisChanged { axis_id, value_id }
            }
        };
        let confirmed = live
            .confirm_runtime(&event, catalog.as_ref(), Some(now_ms()))
            .await?;
        Ok(self.project_summary(&confirmed, Some(&live)).await)
    }

    pub async fn respond_permission(
        &self,
        session_id: &str,
        request_id: &str,
        outcome: PermissionOutcome,
        providers: &ProviderMap,
    ) -> Result<()> {
        let live = self.live(session_id).await?;
        let _interaction = live.interaction_lock.lock().await;
        let previous = live.meta.lock().await.human_continuation.clone();
        if let Some(previous) = previous {
            if previous.request.id == request_id {
                if previous.outcome != outcome
                    && !(is_expired_plan_refresh(&previous.outcome)
                        && is_plan_approval_selection(&previous.request, &outcome))
                {
                    bail!("this interaction already has a different Human decision");
                }
                self.record_human_response(&live, &previous).await?;
                if !previous.completed && live.status().await == SessionStatus::Failed {
                    live.edit_meta(|next| {
                        next.inbox.paused = false;
                        next.inbox.error = None;
                    })
                    .await?;
                    live.continuation_dispatched.store(false, Ordering::SeqCst);
                    live.execution_facts.lock().await.status = SessionStatus::Waiting;
                }
                return Ok(());
            }
        }
        let request = live
            .execution_facts
            .lock()
            .await
            .pending
            .iter()
            .find(|request| request.id == request_id)
            .cloned()
            .ok_or_else(|| anyhow!("no pending interaction called '{request_id}'"))?;

        let deferred = matches!(
            request.kind,
            PermissionRequestKind::PlanApproval
                | PermissionRequestKind::Question
                | PermissionRequestKind::ProviderConfiguration
        ) || !live.meta.lock().await.inbox.entries.is_empty();
        let decision = HumanContinuation {
            request,
            outcome: outcome.clone(),
            decided_at_ms: now_ms(),
            grant_recorded: false,
            completed: false,
        };
        // Record the validated answer before clearing the pending interaction.
        let continuation = continuation_for(&decision.request, &outcome)?;
        self.record_human_response(&live, &decision).await?;
        let resolved = SessionEvent::PermissionResolved {
            request_id: request_id.into(),
            outcome,
        };
        if deferred {
            live.edit_meta(|next| {
                if continuation.is_none() {
                    for entry in &mut next.inbox.entries {
                        if entry.state == "sent" {
                            entry.state = "handled".into();
                        }
                    }
                }
                next.format = SESSION_FORMAT;
                next.human_continuation = Some(decision);
                next.pending_permission = None;
            })
            .await?;
            live.continuation_dispatched.store(false, Ordering::SeqCst);
            live.apply_update(resolved).await;
            if live.execution.lock().await.is_none() {
                live.change_status(SessionStatus::Waiting).await;
            }
            tracing::info!(
                event = "human_continuation_queued",
                session = session_id,
                request = request_id
            );
            return Ok(());
        }

        let canceled = continuation.is_none();
        if let Some(continuation) = continuation {
            self.continue_after_human_response(&live, providers, continuation, None)
                .await?;
        }
        let _owner = live.execution.lock().await;
        if canceled {
            live.commit_round_outcome(Settling::Kernel, RoundOutcome::Canceled)
                .await?;
        }
        live.edit_meta(|meta| {
            meta.pending_permission = None;
            meta.updated_at_ms = now_ms();
        })
        .await?;
        live.apply_update(resolved).await;
        if live.status().await == SessionStatus::Idle {
            live.publish(SessionEvent::SessionStatusChanged {
                status: SessionStatus::Idle,
            })
            .await;
        }
        Ok(())
    }

    /// Decisions are conversation history as well as execution obligations.
    /// The stable item id repairs an interrupted append and deduplicates an
    /// ACK retry. This item is never admitted into the input queue.
    async fn record_human_response(
        &self,
        live: &Arc<Live>,
        decision: &HumanContinuation,
    ) -> Result<()> {
        let request = &decision.request;
        let body = match &decision.outcome {
            PermissionOutcome::Answered { .. } => {
                question_answer(request, &decision.outcome)?.unwrap_or_default()
            }
            PermissionOutcome::Selected { .. } if request.options.is_empty() => {
                question_answer(request, &decision.outcome)?.unwrap_or_default()
            }
            PermissionOutcome::Selected { .. } => selected_option(request, &decision.outcome)?
                .map(|option| option.label.clone())
                .unwrap_or_default(),
            PermissionOutcome::Canceled => "已取消".into(),
            PermissionOutcome::TimedOut { .. } => "确认已过期".into(),
        };
        let item = TimelineItem::UserMessage {
            id: format!("u_answer_{:x}", Sha256::digest(request.id.as_bytes())),
            text: format!("回答「{}」\n{}", request.title, body),
            attachments: Vec::new(),
            origin: None,
        };
        let (workspace, session) = {
            let meta = live.meta.lock().await;
            (meta.workspace_id.clone(), meta.id.clone())
        };
        self.store
            .confirm_chat_item(&workspace, &session, &item, None, || {})?;
        let missing = live.items.get(item.id()).is_none();
        if missing {
            let event = SessionEvent::Item {
                turn_id: String::new(),
                item,
            };
            live.apply_update(event).await;
        }
        Ok(())
    }

    /// Resume a persisted native session with a new adapter turn in the same round.
    async fn continue_after_human_response(
        &self,
        live: &Arc<Live>,
        providers: &ProviderMap,
        continuation: Continuation,
        human_request_id: Option<String>,
    ) -> Result<bool> {
        let workspace_id = live.meta.lock().await.workspace_id.clone();
        self.refuse_if_terminated(&workspace_id).await?;
        let claim = live.claim_execution(true, None, human_request_id).await?;
        let execution_id = claim.id;
        let continue_turn = async {
            self.ensure_started_with_permission(live, providers, continuation.elevated)
                .await?;
            let agent = live
                .agent()
                .await
                .ok_or_else(|| anyhow!("the resumed session has no agent"))?;
            let turn_id = agent
                .send(PromptInput {
                    text: continuation.prompt,
                    attachments: Vec::new(),
                })
                .await?;
            let mut owner = live.execution.lock().await;
            let current = owner
                .as_mut()
                .filter(|current| current.id == execution_id)
                .ok_or_else(|| anyhow!("this continuation no longer owns the session"))?;
            live.continue_round(&turn_id).await;
            if let Some(record) = live
                .active_round
                .lock()
                .await
                .as_ref()
                .map(|round| round.record.clone())
            {
                live.record_round(record).await?;
            }
            current.turn_id = Some(turn_id);
            current.phase = ExecutionPhase::Running;
            current.ready.send_replace(true);
            Ok::<_, anyhow::Error>(())
        };
        claim
            .run(
                continue_turn,
                "continuation stopped during handover",
                || "continuation handover timed out; delivery may be unknown".into(),
            )
            .await
            .map(|()| true)
    }

    /// Persist and stop before exposing the Human card. The CLI is a submission,
    /// never a waiter or an approval result channel.
    pub(crate) async fn request_conversation_question(
        &self,
        session_id: &str,
        request: PermissionRequest,
    ) -> Result<()> {
        let label = |s: &str| !s.trim().is_empty() && s.chars().count() <= 200;
        anyhow::ensure!(
            label(&request.id) && label(&request.title),
            "问题标识或标题不合规"
        );
        let questions = request.questions.as_deref().unwrap_or_default();
        anyhow::ensure!(
            !questions.is_empty() && questions.len() <= 8,
            "需要1到8个问题"
        );
        let mut ids = std::collections::BTreeSet::new();
        for question in questions {
            anyhow::ensure!(
                label(&question.id) && ids.insert(&question.id),
                "问题标识无效或重复"
            );
            anyhow::ensure!(
                !question.prompt.trim().is_empty() && question.prompt.chars().count() <= 2048,
                "问题内容不合规"
            );
            anyhow::ensure!(
                question.options.len() <= 8
                    && (question.allow_freeform || !question.options.is_empty()),
                "问题没有可用的回答方式"
            );
            let mut options = std::collections::BTreeSet::new();
            for option in &question.options {
                anyhow::ensure!(
                    label(&option.id) && label(&option.label) && options.insert(&option.id),
                    "问题选项无效或重复"
                );
            }
        }
        self.request_question(session_id, request, true).await
    }

    async fn request_question(
        &self,
        session_id: &str,
        request: PermissionRequest,
        require_running: bool,
    ) -> Result<()> {
        if !matches!(
            request.kind,
            PermissionRequestKind::Question | PermissionRequestKind::ProviderConfiguration
        ) {
            bail!("expected a Human question or provider configuration");
        }
        let live = self.live(session_id).await?;
        let _interaction = live.interaction_lock.lock().await;
        {
            let facts = live.execution_facts.lock().await;
            if let Some(existing) = facts.pending.iter().find(|item| item.id == request.id) {
                anyhow::ensure!(*existing == request, "同一请求标识不能改写问题");
                return Ok(());
            }
            if !facts.pending.is_empty() {
                bail!("answer the current Human interaction before asking another question");
            }
        }
        {
            let meta = live.meta.lock().await;
            if let Some(decision) = meta
                .human_continuation
                .as_ref()
                .filter(|decision| decision.request.id == request.id)
            {
                anyhow::ensure!(decision.request == request, "同一请求标识不能改写问题");
                return Ok(());
            }
        }
        if require_running && live.execution.lock().await.is_none() {
            bail!("只能在当前执行中发起会话提问");
        }
        if let Err(error) = stop_agent_for_interaction(&live, &request).await {
            let message = format!("{error:#}");
            fail_human_pause(&live, error).await;
            return Err(anyhow!(message));
        }
        live.stop_pump().await?;
        let mut owner = live.execution.lock().await;
        if let Some(turn_id) = owner
            .as_ref()
            .and_then(|execution| execution.turn_id.clone())
        {
            live.publish(SessionEvent::TurnCanceled { turn_id }).await;
        }
        live.finish_execution(
            &mut owner,
            SessionEvent::PermissionRequested { request },
            false,
        )
        .await?;
        Ok(())
    }

    /// Called under the interaction lock by either delivery path. Authority is
    /// recorded once; a chat input can carry an already accepted decision, but
    /// can never synthesize one from a pending card.
    async fn prepare_human_delivery(
        &self,
        live: &Arc<Live>,
    ) -> Result<Option<(String, Continuation)>> {
        let Some(mut decision) = live
            .meta
            .lock()
            .await
            .human_continuation
            .clone()
            .filter(|decision| !decision.completed)
        else {
            return Ok(None);
        };
        if !decision.grant_recorded {
            decision.grant_recorded = true;
            live.edit_meta(|next| next.human_continuation = Some(decision.clone()))
                .await?;
        }
        if let Some(continuation) = continuation_for(&decision.request, &decision.outcome)? {
            Ok(Some((decision.request.id, continuation)))
        } else {
            let _owner = live.execution.lock().await;
            live.commit_round_outcome(Settling::Kernel, RoundOutcome::Canceled)
                .await?;
            finish_human_continuation(live, &decision.request.id).await?;
            live.execution_facts.lock().await.status = SessionStatus::Idle;
            Ok(None)
        }
    }

    /// Called by the same per-Session dispatcher as accepted chat inputs.
    async fn deliver_human_continuation(&self, live: &Arc<Live>, providers: &ProviderMap) {
        let Ok(_interaction) = live.interaction_lock.try_lock() else {
            return;
        };
        let status = live.status().await;
        if status == SessionStatus::Closed || live.execution.lock().await.is_some() {
            return;
        }
        // The common input batch includes the accepted decision. Starting
        // a separate continuation here would starve or repeatedly preempt it.
        let decision = {
            let meta = live.meta.lock().await;
            if meta.inbox.paused
                || meta
                    .inbox
                    .entries
                    .iter()
                    .any(|entry| matches!(entry.state.as_str(), "queued" | "sent"))
            {
                return;
            }
            meta.human_continuation
                .as_ref()
                .filter(|decision| !decision.completed)
                .cloned()
        };
        let Some(decision) = decision else {
            return;
        };
        if live.continuation_dispatched.swap(true, Ordering::SeqCst) {
            return;
        }
        let result: Result<()> = async {
            if let Some((request_id, continuation)) = self.prepare_human_delivery(live).await? {
                self.continue_after_human_response(live, providers, continuation, Some(request_id))
                    .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let id = live.meta.lock().await.id.clone();
            tracing::error!(event = "human_continuation_failed", session = %id, request = %decision.request.id, %error);
            // No hot retry loop, no lost decision. A restart retries the
            // durable obligation; the failure remains visible meanwhile.
            live.change_status(SessionStatus::Failed).await;
            let event = SessionEvent::Item {
                turn_id: String::new(),
                item: TimelineItem::Error {
                    id: format!("approval-resume-{}", decision.request.id),
                    message: format!(
                        "授权结果已保存，继续执行失败：{error:#}。请重启 daemon 后重试恢复。"
                    ),
                },
            };
            live.apply_update(event).await;
            if let Err(save_error) = flush_turn(live, false).await {
                tracing::error!(%save_error, "could not persist continuation failure");
            }
        }
    }

    pub(crate) async fn apply_provider_confirmation<T>(
        &self,
        session_id: &str,
        request_id: &str,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let live = self.live(session_id).await?;
        let _interaction = live.interaction_lock.lock().await;
        anyhow::ensure!(
            !live.closing.load(Ordering::SeqCst),
            "original Session is closing"
        );
        anyhow::ensure!(
            !live.meta.lock().await.inbox.paused,
            "original Session was explicitly stopped; submit a new goal before configuring it"
        );
        anyhow::ensure!(
            live.execution_facts
                .lock()
                .await
                .pending
                .iter()
                .any(|request| request.id == request_id
                    && request.kind == PermissionRequestKind::ProviderConfiguration),
            "original Session stopped or no longer holds this configuration request"
        );
        operation.await
    }

    pub(crate) async fn provider_operation_path(
        &self,
        session_id: &str,
        action_id: &str,
    ) -> Result<std::path::PathBuf> {
        let live = self.live(session_id).await?;
        let meta = live.meta.lock().await;
        Ok(self
            .store
            .session_dir(&meta.workspace_id, &meta.id)?
            .join("provider-operations")
            .join(format!("{action_id}.json")))
    }

    pub(crate) async fn request_provider_configuration(
        &self,
        session_id: &str,
        request: PermissionRequest,
    ) -> Result<()> {
        self.request_question(session_id, request, false).await
    }

    pub(crate) async fn pending_questions(
        &self,
        session_id: &str,
    ) -> Result<Vec<PermissionRequest>> {
        let live = self.live(session_id).await?;
        let facts = live.execution_facts.lock().await;
        Ok(facts.pending.iter().take(16).cloned().collect())
    }

    pub async fn pending_permission_kind(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<PermissionRequestKind>> {
        let live = self.live(session_id).await?;
        let kind = live
            .execution_facts
            .lock()
            .await
            .pending
            .iter()
            .find(|request| request.id == request_id)
            .map(|request| request.kind);
        let answer = kind.or(live
            .meta
            .lock()
            .await
            .human_continuation
            .as_ref()
            .filter(|c| c.request.id == request_id)
            .map(|c| c.request.kind));
        Ok(answer)
    }

    pub async fn update_meta(
        &self,
        session_id: &str,
        patch: SessionMetaPatch,
    ) -> Result<SessionSummary> {
        let title = patch
            .title
            .map(|title| {
                normalize_session_title(&title).ok_or_else(|| anyhow!("a session needs a name"))
            })
            .transpose()?;
        let description = patch
            .text
            .as_deref()
            .map(super::store::normalize_session_description)
            .transpose()
            .map_err(|error| anyhow!("invalid session description: {error}"))?;
        let live = self.live(session_id).await?;
        let edit = |known: &SessionMeta, _: &SessionMeta, next: &mut SessionMeta| {
            if patch.add.is_some() || patch.remove.is_some() {
                next.labels = super::store::apply_session_labels(
                    &next.labels,
                    patch.add.as_deref().unwrap_or_default(),
                    patch.remove.as_deref().unwrap_or_default(),
                )
                .map_err(|error| anyhow!("invalid session label: {error}"))?;
            }
            if let Some(description) = description {
                next.description = description;
            }
            if let Some(title) = title {
                next.title = Some(title);
                next.title_locked = true;
            }
            next.archived = patch.archived.unwrap_or(next.archived);
            Ok(known.title != next.title
                || known.title_locked != next.title_locked
                || known.archived != next.archived
                || known.labels != next.labels
                || known.description != next.description)
        };
        let meta = live.edit_user_meta(|| Some(now_ms()), edit).await?;
        let status = live.status().await;
        Ok(meta.summary(status))
    }

    /// Erases a session: timeline, metadata and scratch space.
    ///
    /// Deleting one that is already gone succeeds. The caller asked for it not
    /// to exist, and it does not — reporting that as a failure would only make
    /// two clients deleting the same row look broken.
    pub async fn delete(&self, session_id: &str) -> Result<()> {
        // Keep the session addressable until its files are actually gone. A
        // cleanup failure then leaves a consistent, retryable row instead of
        // an entry that vanished from the UI but still exists on disk.
        let live = self.sessions.read().await.get(session_id).cloned();
        let workspace_id = match &live {
            Some(live) => Some(live.meta.lock().await.workspace_id.clone()),
            None => self
                .store
                .find_meta_latest(session_id)
                .await
                .map(|meta| meta.workspace_id),
        };
        // Stopped before the files go. An agent still running would keep
        // appending to a timeline we just removed, and the session would
        // reappear a moment after being deleted.
        if let Some(live) = live {
            inbox::pause_delivery(&live).await?;
            let _interaction = live.interaction_lock.lock().await;
            cancel_human_continuation(&live).await?;
            self.end_what_it_left(session_id).await;
            live.shutdown().await?;
        }
        self.processes.set_owner(session_id, None).await;
        let Some(workspace_id) = workspace_id else {
            return Ok(());
        };
        self.store.delete(&workspace_id, session_id)?;
        // Anything that read the session between the removal above and the tombstone (a script
        // polling it, say) rehydrated it from the files that were still there, and that copy
        // would otherwise answer for a deleted session until the daemon restarted. A reader
        // arriving after the tombstone finds nothing to rehydrate, so this closes the window.
        self.sessions.write().await.remove(session_id);
        Ok(())
    }

    pub async fn close(&self, session_id: &str) -> Result<()> {
        let live = match self.sessions.read().await.get(session_id).cloned() {
            Some(live) => live,
            None => return Ok(()),
        };
        inbox::pause_delivery(&live).await?;
        let _interaction = live.interaction_lock.lock().await;
        cancel_human_continuation(&live).await?;
        let saved = live
            .meta
            .lock()
            .await
            .execution_cleanup
            .clone()
            .filter(|receipt| !receipt.completed);
        let mut receipt = match saved {
            Some(receipt) => receipt,
            None => {
                let receipt = self.processes.prepare_cleanup(session_id).await;
                live.edit_meta(|next| next.execution_cleanup = Some(receipt.clone()))
                    .await?;
                receipt
            }
        };
        // Still stop the owned adapter when observation fails. The persisted
        // receipt keeps uncertainty visible across retries and daemon restart.
        if let Err(error) = self.processes.stop_all_checked(session_id).await {
            tracing::warn!(session = session_id, %error, "descendant cleanup needs verification");
        }
        live.shutdown().await?;
        self.processes.verify_cleanup(&receipt).await?;
        receipt.completed = true;
        live.edit_meta(|next| next.execution_cleanup = Some(receipt))
            .await?;
        self.sessions.write().await.remove(session_id);
        self.processes.set_owner(session_id, None).await;
        Ok(())
    }

    /// Ends the processes a session left running, before the agent that
    /// answers for them goes away.
    ///
    /// Killing the agent stops its process group, which is most of what it
    /// started — but not a process that started a session of its own, and
    /// those are exactly the ones long enough lived to still be here. Left
    /// alone they would keep running with nothing left that knows whose they
    /// were: not listed, not stoppable, just a held port. So they are ended
    /// here, while the agent is still alive to identify them.
    ///
    /// Before, not after, for that reason: once the agent is gone the
    /// descendants are reparented and there is no longer any way to tell they
    /// were ever this session's.
    async fn end_what_it_left(&self, session_id: &str) {
        let ended = self.processes.stop_all(session_id).await;
        if ended > 0 {
            tracing::info!(session = %session_id, count = ended, "ended what the session left running");
        }
    }

    /// Fence delivery before the daemon concurrently stops Registry processes.
    /// Their terminal events are shutdown, not a new Human pause or crash.
    pub(crate) async fn prepare_shutdown(&self) {
        for live in self.sessions.read().await.values() {
            live.closing.store(true, Ordering::SeqCst);
        }
    }

    /// Stops every agent process. Called on daemon shutdown so no orphan
    /// children survive the tray exiting.
    pub async fn shutdown(&self) {
        let sessions: Vec<(String, Arc<Live>)> = self.sessions.write().await.drain().collect();
        // The host has its own exit budget. Bound the whole drain instead of
        // letting one wedged Agent multiply its per-step timeouts.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let total = sessions.len();
        let ids: Vec<String> = sessions.iter().map(|(id, _)| id.clone()).collect();
        // One census for every session, before any Agent closes: detached
        // tools are still attributable here. Same-group tools are killed by
        // each Agent's own close, so they are deliberately left to it.
        let detached = tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            self.processes.stop_detached_for(&ids),
        )
        .await
        .unwrap_or(0);
        if detached > 0 {
            tracing::info!(
                count = detached,
                "ended detached processes before stopping Agents"
            );
        }
        let mut abandoned: Vec<String> = Vec::new();
        let mut index = 0;
        while index < sessions.len() {
            let (session_id, live) = &sessions[index];
            if tokio::time::Instant::now() >= deadline {
                tracing::error!(
                    sessions = total,
                    "daemon shutdown deadline reached; remaining sessions are abandoned"
                );
                abandoned.extend(sessions[index..].iter().map(|(id, _)| id.clone()));
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, live.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(session = %session_id, %error, "session shutdown did not complete");
                    abandoned.push(session_id.clone());
                }
                Err(_) => {
                    tracing::error!(
                        session = %session_id,
                        "daemon shutdown deadline reached inside a session; it was abandoned"
                    );
                    abandoned.extend(sessions[index..].iter().map(|(id, _)| id.clone()));
                    break;
                }
            }
            index += 1;
        }
        if !abandoned.is_empty() {
            // Their Agents were dropped without finishing their abort path;
            // a plain kill_on_drop would stop only the leader. Take the whole
            // watched group down so the host does not leave a tree behind.
            // Five seconds on top of the 30s drain is the hard ceiling.
            match tokio::time::timeout(
                Duration::from_secs(5),
                self.processes.kill_watched_groups(&abandoned),
            )
            .await
            {
                Ok(stopped) => tracing::warn!(
                    stopped,
                    abandoned = abandoned.len(),
                    "forced shutdown ended watched groups"
                ),
                Err(_) => tracing::error!(
                    abandoned = abandoned.len(),
                    "forced group kill exceeded its 5s budget"
                ),
            }
        }
    }
}

async fn require_available_agent(adapter: &dyn AgentAdapter, agent_id: &str) -> Result<()> {
    match adapter.probe().await {
        ProbeState::Ready => Ok(()),
        ProbeState::NotInstalled => bail!("the {agent_id} agent is not installed"),
        ProbeState::Unavailable { reason } => {
            bail!("the {agent_id} agent is unavailable: {reason}")
        }
    }
}

fn import_source_key(agent_id: &str, cwd: &std::path::Path, source_id: &str) -> String {
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut digest = Sha256::new();
    digest.update(agent_id.as_bytes());
    digest.update([0]);
    digest.update(canonical.to_string_lossy().as_bytes());
    digest.update([0]);
    digest.update(source_id.as_bytes());
    format!("{:x}", digest.finalize())
}

fn fork_history<'a>(
    items: impl Iterator<Item = &'a TimelineItem> + Clone,
    turn_id: &str,
    allow_in_progress: bool,
) -> Result<(Vec<TimelineItem>, Option<String>)> {
    if let Some((at, checkpoint)) = items
        .clone()
        .enumerate()
        .find_map(|(index, item)| match item {
            TimelineItem::TurnSummary { stats, .. } if stats.turn_id == turn_id => {
                Some((index, stats.fork_checkpoint.clone()))
            }
            _ => None,
        })
    {
        return Ok((items.take(at + 1).cloned().collect(), checkpoint));
    }
    if allow_in_progress && items.clone().next().is_some() {
        return Ok((items.cloned().collect(), None));
    }
    Err(anyhow!("no completed turn called {turn_id}"))
}

fn portable_fork_item(mut item: TimelineItem) -> TimelineItem {
    match &mut item {
        TimelineItem::TurnSummary { stats, .. } => {
            // A native checkpoint belongs to the source Agent process. It is
            // neither useful nor safe as portable history on another machine.
            stats.fork_checkpoint = None;
        }
        TimelineItem::UserMessage { attachments, .. } => {
            // Absolute paths name the source machine's filesystem. Inline
            // payloads remain portable; path-only attachments remain visible
            // by name without pretending the target can open that path.
            for attachment in attachments {
                attachment.path = None;
            }
        }
        _ => {}
    }
    item
}

fn bound_imported_items(items: Vec<TimelineItem>) -> (Vec<TimelineItem>, usize, usize) {
    let total = items.len();
    let mut kept = Vec::new();
    let mut bytes = 0_usize;
    let mut altered = 0_usize;
    for mut item in items.into_iter().rev() {
        if kept.len() >= IMPORT_VISIBLE_ITEMS {
            break;
        }
        let mut item_bytes = serde_json::to_vec(&item)
            .map(|encoded| encoded.len().saturating_add(1))
            .unwrap_or(IMPORT_VISIBLE_BYTES);
        if item_bytes > IMPORT_VISIBLE_BYTES {
            let original = item.clone();
            item = truncate_import_item(item, IMPORT_VISIBLE_BYTES / 2);
            if item != original {
                altered = altered.saturating_add(1);
            }
            item_bytes = serde_json::to_vec(&item)
                .map(|encoded| encoded.len().saturating_add(1))
                .unwrap_or(IMPORT_VISIBLE_BYTES);
        }
        if !kept.is_empty() && bytes.saturating_add(item_bytes) > IMPORT_VISIBLE_BYTES {
            break;
        }
        bytes = bytes.saturating_add(item_bytes);
        kept.push(item);
    }
    kept.reverse();
    let omitted = total.saturating_sub(kept.len());
    if omitted > 0 {
        kept.insert(
            0,
            TimelineItem::Compaction {
                id: format!("import-{}", uuid::Uuid::new_v4().simple()),
                reason: format!("导入历史过长，较早的 {omitted} 项未放入当前可见窗口"),
                received_at_ms: None,
            },
        );
    }
    (kept, omitted, altered)
}

fn truncate_import_item(mut item: TimelineItem, max_bytes: usize) -> TimelineItem {
    let id = item.id().to_string();
    let text = match &mut item {
        TimelineItem::UserMessage { text, .. }
        | TimelineItem::AssistantMessage { text, .. }
        | TimelineItem::Reasoning { text, .. } => Some(text),
        TimelineItem::Compaction { reason, .. } => Some(reason),
        TimelineItem::Error { message, .. } => Some(message),
        _ => None,
    };
    if let Some(text) = text {
        if text.len() > max_bytes {
            let mut boundary = max_bytes.min(text.len());
            while boundary > 0 && !text.is_char_boundary(boundary) {
                boundary -= 1;
            }
            text.truncate(boundary);
            text.push_str("\n\n[单条消息过长，导入时已截断]");
        }
    }
    if serde_json::to_vec(&item).is_ok_and(|encoded| encoded.len() <= max_bytes) {
        item
    } else {
        TimelineItem::Compaction {
            id,
            reason: "单条历史记录过长，导入时已省略".into(),
            received_at_ms: None,
        }
    }
}

/// Seeds written before in-session migration had no target marker and remain
/// valid for their owning fork/import. A migration marker, once present, must
/// match both Agent and model; the Agent marker also makes an explicit
/// no-model target distinguishable from an old unmarked seed on disk.
fn context_seed_targets_route(
    seed: &ContextSeed,
    agent_id: &str,
    model_id: &Option<String>,
) -> bool {
    match seed.target_agent_id.as_deref() {
        None => true,
        Some(target_agent) => {
            target_agent == agent_id && seed.target_model_id.as_deref() == model_id.as_deref()
        }
    }
}

/// Durable inbox messages are already visible in `items`, but they have not
/// yet been handed to an Agent. They must be the next current prompt, not also
/// quoted inside the reconstructed history that precedes that prompt.
fn migration_seed_history<'a, T: std::borrow::Borrow<TimelineItem> + Clone + 'a>(
    meta: &SessionMeta,
    items: impl IntoIterator<Item = &'a T>,
) -> Vec<T> {
    let pending = meta
        .inbox
        .entries
        .iter()
        .filter(|entry| entry.state != "handled")
        .map(|entry| entry.message_id.as_str())
        .collect::<HashSet<_>>();
    items
        .into_iter()
        .filter(|item| !pending.contains(item.borrow().id()))
        .cloned()
        .collect()
}

fn seed_window<'a>(
    catalog: &Catalog,
    choices: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<u64> {
    choices
        .into_iter()
        .flatten()
        .find_map(|id| catalog.models.iter().find(|model| model.id == id))
        .and_then(|model| model.context_window)
}

fn coverage_for_meta(meta: &SessionMeta, retained_items: usize) -> HistoryCoverage {
    meta.imported
        .as_ref()
        .and_then(|imported| imported.coverage.clone())
        .unwrap_or_else(|| HistoryCoverage {
            source_item_count: Some(u64::try_from(retained_items).unwrap_or(u64::MAX)),
            retained_item_count: u64::try_from(retained_items).unwrap_or(u64::MAX),
            omitted_item_count: 0,
            retrieval: RetrievalCapability::Genehub,
            reason: None,
        })
}

#[derive(Debug, thiserror::Error)]
#[error("这条草稿已在其他窗口更新，请核对后重试")]
pub(crate) struct DraftConflict;

fn draft_title(drafts: &[SessionDraft]) -> Option<String> {
    let names = drafts
        .iter()
        .filter_map(|draft| draft.forward.as_ref())
        .map(|source| {
            source
                .source_title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or(&source.source_session_id)
        });
    store::forwarded_title(names).and_then(|title| normalize_session_title(&title))
}

impl Live {
    fn checkpoint_meta(&self, current: &mut LiveMeta) -> Result<()> {
        self.edit_locked_meta(current, |_, _, _| Ok(((), true)))
            .map(drop)
    }

    async fn commit_prompt(
        &self,
        item: &TimelineItem,
        fresh_source: Option<&Projection>,
        update: impl FnOnce(&mut SessionMeta),
    ) -> Result<()> {
        let mut meta = self.meta.lock().await;
        self.store
            .confirm_chat_item(&meta.workspace_id, &meta.id, item, fresh_source, || {
                if self.items.get(item.id()).is_none() {
                    self.items.append(item.id().into(), Arc::new(item.clone()));
                }
            })?;
        // The prompt remains durable when the later title or receipt write fails.
        self.edit_locked_meta(&mut meta, |_, _, next| {
            next.message_preview = visible_message_preview(std::slice::from_ref(item));
            update(next);
            Ok(((), true))
        })
        .map(drop)
    }

    /// Edit the currently published metadata under its write lock. The
    /// staged fields become visible only after the durable write succeeds.
    async fn edit_meta<T>(&self, edit: impl FnOnce(&mut SessionMeta) -> T) -> Result<T> {
        self.edit_seeded_meta(None, edit).await
    }

    async fn edit_seeded_meta<T>(
        &self,
        seed: Option<ContextSeed>,
        edit: impl FnOnce(&mut SessionMeta) -> T,
    ) -> Result<T> {
        let mut current = self.meta.lock().await;
        let generation = match seed {
            Some(seed) => Some(self.store.stage_context_seed(&current, seed)?),
            None => current.context_seed_generation,
        };
        self.edit_locked_meta(&mut current, |_, _, next| {
            next.context_seed_generation = generation;
            Ok((edit(next), true))
        })
        .map(|(_, result)| result)
    }

    /// Publish edits against the confirmed user facts and the current execution state.
    async fn edit_user_meta(
        &self,
        updated_at: impl FnOnce() -> Option<i64>,
        edit: impl FnOnce(&SessionMeta, &SessionMeta, &mut SessionMeta) -> Result<bool>,
    ) -> Result<Arc<SessionMeta>> {
        let mut current = self.meta.lock().await;
        self.edit_locked_meta(&mut current, |known, current, next| {
            let changed = edit(known, current, next)?;
            if changed {
                next.updated_at_ms = updated_at().unwrap_or(next.updated_at_ms);
            }
            Ok(((), changed))
        })
        .map(|(meta, ())| meta)
    }

    fn edit_locked_meta<T>(
        &self,
        current: &mut LiveMeta,
        edit: impl FnOnce(&SessionMeta, &SessionMeta, &mut SessionMeta) -> Result<(T, bool)>,
    ) -> Result<(Arc<SessionMeta>, T)> {
        let mut authority = self.store.edit_metadata()?;
        let known = authority
            .confirmed(&current.installed.catalog_ref())
            .unwrap_or_else(|| current.installed.clone());
        let mut next = current.editing(&known);
        let (value, changed) = edit(&known, current, &mut next)?;
        if !changed {
            return Ok((known, value));
        }
        authority.save_live_meta_confirmed(next, &self.projection, |installed| {
            *current = LiveMeta {
                installed,
                staged: None,
            };
        })?;
        Ok((current.installed.clone(), value))
    }

    /// User controls and native observations install the same durable binding.
    async fn confirm_runtime(
        &self,
        event: &SessionEvent,
        catalog: Option<&Catalog>,
        confirmed_at: Option<i64>,
    ) -> Result<Arc<SessionMeta>> {
        let edit = |_: &SessionMeta, current: &SessionMeta, next: &mut SessionMeta| {
            match event {
                SessionEvent::ModelChanged { model_id } => {
                    next.model_id = Some(model_id.clone());
                    if let Some((catalog, model)) = catalog.and_then(|catalog| {
                        catalog
                            .models
                            .iter()
                            .find(|model| &model.id == model_id)
                            .map(|model| (catalog, model))
                    }) {
                        if !model.supports_fast && next.fast == Some(true) {
                            next.fast = Some(false);
                        }
                        if next
                            .effort_id
                            .as_ref()
                            .is_some_and(|level| !model.efforts.contains(level))
                        {
                            next.effort_id.clone_from(&catalog.default_effort);
                        }
                    }
                }
                SessionEvent::ModeChanged { mode_id } => next.mode_id = Some(mode_id.clone()),
                SessionEvent::EffortChanged { effort_id } => {
                    next.effort_id = Some(effort_id.clone())
                }
                SessionEvent::FastChanged { fast } => next.fast = Some(*fast),
                SessionEvent::RuntimeAxisChanged { axis_id, value_id } => {
                    next.runtime_values
                        .insert(axis_id.clone(), value_id.clone());
                }
                _ => return Ok(false),
            }
            Ok(*next != *current)
        };
        self.edit_user_meta(|| confirmed_at, edit).await
    }

    async fn commit_agent_binding(
        &self,
        proposed: SessionMeta,
        status: SessionStatus,
        target: Option<SessionAgentTarget>,
        seed: Option<ContextSeed>,
    ) -> Result<SessionSummary> {
        // An independently accepted edit may have committed during target
        // discovery or native Agent shutdown. Replace only binding facts.
        self.edit_seeded_meta(seed, |next| {
            next.tag_routing = proposed.tag_routing;
            next.routing_tags = proposed.routing_tags;
            next.media_tags = proposed.media_tags;
            if let Some(target) = target {
                next.set_agent_target(target);
                next.persist = None;
                next.agent_pid = None;
            }
            next.updated_at_ms = now_ms();
            next.summary(status)
        })
        .await
    }

    async fn claim_execution(
        self: &Arc<Self>,
        resume: bool,
        input_ids: Option<Vec<String>>,
        human_request_id: Option<String>,
    ) -> Result<Handover> {
        let mut owner = self.execution.lock().await;
        if self.closing.load(Ordering::SeqCst) {
            bail!("this session is closing");
        }
        self.retry_execution_save(&mut owner).await?;
        let waiting = !resume && self.status().await == SessionStatus::Waiting;
        if owner.is_some() || waiting {
            bail!("a turn is already running or awaiting a response in this session");
        }
        // Recovered data must reach the log before a new turn can replace its checkpoint.
        flush_turn(self, true).await?;
        let mut execution = Execution::new(self.next_execution.fetch_add(1, Ordering::SeqCst));
        if let Some(ids) = input_ids {
            execution.consultation = self.has_pending_permission().await;
            execution.input_ids = ids;
        }
        execution.human_request_id = human_request_id;
        let handover = Handover {
            live: self.clone(),
            id: execution.id,
            cancel: execution.cancel.subscribe(),
            complete: false,
        };
        *owner = Some(execution);
        self.change_status(SessionStatus::Running).await;
        Ok(handover)
    }

    async fn retry_execution_save(&self, owner: &mut Option<Execution>) -> Result<()> {
        if let Some((event, closed)) = owner
            .as_ref()
            .and_then(|execution| execution.pending_finish.clone())
        {
            self.finish_execution(owner, event, closed).await?;
        }
        Ok(())
    }

    /// Called with the execution lock after event admission or resource
    /// retirement. This is the common commit for terminal paths.
    async fn finish_execution(
        &self,
        owner: &mut Option<Execution>,
        event: SessionEvent,
        closed: bool,
    ) -> Result<()> {
        let (event, closed) = owner
            .as_ref()
            .and_then(|execution| execution.pending_finish.clone())
            .map_or((event, closed), |(event, prior_close)| {
                (event, prior_close || closed)
            });
        if let Some(execution) = owner.as_mut() {
            execution.phase = ExecutionPhase::Saving;
            execution.ready.send_replace(true);
            execution.terminal.send_replace(true);
            execution.pending_finish = Some((event.clone(), closed));
        }
        let consultation = owner
            .as_ref()
            .is_some_and(|execution| execution.consultation);
        let outcome = match &event {
            _ if consultation && !closed => None,
            SessionEvent::TurnCompleted { .. } => Some(RoundOutcome::Completed),
            SessionEvent::TurnFailed { .. } => Some(RoundOutcome::Failed),
            _ if closed => Some(RoundOutcome::Canceled),
            _ => None, // A user can explicitly continue an interrupted round.
        };
        let saved = async {
            if let Some(outcome) = outcome {
                let by = if closed {
                    Settling::Kernel
                } else {
                    event_turn_id(&event)
                        .map(Settling::Turn)
                        .unwrap_or(Settling::Kernel)
                };
                self.commit_round_outcome(by, outcome).await?;
            }
            flush_turn(self, true).await
        }
        .await;
        if let Err(error) = saved {
            let notice = SessionEvent::Item {
                turn_id: owner
                    .as_ref()
                    .and_then(|execution| execution.turn_id.clone())
                    .unwrap_or_default(),
                item: TimelineItem::Error {
                    id: format!(
                        "save-error-{}",
                        owner.as_ref().map(|execution| execution.id).unwrap_or(0)
                    ),
                    message: format!(
                        "保存回答失败，当前内容仍保留在会话中；下次发送会先重试保存：{error}"
                    ),
                },
            };
            self.apply_update(notice).await;
            self.change_status(SessionStatus::Failed).await;
            return Err(error)
                .context("the answer remains pending on disk; a new send will retry saving it");
        }
        inbox::settle_inputs(self, owner.as_ref(), &event).await?;
        if let Some(request_id) = owner
            .as_ref()
            .and_then(|execution| execution.human_request_id.as_deref())
        {
            if matches!(event, SessionEvent::TurnCompleted { .. }) {
                finish_human_continuation(self, request_id).await?;
            } else {
                // A stopped continuation remains an obligation, and an explicit
                // stop's inbox pause prevents the dispatcher from undoing it.
                self.continuation_dispatched.store(false, Ordering::SeqCst);
                if matches!(event, SessionEvent::TurnFailed { .. }) {
                    self.edit_meta(|next| {
                        next.inbox.paused = true;
                        next.inbox.error = Some(
                            "Human 决定已保存，PM 继续执行失败；发送新消息后核对并继续。".into(),
                        );
                    })
                    .await?;
                }
            }
        }
        self.apply_update(event).await;
        if consultation && self.has_pending_permission().await && !closed {
            self.round_blocked().await;
            self.change_status(SessionStatus::Waiting).await;
        }
        if closed {
            self.change_status(SessionStatus::Closed).await;
        }
        owner.take();
        Ok(())
    }

    #[cfg(test)]
    fn new(meta: SessionMeta, store: Store) -> Self {
        Self::new_with_history(meta, store, ChatLog::default(), None)
    }

    fn new_with_history(
        meta: SessionMeta,
        store: Store,
        chat: ChatLog,
        version: Option<store::ChatVersion>,
    ) -> Self {
        let pending = meta.pending_permission.clone();
        let status = meta.restored_status();
        let key = meta.catalog_ref();
        let projection = store.metadata_source(key.clone());
        let meta = store
            .confirmed_metadata(&key)
            .filter(|confirmed| confirmed.as_ref() == &meta)
            .unwrap_or_else(|| Arc::new(meta));
        let items = projection.object_rows("session.timeline");
        items.replace_all(timeline_rows(chat.items));
        let round_records_source = Projection::with_dependent(&projection);
        round_records_source.seed_snapshot("session.rounds", chat.rounds, version);
        Live {
            projection,
            round_records_source,
            inherited_rounds_source: Projection::default(),
            execution: Mutex::new(None),
            next_execution: AtomicU64::new(1),
            inbox_lock: Mutex::new(()),
            delivery_dispatching: AtomicBool::new(false),
            closing: AtomicBool::new(meta.execution_retired),
            retirement: Mutex::new(()),
            cleanup: crate::adapter::SessionTasks::default(),
            store,
            meta: Mutex::new(LiveMeta {
                installed: meta.clone(),
                staged: Some(meta),
            }),
            execution_facts: Mutex::new(ExecutionFacts {
                status,
                pending: pending.into_iter().collect(),
            }),
            items,
            rounds: Mutex::default(),
            last_activity_ms: AtomicI64::new(0),
            activity_noted_ms: AtomicI64::new(0),
            events: LiveFeed::new(1024),
            agent: Mutex::new(None),
            reminded_skills: Mutex::new(HashSet::new()),
            interaction_lock: Mutex::new(()),
            continuation_dispatched: std::sync::atomic::AtomicBool::new(false),
            update_waiting: AtomicBool::new(false),
            turn_items: Mutex::new(Vec::new()),
            open_turn_written_ms: AtomicI64::new(0),
            open_trunk_written_ms: AtomicI64::new(0),
            open_turn_dirty: AtomicBool::new(false),
            open_trunk: Default::default(),
            llm_rounds: Mutex::new(LlmRounds::default()),
            pump: Mutex::new(None),
            pump_stop: tokio::sync::watch::channel(false).0,
            active_round: Mutex::new(None),
        }
    }

    /// The running turn's last sign of life, for whoever is waiting on it.
    ///
    /// Reported only while a turn is running: a session that is idle is not
    /// quiet, it is finished, and an age on a finished session reads as a
    /// problem where there is none.
    fn activity_of(&self, status: SessionStatus) -> Option<i64> {
        if status != SessionStatus::Running {
            return None;
        }
        let at = self.last_activity_ms.load(Ordering::SeqCst);
        (at > 0).then_some(at)
    }

    /// Read an execution cut without exposing an in-flight history commit.
    async fn read_history<T, Fut: std::future::Future<Output = Result<T>>>(
        &self,
        key: Option<&str>,
        read: impl Fn() -> Fut,
    ) -> Result<T>
    where
        T: Clone + Send + Sync + 'static,
    {
        self.projection
            .query(key, |_| async {
                let _owner = self.execution.lock().await;
                read().await
            })
            .await
    }

    async fn with_published_summary<T>(
        &self,
        meta: &SessionMeta,
        select: impl FnOnce(SessionSummary, &[PermissionRequest]) -> T,
    ) -> T {
        let facts = self.execution_facts.lock().await;
        let status = facts.status;
        let summary = self.store.published_summary(
            meta,
            status,
            self.activity_of(status),
            Some(&facts.pending),
        );
        select(summary, &facts.pending)
    }

    async fn snapshot_fields(&self) -> SessionSnapshot {
        let confirmed = self.meta.lock().await.confirmed(&self.store);
        self.with_published_summary(&confirmed, |summary, pending| SessionSnapshot {
            summary,
            items: Vec::new(),
            seq: self.events.revision(),
            pending_permissions: pending.to_vec(),
            rounds: None,
            history_before: None,
            history_windowed: None,
            history_excerpt_ids: None,
        })
        .await
    }

    async fn status(&self) -> SessionStatus {
        self.execution_facts.lock().await.status
    }

    async fn has_pending_permission(&self) -> bool {
        !self.execution_facts.lock().await.pending.is_empty()
    }

    async fn change_status(&self, status: SessionStatus) {
        self.apply_update(SessionEvent::SessionStatusChanged { status })
            .await;
    }

    async fn apply_update(&self, event: SessionEvent) {
        if let Some(update) = apply(self, event).await {
            self.publish(update).await;
        }
    }

    /// Order transient updates on the live connection.
    async fn publish(&self, event: SessionEvent) {
        let Some(publication) = SessionPublication::for_event(&event) else {
            return;
        };
        // Every live event counts, deltas included: the question this
        // answers is "is anything still coming out of it", not "has it made
        // progress", which nobody outside the agent can judge.
        let now = now_ms();
        self.last_activity_ms.fetch_max(now, Ordering::SeqCst);
        let visible_activity = publication == SessionPublication::Activity;
        let refresh_session = publication != SessionPublication::LiveOnly;
        if self
            .activity_noted_ms
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                (visible_activity || now - previous >= ACTIVITY_NOTED_EVERY_MS)
                    .then_some(now.max(previous))
            })
            .is_ok()
        {
            let session = self.meta.lock().await.catalog_ref();
            self.store
                .note_activity(session, &self.projection, visible_activity, refresh_session);
        } else if refresh_session {
            self.projection.invalidate();
        }
        let turn_model_id = match &event {
            SessionEvent::TurnStarted { turn_id, .. } => self
                .meta
                .lock()
                .await
                .open_turn
                .as_ref()
                .filter(|open| &open.turn_id == turn_id)
                .map(|open| open.model_id.clone()),
            _ => None,
        };
        let _ = self.events.send(LiveDelta {
            event,
            turn_model_id,
        });
    }

    /// Opens or continues a round for a fresh `session.send`.
    ///
    /// Only the "interrupted, then a new message arrives" case reaches this
    /// decision at all — approval and guidance continuations never go
    /// through `send`, they go through `continue_round` below, because the
    /// daemon can already tell those are the same request. Here it cannot:
    /// `continues_round` is the client's explicit word for "this is the same
    /// request", and its absence — or a mismatch — means cut a new round
    /// rather than guess a stitch that cannot be undone later (§3.2).
    ///
    /// Adds an item to the open trunk and feeds it into the round's trunk
    /// pagination (`ActiveRound::record_trunk_item`, §3.2 direction three).
    /// Idempotent: an item id already recorded is not counted twice, even if
    /// the adapter re-sends a full `Item` event for it — this is also what
    /// keeps trunk boundaries from double-counting a re-sent item.
    async fn record_round_item(&self, item: &TimelineItem) {
        if self
            .open_trunk
            .lock()
            .await
            .items
            .iter()
            .any(|id| id == item.id())
        {
            return;
        }
        let llm_rounds = self.llm_rounds.lock().await.cumulative();
        let closed = self
            .active_round
            .lock()
            .await
            .as_mut()
            .filter(|round| round.record.outcome.is_none())
            .and_then(|round| round.record_trunk_item(item, llm_rounds))
            .is_some();
        // Size boundaries close before the trigger; a compaction closes after it.
        let compaction = matches!(item, TimelineItem::Compaction { .. });
        if closed && !compaction {
            if let Err(error) = self.finish_trunk(None).await {
                tracing::error!(%error, "could not write closed trunk; retaining it for retry");
            }
        }
        self.open_trunk
            .lock()
            .await
            .items
            .push(item.id().to_string());
        if closed && compaction {
            if let Err(error) = self.finish_trunk(None).await {
                tracing::error!(%error, "could not write closed trunk; retaining it for retry");
            }
        }
    }

    async fn project_open_trunks(
        &self,
        expected_round: &str,
        finished_at_ms: Option<i64>,
        include_hints: bool,
    ) -> Option<(Vec<RoundTrunk>, HashMap<String, rounds::BlobSearchHint>)> {
        let active = self.active_round.lock().await;
        let round = active
            .as_ref()
            .filter(|round| round.record.round_id == expected_round)?;
        let open = self.open_trunk.lock().await;
        let projected = self.items.select(&open.items, |_| true);
        if projected.is_empty() {
            return None;
        }
        let index = round.record.trunk_count;
        let (round_deltas, blocked_intervals) =
            (round.round_deltas.clone(), round.blocked_intervals.clone());
        drop(active);
        let mut trunks = rounds::trunks_from_items_with_rounds(&projected, &round_deltas);
        if let Some((finished, trunk)) = finished_at_ms.zip(trunks.last_mut()) {
            rounds::extend_last_span(trunk, finished);
        }
        for (offset, trunk) in trunks.iter_mut().enumerate() {
            rounds::exclude_blocked(trunk, &blocked_intervals);
            trunk.summary.index = index + offset as u32;
            for blob in trunk.batches.iter_mut().flat_map(|batch| &mut batch.blobs) {
                blob.blob = open.refs.get(&blob.item_id).cloned();
            }
        }
        let mut hints = HashMap::new();
        if include_hints {
            for item in projected.iter().map(Arc::as_ref) {
                let mut hint = rounds::blob_search_hint(item).unwrap_or_default();
                if let Some(saved) = open.hints.get(item.id()) {
                    hint.overview = saved.overview.clone().or(hint.overview);
                    hint.input = saved.input.clone().or(hint.input);
                    hint.output = saved.output.clone().or(hint.output);
                }
                if hint.overview.is_some() || hint.input.is_some() || hint.output.is_some() {
                    hints.insert(item.id().to_string(), hint);
                }
            }
        }
        Some((trunks, hints))
    }

    /// Writes the trunk that just closed and lets go of it.
    ///
    /// This is where a long round stops costing memory: once a trunk is on
    /// disk it is addressable by path, so its work items and their blob
    /// references are dropped. What stays behind is one summary line per
    /// closed trunk, which is what the round layer pages over.
    async fn finish_trunk(&self, finished_at_ms: Option<i64>) -> Result<()> {
        let saved = self.write_current_trunk(finished_at_ms).await?;
        if saved == 0 {
            return Ok(());
        }
        let ids = {
            let mut open = self.open_trunk.lock().await;
            let ids = std::mem::take(&mut open.items);
            for id in &ids {
                open.refs.remove(id);
                open.hints.remove(id);
            }
            ids
        };
        for id in &ids {
            if self
                .items
                .get(id)
                .is_some_and(|item| store::is_work_item(&item))
            {
                self.items.evict(id);
            }
        }
        if let Some(round) = self.active_round.lock().await.as_mut() {
            round.record.trunk_count += saved;
            for id in ids {
                round.round_deltas.remove(&id);
            }
        }
        Ok(())
    }

    /// What this turn has said so far, in the order it was said.
    ///
    /// The prompt is left out because it was written when it arrived, and work
    /// items because they belong to the round's trunk. Shared by the write
    /// that happens while the turn runs and the one that ends it, so the two
    /// cannot disagree about what a turn's narrative is.
    fn turn_narrative(&self, ids: &[String]) -> Vec<TimelineItem> {
        let selected = self.items.select(ids, |item| {
            !matches!(item.as_ref(), TimelineItem::UserMessage { .. }) && !store::is_work_item(item)
        });
        selected.into_iter().map(Arc::unwrap_or_clone).collect()
    }

    /// Writes the turn in progress, at most once a second.
    ///
    /// Called from the event pump as an answer streams in. The rate limit is
    /// the whole design: writing per token would rewrite the file thousands of
    /// times for one reply, and writing only at the end — which is what used
    /// to happen — costs the reader the entire answer if this process dies
    /// while producing it.
    async fn persist_open_turn_if_due(&self) {
        /// Long enough that a fast stream does not turn into a write loop,
        /// short enough that what it can cost is a sentence.
        const AT_MOST_EVERY_MS: i64 = 1_000;

        if !self.open_turn_dirty.load(Ordering::SeqCst) {
            return;
        }

        let Some(claim) = checkpoint_slot(&self.open_turn_written_ms, AT_MOST_EVERY_MS) else {
            return;
        };
        // Emptiness is settled before the slot is claimed, not after. A turn
        // whose only item so far is the prompt has nothing to write, and
        // stamping the clock for it would delay the first real write by the
        // full interval — which is exactly the moment worth not losing.
        let ids: Vec<String> = self.turn_items.lock().await.clone();
        let narrative = self.turn_narrative(&ids);
        if narrative.is_empty() || !claim() {
            return;
        }
        let meta = self.meta.lock().await.clone();
        if let Err(error) = self
            .store
            .write_open_turn(&meta.workspace_id, &meta.id, &narrative)
        {
            tracing::warn!("could not persist the open turn of {}: {error}", meta.id);
        } else {
            self.open_turn_dirty.store(false, Ordering::SeqCst);
        }
    }

    /// Confirm either a checkpoint or the final revision of the same trunk.
    async fn write_current_trunk(&self, finished_at_ms: Option<i64>) -> Result<u32> {
        'current: loop {
            let mut revision = self.projection.revision();
            let (ord, round_id) = {
                let active = self.active_round.lock().await;
                let Some(round) = active.as_ref() else {
                    return Ok(0);
                };
                (round.record.ord, round.record.round_id.clone())
            };
            let Some((trunks, hints)) = self
                .project_open_trunks(&round_id, finished_at_ms, true)
                .await
            else {
                return Ok(0);
            };
            let Some(first) = trunks.first() else {
                return Ok(0);
            };
            let meta = self.meta.lock().await;
            let key = meta.catalog_ref();
            let dir = self
                .store
                .prepare_round_trunk(&key.workspace_id, &key.id, ord)
                .with_context(|| {
                    format!(
                        "writing trunk {} of session {}",
                        first.summary.index, key.id
                    )
                })?;
            drop(meta);
            for trunk in &trunks {
                let Some(committed) = self.projection.commit_if_current(
                    revision,
                    || {
                        Store::write_trunk(&dir, Some(&round_id), &hints, trunk).with_context(
                            || {
                                format!(
                                    "writing trunk {} of session {}",
                                    trunk.summary.index, key.id
                                )
                            },
                        )
                    },
                    |_| {},
                )?
                else {
                    tokio::task::yield_now().await;
                    continue 'current;
                };
                revision = committed;
            }
            return Ok(trunks.len() as u32);
        }
    }

    /// Rewrites the open trunk at most every thirty seconds.
    ///
    /// The flat narrative checkpoint cannot carry tool calls; without this a
    /// crash loses everything since the last closed trunk. Thirty seconds is
    /// long enough that the rewrite stays cheap and short enough that the
    /// lost window is visible rather than a whole round.
    async fn persist_open_trunk_if_due(&self) {
        if checkpoint_slot(&self.open_trunk_written_ms, 30_000).is_some_and(|claim| claim()) {
            if let Err(error) = self.write_current_trunk(None).await {
                tracing::warn!(error = %format_args!("{error:#}"), "could not persist the open trunk");
            }
        }
    }

    /// Returns the round that was cut short, if any — `None` both when the
    /// round continues and when there was nothing open to cut short (an
    /// already-settled round is just replaced, not "superseded": nothing was
    /// taken from it). The caller records the returned round's final state.
    async fn begin_round(
        &self,
        continues_round: Option<&str>,
        turn_id: &str,
        user_item_id: &str,
    ) -> Result<Option<RoundRecord>> {
        {
            let mut active = self.active_round.lock().await;
            if let Some(current) = active.as_mut() {
                if current.record.outcome.is_none()
                    && continues_round == Some(current.record.round_id.as_str())
                {
                    current.include_turn(turn_id);
                    return Ok(None);
                }
            }
        }
        let superseded = self
            .settle_round(Settling::Kernel, RoundOutcome::Superseded)
            .await?;
        if superseded.is_none() {
            *self.open_trunk.lock().await = OpenTrunk::default();
            self.llm_rounds.lock().await.clear();
        }
        let confirmed = self
            .confirmed_round_records()
            .await?
            .last()
            .map(|round| round.ord);
        let next_ordinal = self.rounds.lock().await.next_ordinal(confirmed)?;
        let owner = self.meta.lock().await.catalog_ref();
        let next_ordinal = self.store.unused_round_ordinal(&owner, next_ordinal)?;
        let round = ActiveRound::new(
            RoundRecord {
                schema_version: rounds::SCHEMA_VERSION,
                round_id: format!("r_{}", uuid::Uuid::new_v4().simple()),
                ord: next_ordinal,
                user_item_id: Some(user_item_id.to_owned()),
                adapter_turn_ids: vec![turn_id.to_owned()],
                started_at_ms: now_ms(),
                ended_at_ms: 0,
                blocked_ms: 0,
                outcome: None,
                synthesized: false,
                trunk_count: 0,
                user_preview: None,
            },
            None,
        );
        // Recorded before the agent runs, so a daemon that dies mid-request
        // still leaves proof the request happened.
        self.record_round(round.record.clone()).await?;
        *self.active_round.lock().await = Some(round);
        Ok(superseded)
    }

    /// Writes a round's current state to `chat.jsonl` and to the in-memory
    /// list the session layer answers from. Last write per round wins in both;
    /// a failed durable write stays an error so execution cannot outrun its ledger.
    async fn record_round(&self, mut record: RoundRecord) -> Result<()> {
        let user_preview = if let Some(user_id) = record.user_item_id.as_deref() {
            match self.items.get(user_id).as_deref() {
                Some(TimelineItem::UserMessage { text, .. }) => {
                    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    (!single.is_empty()).then(|| overview::clip(&single, 100))
                }
                _ => None,
            }
        } else {
            None
        };
        record.schema_version = rounds::SCHEMA_VERSION;
        record.synthesized = false;
        record.ended_at_ms = if record.outcome.is_some() {
            now_ms()
        } else {
            0
        };
        record.user_preview = user_preview;
        let owner = self.meta.lock().await.catalog_ref();
        let mut ledger = self.rounds.lock().await;
        ledger.stage(record);
        ledger.flush(self, &owner)
    }

    async fn confirmed_round_records(&self) -> Result<Arc<Vec<RoundRecord>>> {
        let (workspace_id, session_id) = {
            let meta = self.meta.lock().await;
            (meta.workspace_id.clone(), meta.id.clone())
        };
        self.round_records_source
            .snapshot_versioned(
                "session.rounds",
                || async { self.store.chat_version(&workspace_id, &session_id) },
                || async { self.store.load_round_records(&workspace_id, &session_id) },
            )
            .await
    }

    async fn round_for_turn(&self, turn_id: &str) -> Result<Option<String>> {
        Ok(self
            .confirmed_round_records()
            .await?
            .iter()
            .find(|round| round.adapter_turn_ids.iter().any(|id| id == turn_id))
            .map(|round| round.round_id.clone()))
    }

    /// Resolve local and portable forks from inside a confirmed history read.
    async fn fork_cut(&self, turn_id: &str) -> Result<ForkCut> {
        let busy = matches!(
            self.status().await,
            SessionStatus::Running | SessionStatus::Waiting
        );
        let meta = self.meta.lock().await.confirmed(&self.store);
        let round_id = self.round_for_turn(turn_id).await?;
        let (items, checkpoint) = self
            .items
            .read(|rows| fork_history(rows.ordered().map(Arc::as_ref), turn_id, busy))?;
        Ok(ForkCut {
            meta,
            busy,
            round_id,
            items,
            checkpoint,
        })
    }

    async fn binding_seed(
        &self,
        source: &SessionMeta,
        agent_id: &str,
        model_id: Option<&str>,
        window: Option<u64>,
    ) -> Result<(Option<ContextSeed>, usize)> {
        let ordered = self.items.ordered().collect::<Vec<_>>();
        let items = migration_seed_history(source, ordered.iter().map(Arc::as_ref));
        if items.is_empty() {
            return Ok((None, 0));
        }
        let turn = items.iter().rev().find_map(|item| match item {
            TimelineItem::TurnSummary { stats, .. } => Some(stats.turn_id.as_str()),
            _ => None,
        });
        let round = match turn {
            Some(id) => self.round_for_turn(id).await?,
            None => None,
        };
        let mut seed = build_context_seed(
            &source.id,
            turn.unwrap_or("latest"),
            round.as_deref(),
            &source.agent_id,
            &items.iter().collect::<Vec<_>>(),
            seed_token_budget(window),
            coverage_for_meta(source, items.len()).into(),
        )
        .seed;
        seed.target_agent_id = Some(agent_id.to_owned());
        seed.target_model_id = model_id.map(str::to_owned);
        Ok((Some(seed), items.len()))
    }

    /// Folds a daemon-initiated continuation (approval granted, guidance
    /// answered) onto the round that was already open when the interaction
    /// started — never mints a new round, since the daemon itself decided to
    /// resume rather than being told to by the client.
    async fn continue_round(&self, turn_id: &str) {
        if let Some(round) = self
            .active_round
            .lock()
            .await
            .as_mut()
            .filter(|round| round.record.outcome.is_none())
        {
            round.resume_clock();
            round.include_turn(turn_id);
        }
    }

    /// A handle to the running agent, if there is one, with the lock released
    /// before the caller does anything with it.
    ///
    /// The awaits that follow all end at a process the daemon does not
    /// control, so none of them may be made while holding this.
    async fn agent(&self) -> Option<Arc<dyn AgentSession>> {
        self.agent.lock().await.clone()
    }

    /// Marks the open round as waiting on a human. A no-op if it is already
    /// marked — two permission requests in a row must not double-count the
    /// gap between the first answer and the second question.
    async fn round_blocked(&self) {
        let mut active = self.active_round.lock().await;
        if let Some(round) = active.as_mut() {
            if round.record.outcome.is_none() && round.blocked_since_ms.is_none() {
                round.blocked_since_ms = Some(now_ms());
            }
        }
    }

    /// Confirm a terminal round before its caller publishes the outcome.
    async fn commit_round_outcome(&self, by: Settling<'_>, outcome: RoundOutcome) -> Result<()> {
        if let Some(round) = self.settle_round(by, outcome).await? {
            self.record_round(round).await?;
        }
        Ok(())
    }

    /// Ends the open round under the execution lock after its last trunk is durable.
    ///
    /// A round folds several adapter turns, and only the last of them is the
    /// one still running. A terminal naming an earlier turn is a straggler from
    /// work that has already been superseded, and acting on it would end the
    /// turn the user is watching on the strength of one they cancelled.
    ///
    /// The check belongs here rather than in each adapter because two of the
    /// four cannot make it: claude's `result` frame carries no turn id at all,
    /// so the adapter stamps whichever turn is current when the frame arrives,
    /// and genet's `agent_end` does the same. Whatever they stamp, the kernel
    /// knows which turn it is actually waiting on.
    async fn settle_round(
        &self,
        by: Settling<'_>,
        outcome: RoundOutcome,
    ) -> Result<Option<RoundRecord>> {
        let round_id = {
            let mut active = self.active_round.lock().await;
            let Some(round) = active.as_mut() else {
                return Ok(None);
            };
            if round.record.outcome.is_some() {
                return Ok(None);
            }
            if let Settling::Turn(turn_id) = by {
                let running = round.record.adapter_turn_ids.last().map(String::as_str);
                if running != Some(turn_id) {
                    tracing::warn!(
                        event = "session_stale_terminal_ignored",
                        round = %round.record.round_id,
                        running = running.unwrap_or("<none>"),
                        named = %turn_id,
                        "a terminal named a turn this round is no longer running"
                    );
                    return Ok(None);
                }
            }
            if outcome != RoundOutcome::Superseded {
                round.resume_clock();
            }
            round.record.round_id.clone()
        };
        self.finish_trunk((outcome != RoundOutcome::Superseded).then(now_ms))
            .await?;
        *self.open_trunk.lock().await = OpenTrunk::default();
        self.llm_rounds.lock().await.clear();
        Ok(self
            .active_round
            .lock()
            .await
            .as_mut()
            .filter(|round| round.record.round_id == round_id)
            .map(|round| {
                round.current_trunk = TrunkBuilder::default();
                round.record.outcome = Some(outcome);
                round.record.clone()
            }))
    }

    /// Stop receiving, then drain and join the pump's blob writer. The task
    /// handle stays in Live across cancellation and timeouts, so a retry can
    /// still join the same writer before releasing the execution.
    async fn stop_pump(&self) -> Result<()> {
        self.pump_stop.send_replace(true);
        let mut held = self.pump.lock().await;
        if let Some(task) = held.as_mut() {
            match tokio::time::timeout(Duration::from_secs(5), &mut *task).await {
                Ok(joined) => {
                    held.take();
                    joined.context("the timeline writer stopped unexpectedly")?;
                }
                Err(_) => {
                    // Dropping a JoinHandle does not stop the task; abort it
                    // so a wedged writer cannot keep the session alive.
                    task.abort();
                    held.take();
                    anyhow::bail!("the timeline writer has not finished; it was aborted");
                }
            }
        }
        Ok(())
    }

    async fn shutdown(self: &Arc<Self>) -> Result<()> {
        self.closing.store(true, Ordering::SeqCst);
        let starting = {
            let owner = self.execution.lock().await;
            owner
                .as_ref()
                .filter(|execution| execution.phase == ExecutionPhase::Starting)
                .cloned()
        };
        if let Some(starting) = starting {
            let mut terminal = starting.terminal.subscribe();
            starting.cancel.send_replace(true);
            tokio::time::timeout(Duration::from_secs(10), terminal.wait_for(|done| *done))
                .await
                .context("the canceled handover has not released its resources")??;
        }
        self.cleanup.stop().await;
        let id = {
            let mut owner = self.execution.lock().await;
            owner
                .get_or_insert_with(|| {
                    Execution::new(self.next_execution.fetch_add(1, Ordering::SeqCst))
                })
                .id
        };
        retire_execution(self, id, None, true).await
    }
}

/// One first start at a time, per kind of agent, for the whole process.
///
/// Scoped to the process rather than to a manager because what it protects is
/// not ours: the state a third-party CLI sets up on first run belongs to the
/// machine, not to whoever asked it to start. See `ensure_started`.
static STARTING: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long a session waits for another session's first start of the same kind.
///
/// Bounded, and inside the handover budget below: whoever is waiting here has
/// already told every client that a turn is running, and being told "another
/// one is still starting, try again" is a better answer than silence.
const START_GATE_BUDGET: Duration = Duration::from_secs(40);

/// How long the whole handover gets before the claim behind it is withdrawn.
///
/// Under the sixty seconds a client waits for any request, deliberately. A
/// handover that takes longer than the caller is prepared to wait is the freeze
/// itself: the client gives up and reports a timeout, the daemon carries on
/// holding a running status with no round behind it, and every prompt in
/// between is refused as a conflict with a turn that never began. Whatever goes
/// wrong in here, the answer and the withdrawal have to arrive while someone is
/// still listening.
const HANDOVER_BUDGET: Duration = Duration::from_secs(55);
const REFRESH_EXPIRED_PLAN: &str = "refreshPlan";

struct Continuation {
    elevated: bool,
    prompt: String,
}

fn continuation_for(
    request: &PermissionRequest,
    outcome: &PermissionOutcome,
) -> Result<Option<Continuation>> {
    match request.kind {
        PermissionRequestKind::Permission => {
            let Some(option) = selected_option(request, outcome)? else {
                return Ok(None);
            };
            if option.kind == PermissionOptionKind::Reject {
                return Ok(None);
            }
            Ok(Some(Continuation {
                elevated: true,
                prompt: format!(
                    "The user approved the interrupted permission request: {}. Resume the original \
                     task from the current conversation state and do not repeat completed work.",
                    option.label
                ),
            }))
        }
        PermissionRequestKind::PlanApproval => {
            if is_expired_plan_refresh(outcome) {
                return Ok(Some(Continuation {
                    elevated: false,
                    prompt: format!(
                        "The user tried to approve the plan '{}' after its daemon challenge expired. Do not apply the expired plan or reuse its action ID. Re-read the current project facts, prepare a fresh plan for the same goal, and present a new PlanApproval for Human confirmation.",
                        request.title
                    ),
                }));
            }
            let Some(option) = selected_option(request, outcome)? else {
                return Ok(None);
            };
            if option.kind == PermissionOptionKind::Reject {
                return Ok(Some(Continuation {
                    elevated: false,
                    prompt: format!(
                        "The user rejected the interrupted plan '{}'. Do not apply it or perform any of its mutations. Briefly confirm that no changes were made, then stop unless the user gives a different goal.",
                        request.title
                    ),
                }));
            }
            Ok(Some(Continuation {
                elevated: false,
                prompt: format!(
                    "The user approved the interrupted plan '{}'. Continue implementing that plan \
                     from the current conversation state and do not repeat completed work.",
                    request.title
                ),
            }))
        }
        PermissionRequestKind::ProviderConfiguration => {
            let Some(option) = selected_option(request, outcome)? else {
                return Ok(None);
            };
            Ok(Some(Continuation {
                elevated: false,
                prompt: format!(
                    "GeneHub provider operation {} was {}. The daemon has the durable receipt. Inspect it through provider get using the original Session and action ID before reporting success. Secrets were submitted directly to the daemon and are not part of this conversation. Do not repeat the mutation. Continue the original goal with the unchanged permission mode.",
                    request.id,
                    if option.kind == PermissionOptionKind::Reject {
                        "rejected"
                    } else {
                        "saved; verification must be checked"
                    }
                ),
            }))
        }
        PermissionRequestKind::Question => {
            let answer = question_answer(request, outcome)?;
            let Some(answer) = answer else {
                return Ok(None);
            };
            Ok(Some(Continuation {
                elevated: false,
                prompt: format!(
                    "The user answered the interrupted questions:\n{answer}\nResume the original \
                     task from the current conversation state and do not repeat completed work."
                ),
            }))
        }
    }
}

fn is_expired_plan_refresh(outcome: &PermissionOutcome) -> bool {
    matches!(
        outcome,
        PermissionOutcome::TimedOut { applied_default }
            if applied_default == REFRESH_EXPIRED_PLAN
    )
}

fn is_plan_approval_selection(request: &PermissionRequest, outcome: &PermissionOutcome) -> bool {
    request.kind == PermissionRequestKind::PlanApproval
        && matches!(outcome, PermissionOutcome::Selected { option_id } if request
            .options
            .iter()
            .any(|option| option.id == *option_id && option.kind != PermissionOptionKind::Reject))
}

fn selected_option<'a>(
    request: &'a PermissionRequest,
    outcome: &PermissionOutcome,
) -> Result<Option<&'a genehub_proto::PermissionOption>> {
    let PermissionOutcome::Selected { option_id } = outcome else {
        return Ok(None);
    };
    request
        .options
        .iter()
        .find(|option| option.id == *option_id)
        .map(Some)
        .ok_or_else(|| anyhow!("'{option_id}' is not an option for this interaction"))
}

/// The body of a recorded answer, shared by the timeline item and the resumed
/// Agent prompt. It keeps three shapes apart: a picked option, a picked option
/// plus the Human's own words, and no option at all.
fn question_answer(
    request: &PermissionRequest,
    outcome: &PermissionOutcome,
) -> Result<Option<String>> {
    if let PermissionOutcome::Selected { option_id } = outcome {
        if request.options.is_empty() {
            let questions = request.questions.as_deref().unwrap_or_default();
            if let [question] = questions {
                let matches = question
                    .options
                    .iter()
                    .filter(|option| option.id == *option_id || option.label == *option_id)
                    .collect::<Vec<_>>();
                if let [option] = matches.as_slice() {
                    return Ok(Some(format!("- {}: {}", question.prompt, option.label)));
                }
            }
            bail!("'{option_id}' is not a unique option for this question");
        }
    }
    if let Some(option) = selected_option(request, outcome)? {
        return Ok(Some(format!("- {}: {}", request.title, option.label)));
    }
    let PermissionOutcome::Answered { answers } = outcome else {
        return Ok(None);
    };
    let mut lines = Vec::new();
    for question in request.questions.as_deref().unwrap_or_default() {
        let answer = answers
            .iter()
            .find(|answer| answer.question_id == question.id)
            .ok_or_else(|| anyhow!("question '{}' was not answered", question.id))?;
        if !question.allow_multiple && answer.selected_option_ids.len() > 1 {
            return Err(anyhow!(
                "question '{}' accepts only one option",
                question.id
            ));
        }
        let mut labels = Vec::new();
        for option_id in &answer.selected_option_ids {
            let option = question
                .options
                .iter()
                .find(|option| option.id == *option_id)
                .ok_or_else(|| {
                    anyhow!(
                        "'{option_id}' is not an option for question '{}'",
                        question.id
                    )
                })?;
            labels.push(option.label.clone());
        }
        let freeform = answer
            .freeform_text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if freeform.is_some() && !question.allow_freeform {
            return Err(anyhow!(
                "question '{}' does not accept a free-form answer",
                question.id
            ));
        }
        // Three answer shapes, kept distinguishable: an option was picked, an
        // option was picked and the person added their own words, or nothing was
        // picked and everything below is what they typed. Joining them with a
        // comma made the offered wording indistinguishable from the Human's own.
        if question.options.is_empty() {
            let Some(text) = freeform else {
                return Err(anyhow!("question '{}' has no answer", question.id));
            };
            lines.push(format!("- {}: {}", question.prompt, text));
            continue;
        }
        let Some(text) = freeform else {
            if labels.is_empty() {
                return Err(anyhow!("question '{}' has no answer", question.id));
            }
            lines.push(format!("- {}", question.prompt));
            lines.push(format!("  selected: {}", labels.join("、")));
            continue;
        };
        lines.push(format!("- {}", question.prompt));
        if labels.is_empty() {
            lines.push(format!(
                "  no option selected; typed by the user (verbatim): {text}"
            ));
        } else {
            lines.push(format!("  selected: {}", labels.join("、")));
            lines.push(format!("  added note (verbatim): {text}"));
        }
    }
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

/// How long the agent has to accept a cancel before the ask is abandoned.
///
/// Generous, because a healthy agent answers this in microseconds and the only
/// thing a longer wait buys is a longer freeze.
const INTERRUPT_ASK: Duration = Duration::from_secs(3);

/// How long a cancelled turn has to end before the agent is stopped outright.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);

/// Retire resources before releasing the execution claim. No newer send can
/// enter while close awaits; the session lock itself stays available to reads
/// and stop. A failed close keeps both the handle and the claim for retry.
async fn retire_execution(
    live: &Arc<Live>,
    id: u64,
    error: Option<String>,
    closed: bool,
) -> Result<()> {
    {
        let mut owner = live.execution.lock().await;
        let Some(execution) = owner.as_mut().filter(|execution| execution.id == id) else {
            return Ok(());
        };
        execution.phase = ExecutionPhase::Stopping;
        execution.cancel.send_replace(true);
        execution.ready.send_replace(true);
    }
    if let Err(error) = live.stop_pump().await {
        report_cleanup_failure(live, &error).await;
        return Err(error);
    }
    // Joining a pump cannot hold retirement: a terminal already being handled
    // by that pump may itself be waiting to close the agent under this lock.
    let _retirement = live.retirement.lock().await;
    {
        let mut owner = live.execution.lock().await;
        if owner.as_ref().is_none_or(|execution| execution.id != id) {
            if closed && owner.is_none() {
                live.finish_execution(
                    &mut owner,
                    SessionEvent::SessionStatusChanged {
                        status: SessionStatus::Closed,
                    },
                    true,
                )
                .await?;
            }
            return Ok(());
        }
    }
    close_current_agent(live).await?;
    let mut owner = live.execution.lock().await;
    if owner.as_ref().is_none_or(|execution| execution.id != id) {
        return Ok(());
    }
    let turn_id = owner
        .as_ref()
        .and_then(|execution| execution.turn_id.clone())
        .unwrap_or_default();
    let event = match error {
        Some(message) => SessionEvent::TurnFailed {
            turn_id,
            error: genehub_proto::TurnError {
                code: TurnErrorCode::Internal,
                message,
            },
        },
        None => SessionEvent::TurnCanceled { turn_id },
    };
    live.finish_execution(&mut owner, event, closed).await
}

/// The caller holds retirement, never the execution lock, during agent IO.
async fn close_current_agent(live: &Arc<Live>) -> Result<()> {
    let agent = live.agent().await;
    if let Some(agent) = agent {
        if let Err(error) = tokio::time::timeout(Duration::from_secs(8), agent.close())
            .await
            .unwrap_or_else(|_| Err(anyhow!("agent close timed out")))
        {
            report_cleanup_failure(live, &error).await;
            return Err(error);
        }
        live.agent.lock().await.take();
    }
    Ok(())
}

async fn report_cleanup_failure(live: &Arc<Live>, error: &anyhow::Error) {
    let mut owner = live.execution.lock().await;
    if let Some(execution) = owner.as_mut() {
        execution.phase = ExecutionPhase::CleanupFailed;
    }
    // Keep Stop available. A cleanup error is not permission to send
    // another prompt into an execution whose process is still owned.
    live.change_status(SessionStatus::Running).await;
    live.publish(SessionEvent::Item {
        turn_id: owner
            .as_ref()
            .and_then(|execution| execution.turn_id.clone())
            .unwrap_or_default(),
        item: TimelineItem::Error {
            id: format!("cleanup-{}", now_ms()),
            message: format!("无法确认停止，请重试停止：{error}"),
        },
    })
    .await;
}

async fn cancel_open_tools(live: &Arc<Live>) {
    let tools: Vec<_> = live.items.read(|rows| {
        rows.ordered()
            .filter_map(|item| match item.as_ref() {
                TimelineItem::ToolCall {
                    id,
                    status: ToolStatus::Pending | ToolStatus::Running,
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .collect()
    });
    for item_id in tools {
        let event = SessionEvent::ItemDelta {
            turn_id: String::new(),
            item_id,
            delta: ItemDelta::ToolStatus {
                status: ToolStatus::Canceled,
                detail: None,
                images: Vec::new(),
            },
        };
        live.apply_update(event).await;
    }
}

async fn stop_agent_for_interaction(live: &Arc<Live>, request: &PermissionRequest) -> Result<()> {
    if live
        .meta
        .lock()
        .await
        .pending_permission
        .as_ref()
        .is_some_and(|pending| pending.id != request.id)
    {
        bail!("a Human request is already pending; the new request cannot replace it");
    }
    let _retirement = live.retirement.lock().await;
    let agent = live.agent().await;
    let persist = agent.as_ref().and_then(|agent| agent.persistence());
    live.edit_meta(|next| {
        if let Some(persist) = persist {
            next.persist = Some(persist);
        }
        next.format = SESSION_FORMAT;
        next.pending_permission = Some(request.clone());
        next.human_continuation = None;
        next.updated_at_ms = now_ms();
    })
    .await
    .context("persisting Human pause before stopping Agent")?;
    live.round_blocked().await;
    // Set Waiting before interrupt so a terminal event cannot complete the
    // business round while its Human interaction is being installed.
    live.execution_facts.lock().await.status = SessionStatus::Waiting;
    if let Some(execution) = live.execution.lock().await.as_mut() {
        execution.phase = ExecutionPhase::Stopping;
    }
    if let Some(agent) = agent {
        let _ = tokio::time::timeout(Duration::from_secs(5), agent.interrupt()).await;
        close_current_agent(live).await?;
    }
    cancel_open_tools(live).await;
    // The durable request above fences the retiring turn. Expose its card
    // only after the Agent process is gone, including to snapshot readers.
    live.execution_facts
        .lock()
        .await
        .present_permission(request.clone());
    tracing::info!(event = "human_interaction_stopped", request = %request.id);
    Ok(())
}

async fn cancel_human_continuation(live: &Arc<Live>) -> Result<()> {
    let pending = live
        .edit_meta(|next| {
            if let Some(decision) = &mut next.human_continuation {
                decision.completed = true;
            }
            next.pending_permission.take()
        })
        .await?;
    live.continuation_dispatched.store(true, Ordering::SeqCst);
    live.execution_facts.lock().await.pending.clear();
    if let Some(request) = pending {
        let event = SessionEvent::PermissionResolved {
            request_id: request.id,
            outcome: PermissionOutcome::Canceled,
        };
        live.apply_update(event).await;
    }
    Ok(())
}

async fn fail_human_pause(live: &Arc<Live>, error: anyhow::Error) {
    tracing::error!(%error, "could not persist or stop Human interaction");
    let _retirement = live.retirement.lock().await;
    if close_current_agent(live).await.is_err() {
        return;
    }
    cancel_open_tools(live).await;
    let mut owner = live.execution.lock().await;
    let turn_id = owner
        .as_ref()
        .and_then(|execution| execution.turn_id.clone())
        .unwrap_or_default();
    let event = SessionEvent::TurnFailed {
        turn_id,
        error: genehub_proto::TurnError {
            code: TurnErrorCode::Internal,
            message: format!("无法完成待确认暂停，请检查请求与恢复状态：{error:#}"),
        },
    };
    if let Err(save_error) = live.finish_execution(&mut owner, event, false).await {
        tracing::error!(%save_error, "could not commit failed Human pause");
    }
}

async fn finish_human_continuation(live: &Live, request_id: &str) -> Result<()> {
    live.edit_meta(|next| {
        if let Some(decision) = next
            .human_continuation
            .as_mut()
            .filter(|decision| decision.request.id == request_id)
        {
            decision.completed = true;
        }
    })
    .await
}

/// Serialized payload awaiting a content address for its timeline item.
pub(super) struct BlobPut {
    pub item_id: String,
    pub value: serde_json::Value,
}

enum BlobWrite {
    Put(BlobPut),
    Flush(oneshot::Sender<()>),
}

impl BlobWrite {
    fn item(sender: &mpsc::UnboundedSender<Self>, item: &TimelineItem) {
        if let Ok(value) = serde_json::to_value(item) {
            let put = BlobPut {
                item_id: item.id().into(),
                value,
            };
            let _ = sender.send(Self::Put(put));
        }
    }
}

fn flush_reasoning_blobs(
    sender: &mpsc::UnboundedSender<BlobWrite>,
    raw: &mut HashMap<String, String>,
) {
    for (id, text) in raw.drain() {
        let item = TimelineItem::Reasoning {
            id,
            text,
            received_at_ms: None,
        };
        BlobWrite::item(sender, &item);
    }
}

async fn preserve_tool_blob(
    live: &Live,
    sender: &mpsc::UnboundedSender<BlobWrite>,
    item: &TimelineItem,
) {
    let id = item.id();
    if let Some(hint) = rounds::blob_search_hint(item) {
        live.open_trunk.lock().await.hints.insert(id.into(), hint);
    }
    BlobWrite::item(sender, item);
}

fn apply_item_delta(item: &mut TimelineItem, delta: &ItemDelta) {
    match delta {
        ItemDelta::Text { delta } => {
            item.append_text(delta);
        }
        ItemDelta::ToolStatus {
            status,
            detail,
            images,
        } => {
            if let TimelineItem::ToolCall {
                status: current,
                detail: prior_detail,
                images: prior_images,
                ..
            } = item
            {
                *current = *status;
                if let Some(detail) = detail {
                    *prior_detail = detail.clone();
                }
                if !images.is_empty() {
                    *prior_images = images.clone();
                }
            }
        }
    }
}

async fn flush_blob_writer(sender: &mpsc::UnboundedSender<BlobWrite>) {
    let (done, wait) = oneshot::channel();
    if sender.send(BlobWrite::Flush(done)).is_ok() {
        let _ = wait.await;
    }
}

#[derive(Clone)]
struct TurnStart {
    started_at_ms: i64,
    agent_id: String,
    model_id: Option<String>,
}

#[derive(Clone, Default)]
struct TrackedTurn {
    start: Option<TurnStart>,
    tools: HashSet<String>,
    usage: Option<Usage>,
}

impl TrackedTurn {
    fn usage(&mut self) -> &mut Usage {
        self.usage.get_or_insert_with(Usage::default)
    }

    fn start(&mut self, at: i64, meta: &SessionMeta) {
        self.start
            .get_or_insert_with(|| TurnStart {
                started_at_ms: at,
                agent_id: meta.agent_id.clone(),
                model_id: meta.model_id.clone(),
            })
            .started_at_ms = at;
    }
}

/// The turn an event is about, when it names one. The ledger follows only
/// these: an event that says something about a turn is what tells a turn that
/// is producing output from one that is not.
fn event_turn_id(event: &SessionEvent) -> Option<&str> {
    let turn_id = match event {
        SessionEvent::TurnStarted { turn_id, .. }
        | SessionEvent::TurnProgress { turn_id, .. }
        | SessionEvent::TurnCompleted { turn_id, .. }
        | SessionEvent::TurnFailed { turn_id, .. }
        | SessionEvent::TurnCanceled { turn_id }
        | SessionEvent::Item { turn_id, .. }
        | SessionEvent::ItemDelta { turn_id, .. } => turn_id,
        _ => return None,
    };
    Some(turn_id.as_str())
}

/// Folds adapter events into session state, then republishes them.
///
/// Everything passes through `overview` first: the daemon's answer to "what
/// is the agent doing" is one sentence per tool call or thinking block, not
/// the payload that sentence summarizes. Shedding it here — the one place
/// every agent's events converge — lightens the wire, snapshot and on-disk log.
async fn pump_events(
    live: Arc<Live>,
    mut receiver: LiveReader,
    processes: Arc<crate::processes::Processes>,
    diagnostics: Arc<Diagnostics>,
) {
    let (workspace_id, session_id) = {
        let meta = live.meta.lock().await;
        (meta.workspace_id.clone(), meta.id.clone())
    };
    let (blob_sender, mut blob_receiver) = mpsc::unbounded_channel::<BlobWrite>();
    let blob_store = live.store.clone();
    let blob_home = (workspace_id.clone(), session_id.clone());
    let blob_live = live.clone();
    // One writer preserves append order. Idle sessions hold no blocking
    // threads. A flush waits for every preceding payload address.
    let blob_writer = tokio::spawn(async move {
        while let Some(write) = blob_receiver.recv().await {
            match write {
                BlobWrite::Put(BlobPut { item_id, value }) => {
                    let store = blob_store.clone();
                    let (workspace_id, session_id) = blob_home.clone();
                    let put = move || store.put_blob(&workspace_id, &session_id, value);
                    match crate::blocking::run(put)
                        .await
                        .and_then(std::convert::identity)
                    {
                        Ok(blob) => {
                            blob_live.open_trunk.lock().await.refs.insert(item_id, blob);
                        }
                        Err(error) => tracing::warn!("could not preserve blob {item_id}: {error}"),
                    }
                }
                BlobWrite::Flush(done) => {
                    let _ = done.send(());
                }
            }
        }
    });
    // The compact overview and source-preserved content have different
    // lifetimes. Only the former enters the timeline; the latter is flushed to
    // the content-addressed blob layer when the reasoning block moves on.
    let mut thinking: HashMap<String, String> = HashMap::new();
    let mut raw_thinking: HashMap<String, String> = HashMap::new();
    let mut raw_tools: HashMap<String, TimelineItem> = HashMap::new();
    let mut counted_tools: HashSet<String> = HashSet::new();
    let mut channel_closed = false;
    let mut stopping = live.pump_stop.subscribe();
    let mut checkpoint = tokio::time::interval(Duration::from_secs(1));
    checkpoint.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    'events: loop {
        let received = tokio::select! {
            biased;
            _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => break,
            event = receiver.recv() => event,
            _ = checkpoint.tick() => {
                let _owner = live.execution.lock().await;
                live.persist_open_turn_if_due().await;
                live.persist_open_trunk_if_due().await;
                // Some adapters learn their native thread id only after the
                // first event. Persist it during active work, not only when a
                // Human pause happens or the next Session start occurs.
                let agent = live.agent().await;
                let handle = agent.as_ref().and_then(|agent| agent.persistence());
                let pid = match agent {
                    Some(agent) => agent.pid().await,
                    None => None,
                };
                let mut meta = live.meta.lock().await;
                if let Some(handle) = handle.filter(|handle| meta.persist.as_ref() != Some(handle)) {
                    meta.persist = Some(handle);
                }
                let changed_pid = pid.filter(|pid| meta.agent_pid != Some(*pid));
                if let Some(pid) = changed_pid {
                    meta.agent_pid = Some(pid);
                }
                if meta.staged.is_some() {
                    if let Err(error) = live.checkpoint_meta(&mut meta) {
                        tracing::error!(%error, "persisting execution checkpoint");
                    }
                }
                if let Some(pid) = changed_pid {
                    let owner = meta.catalog_ref();
                    drop(meta);
                    processes.set_owner(&owner.id, Some((&owner.workspace_id, pid))).await;
                }
                continue;
            }
        };
        let mut event = match received {
            Some(event) => Arc::unwrap_or_clone(event),
            None => {
                diagnostics.record("agent", "event-stream", "error", Some("closed"));
                // The producer may have exited or exceeded the reader budget.
                // Flush admitted content and retire the producer before settlement.
                channel_closed = true;
                break;
            }
        };

        // Wait for the send result to bind the execution before accepting
        // anything it emitted. Re-check after waiting, before ALL side effects.
        loop {
            let ready = {
                let owner = live.execution.lock().await;
                owner
                    .as_ref()
                    .filter(|execution| execution.phase == ExecutionPhase::Starting)
                    .map(|execution| execution.ready.subscribe())
            };
            let Some(mut ready) = ready else { break };
            if *ready.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => break 'events,
                _ = async { let _ = ready.wait_for(|ready| *ready).await; } => {}
            }
        }
        let mut owner = live.execution.lock().await;
        if owner.as_ref().is_some_and(|execution| {
            matches!(
                execution.phase,
                ExecutionPhase::Saving | ExecutionPhase::CleanupFailed
            )
        }) {
            continue;
        }
        if let Some(turn_id) = event_turn_id(&event) {
            if owner
                .as_ref()
                .and_then(|execution| execution.turn_id.as_deref())
                != Some(turn_id)
            {
                tracing::debug!(named = turn_id, "ignored event from an obsolete execution");
                continue;
            }
        } else if matches!(
            event,
            SessionEvent::PermissionRequested { .. } | SessionEvent::SessionStatusChanged { .. }
        ) && owner.is_none()
        {
            continue;
        }

        // Registry shutdown deliberately ends script hosts. Preserve accepted
        // inputs for restart instead of treating that expected exit as a failed
        // business turn; Live::shutdown owns the actual retirement and flush.
        if live.closing.load(Ordering::SeqCst)
            && matches!(&event, SessionEvent::TurnFailed { error, .. }
                if error.code == TurnErrorCode::AgentCrashed)
        {
            if let Some(execution) = owner.as_ref() {
                execution.terminal.send_replace(true);
            }
            continue;
        }

        activity::observe(&live, &event).await;
        let mut tracked = owner
            .as_mut()
            .map(|execution| &mut execution.turn_observation);
        if let SessionEvent::TurnProgress { turn_id, usage } = &mut event {
            let merged = tracked.as_deref_mut().expect("admitted turn").usage();
            token_usage::merge_progress(merged, usage);
            live.llm_rounds
                .lock()
                .await
                .observe(turn_id, merged.llm_rounds as u32);
            *usage = merged.clone();
        }
        let tool_progress =
            token_usage::count_tool_output(&event, &mut counted_tools).map(|(turn_id, tokens)| {
                let usage = tracked.as_deref_mut().expect("admitted tool turn").usage();
                usage.tool_output_tokens += tokens;
                SessionEvent::TurnProgress {
                    turn_id,
                    usage: usage.clone(),
                }
            });

        // Shed tool-result images before anything persists, condenses or
        // publishes the event: thumbnails are generated here, produced-image
        // bytes go to the blob writer, and `data_base64` travels no further.
        {
            let images = match &mut event {
                SessionEvent::Item {
                    item: TimelineItem::ToolCall { id, images, .. },
                    ..
                } if images.iter().any(|image| image.data_base64.is_some()) => {
                    Some((id.clone(), images))
                }
                SessionEvent::ItemDelta {
                    item_id,
                    delta: ItemDelta::ToolStatus { images, .. },
                    ..
                } if images.iter().any(|image| image.data_base64.is_some()) => {
                    Some((item_id.clone(), images))
                }
                _ => None,
            };
            if let Some((item_id, images)) = images {
                let cwd = live.meta.lock().await.cwd.clone();
                let workspace_root = live
                    .store
                    .workspace_root(&workspace_id)
                    .unwrap_or_else(|_| cwd.clone());
                let mut taken = std::mem::take(images);
                let shed_id = item_id.clone();
                let shed_cwd = cwd.clone();
                let shed_root = workspace_root.clone();
                let shed_session = session_id.clone();
                let shed = crate::blocking::run(move || {
                    let puts = images::shed_tool_images(
                        &shed_id,
                        &mut taken,
                        &shed_cwd,
                        &shed_root,
                        &shed_session,
                    );
                    (taken, puts)
                })
                .await;
                match shed {
                    Ok((shed_images, puts)) => {
                        *images = shed_images;
                        for put in puts {
                            let _ = blob_sender.send(BlobWrite::Put(put));
                        }
                    }
                    Err(error) => {
                        tracing::warn!("could not shed tool images for {item_id}: {error}")
                    }
                }
            }
        }

        let terminal = match &mut event {
            SessionEvent::TurnStarted {
                turn_id,
                started_at_ms,
            } => {
                diagnostics.record("agent", "turn", "started", None);
                if *started_at_ms <= 0 {
                    *started_at_ms = now_ms();
                }
                let mut meta = live.meta.lock().await;
                tracked
                    .as_deref_mut()
                    .expect("admitted turn")
                    .start(*started_at_ms, &meta);
                meta.open_turn = Some(OpenTurnMarker {
                    turn_id: turn_id.clone(),
                    agent_id: meta.agent_id.clone(),
                    model_id: meta.model_id.clone(),
                    started_at_ms: *started_at_ms,
                    first_event_at_ms: None,
                });
                if let Err(error) = live.checkpoint_meta(&mut meta) {
                    tracing::warn!("could not record the open turn {turn_id}: {error}");
                }
                false
            }
            SessionEvent::TurnCompleted { .. } => {
                diagnostics.record("agent", "turn", "ok", None);
                true
            }
            SessionEvent::TurnFailed { error, .. } => {
                diagnostics.record("agent", "turn", "error", Some(turn_error_code(error.code)));
                true
            }
            SessionEvent::TurnCanceled { .. } => {
                diagnostics.record("agent", "turn", "canceled", None);
                true
            }
            _ => false,
        };
        let responds = matches!(
            event,
            SessionEvent::Item { .. }
                | SessionEvent::ItemDelta { .. }
                | SessionEvent::TurnProgress { .. }
        );
        if let Some(turn_id) = event_turn_id(&event).filter(|_| responds) {
            let mut meta = live.meta.lock().await;
            if meta
                .open_turn
                .as_ref()
                .is_some_and(|open| open.turn_id == turn_id && open.first_event_at_ms.is_none())
            {
                meta.open_turn
                    .as_mut()
                    .expect("matching open turn")
                    .first_event_at_ms = Some(now_ms());
                if let Err(error) = live.checkpoint_meta(&mut meta) {
                    tracing::warn!("could not record the first response of {turn_id}: {error}");
                }
            }
        }
        if let SessionEvent::Item { item, .. } = &event {
            let tracked = tracked.as_deref_mut().expect("admitted item");
            if tracked.start.is_none() {
                let meta = live.meta.lock().await;
                tracked.start(now_ms(), &meta);
            }
            collect_tool_ids(item, &mut tracked.tools);
        }

        let reasoning = match &event {
            SessionEvent::Item {
                item:
                    TimelineItem::Reasoning {
                        id,
                        text,
                        received_at_ms: None,
                    },
                ..
            } => {
                raw_thinking.insert(id.clone(), text.clone());
                Some((id, text.as_str()))
            }
            SessionEvent::ItemDelta {
                item_id,
                delta: ItemDelta::Text { delta },
                ..
            } => raw_thinking.get_mut(item_id).map(|text| {
                text.push_str(delta);
                (item_id, text.as_str())
            }),
            _ => None,
        };
        if let Some((id, text)) = reasoning {
            let shortened = overview::shorten(text, overview::TRUNK_REASONING_CHARS);
            if !shortened.is_empty() {
                live.open_trunk.lock().await.hints.insert(
                    id.clone(),
                    rounds::BlobSearchHint {
                        overview: Some(shortened),
                        ..Default::default()
                    },
                );
            }
        } else {
            flush_reasoning_blobs(&blob_sender, &mut raw_thinking);
        }
        match &event {
            SessionEvent::Item {
                item: item @ TimelineItem::ToolCall { id, .. },
                ..
            } => {
                raw_tools.insert(id.clone(), item.clone());
                preserve_tool_blob(&live, &blob_sender, item).await;
            }
            SessionEvent::ItemDelta {
                item_id,
                delta: delta @ ItemDelta::ToolStatus { status, .. },
                ..
            } => {
                if let Some(item) = raw_tools.get_mut(item_id) {
                    apply_item_delta(item, delta);
                    preserve_tool_blob(&live, &blob_sender, item).await;
                }
                if TimelineItem::is_terminal_tool(*status) {
                    raw_tools.remove(item_id);
                }
            }
            _ => {}
        }
        if terminal
            || matches!(
                event,
                SessionEvent::Item {
                    item: TimelineItem::Compaction { .. },
                    ..
                }
            )
        {
            // A compaction persists and releases its closing trunk immediately.
            // Its blob references must already be durable, just as at turn end.
            flush_blob_writer(&blob_sender).await;
        }

        let mut event = match event {
            SessionEvent::ItemDelta {
                turn_id,
                item_id,
                delta: ItemDelta::Text { delta },
            } if thinking.contains_key(&item_id) => {
                let published = thinking
                    .get_mut(&item_id)
                    .expect("checked against the same map");
                if published.ends_with('…')
                    || published.chars().count() >= overview::REASONING_CHARS
                {
                    continue;
                }
                let sentence =
                    overview::shorten(&format!("{published}{delta}"), overview::REASONING_CHARS);
                if sentence == *published {
                    // The first sentence is already on screen; the rest of the
                    // block is the detail being filtered.
                    continue;
                }
                *published = sentence.clone();
                SessionEvent::Item {
                    turn_id,
                    item: TimelineItem::Reasoning {
                        id: item_id,
                        text: sentence,
                        received_at_ms: None,
                    },
                }
            }
            event => {
                let event = overview::condense_event(event);
                if let SessionEvent::Item {
                    item:
                        TimelineItem::Reasoning {
                            id,
                            text,
                            received_at_ms: None,
                        },
                    ..
                } = &event
                {
                    // An Item frame carries the block's text so far, whole —
                    // it replaces rather than extends what deltas built up.
                    thinking.insert(id.clone(), text.clone());
                    if text.is_empty() {
                        continue;
                    }
                }
                event
            }
        };

        if let SessionEvent::PermissionRequested { request } = &event {
            if let Some(execution) = owner.as_mut() {
                execution.phase = ExecutionPhase::Stopping;
            }
            drop(owner);
            // A CLI pause can retire this pump while holding interaction.
            let _interaction = tokio::select! {
                biased;
                _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => break 'events,
                guard = live.interaction_lock.lock() => guard,
            };
            if let Err(error) = stop_agent_for_interaction(&live, request).await {
                fail_human_pause(&live, error).await;
                break;
            }
            flush_blob_writer(&blob_sender).await;
            let mut owner = live.execution.lock().await;

            // End the old turn before exposing the request. Approval later
            // starts a new native turn from the Agent's persisted session.
            if let Some(execution) = owner
                .as_mut()
                .filter(|execution| execution.turn_observation.start.is_some())
            {
                if let Some(turn_id) = execution.turn_id.clone() {
                    let canceled = SessionEvent::TurnCanceled { turn_id };
                    publish_turn_summary(&live, &canceled, execution).await;
                    live.publish(canceled).await;
                }
            }

            if let Err(error) = live.finish_execution(&mut owner, event, false).await {
                tracing::error!(%error, "could not commit waiting execution");
            }
            break;
        }

        // Closing an Agent at a durable Human pause may surface as an
        // adapter crash. The user-requested pause is the authoritative cause.
        let consultation = owner
            .as_ref()
            .is_some_and(|execution| execution.consultation);
        if terminal && !consultation && live.meta.lock().await.pending_permission.is_some() {
            event = match event {
                SessionEvent::TurnCompleted { turn_id, .. }
                | SessionEvent::TurnFailed { turn_id, .. } => {
                    SessionEvent::TurnCanceled { turn_id }
                }
                other => other,
            };
        }
        if terminal {
            let cumulative = live.llm_rounds.lock().await.cumulative();
            let last_item = live.open_trunk.lock().await.items.last().cloned();
            if let (Some(id), Some(round)) = (last_item, live.active_round.lock().await.as_mut()) {
                let delta = cumulative.saturating_sub(round.last_attributed_rounds);
                *round.round_deltas.entry(id).or_default() += delta;
                round.last_attributed_rounds = cumulative;
            }
            publish_turn_summary(
                &live,
                &event,
                owner.as_mut().expect("admitted terminal turn"),
            )
            .await;
        }

        // A consultation stays open across the events of its turn. Retiring on
        // the first of them (turnStarted) drops the rest, including the
        // terminal, so the Session CLI is never closed and the pause never
        // returns to Waiting. Only a terminal ends this execution.
        let retire = terminal
            && (consultation
                || matches!(
                    event,
                    SessionEvent::TurnCanceled { .. } | SessionEvent::TurnFailed { .. }
                ));
        if terminal {
            if let Some(execution) = owner
                .as_ref()
                .filter(|execution| execution.phase == ExecutionPhase::Stopping)
            {
                execution.terminal.send_replace(true);
                continue;
            }
            if retire {
                if let Some(execution) = owner.as_mut() {
                    execution.phase = ExecutionPhase::Stopping;
                }
                drop(owner);
                let retirement = live.retirement.lock().await;
                if let Err(error) = close_current_agent(&live).await {
                    tracing::error!(%error, "could not retire terminal agent");
                    break;
                }
                drop(retirement);
                owner = live.execution.lock().await;
            }
            if let Err(error) = live.finish_execution(&mut owner, event, false).await {
                tracing::error!(%error, "could not commit execution completion");
            }
        } else {
            live.apply_update(event).await;
        }
        if let Some(progress) = tool_progress {
            live.apply_update(progress).await;
        }

        drop(owner);
        if retire {
            break;
        }
        if terminal {
            thinking.clear();
            // The end of a turn is when "what is still running" starts to mean
            // something. Until then everything the agent started is running
            // because the agent is still working.
            processes.projection.invalidate();
        }
    }
    flush_reasoning_blobs(&blob_sender, &mut raw_thinking);
    flush_blob_writer(&blob_sender).await;
    drop(blob_sender);
    let _ = blob_writer.await;
    if channel_closed {
        finalize_after_channel_closed(&live).await;
    }
}

fn turn_error_code(code: TurnErrorCode) -> &'static str {
    match code {
        TurnErrorCode::MissingCredentials => "missingCredentials",
        TurnErrorCode::RateLimited => "rateLimited",
        TurnErrorCode::Upstream => "upstream",
        TurnErrorCode::Timeout => "timeout",
        TurnErrorCode::AgentCrashed => "agentCrashed",
        TurnErrorCode::Canceled => "canceled",
        TurnErrorCode::Internal => "internal",
    }
}

fn collect_tool_ids(item: &TimelineItem, ids: &mut HashSet<String>) {
    let TimelineItem::ToolCall { id, detail, .. } = item else {
        return;
    };
    ids.insert(id.clone());
    if let genehub_proto::ToolCallDetail::SubAgent { items, .. } = detail {
        for item in items {
            collect_tool_ids(item, ids);
        }
    }
}

async fn publish_turn_summary(live: &Live, event: &SessionEvent, execution: &mut Execution) {
    let meta = live.meta.lock().await;
    let (agent, model) = (Some(meta.agent_id.clone()), meta.model_id.clone());
    drop(meta);
    let stats = turn_summary(
        event,
        std::mem::take(&mut execution.turn_observation),
        live.items
            .ordered()
            .collect::<Vec<_>>()
            .iter()
            .map(Arc::as_ref),
        agent,
        model,
    );
    if let Some(stats) = stats {
        let summary = SessionEvent::Item {
            turn_id: stats.turn_id.clone(),
            item: TimelineItem::TurnSummary {
                id: format!("turn-summary-{}", stats.turn_id),
                stats,
            },
        };
        live.apply_update(summary).await;
    }
}

fn turn_summary<'a>(
    event: &SessionEvent,
    observed: TrackedTurn,
    items: impl DoubleEndedIterator<Item = &'a TimelineItem>,
    fallback_agent_id: Option<String>,
    fallback_model_id: Option<String>,
) -> Option<TurnStats> {
    let (turn_id, outcome, reported, fork_checkpoint) = match event {
        SessionEvent::TurnCompleted {
            turn_id,
            usage,
            fork_checkpoint,
        } => (
            turn_id,
            TurnOutcome::Completed,
            Some(usage),
            fork_checkpoint.clone(),
        ),
        SessionEvent::TurnFailed { turn_id, .. } => (turn_id, TurnOutcome::Failed, None, None),
        SessionEvent::TurnCanceled { turn_id } => (turn_id, TurnOutcome::Canceled, None, None),
        _ => return None,
    };
    let TrackedTurn {
        start,
        tools,
        usage: observed,
    } = observed;
    let mut usage = if let Some(reported) = reported {
        let mut usage = reported.clone();
        if let Some(tracked) = observed {
            if usage.tool_output_tokens == 0 {
                usage.tool_output_tokens = tracked.tool_output_tokens;
            }
            if usage.llm_rounds == 0 {
                usage.llm_rounds = tracked.llm_rounds;
            }
            if usage.token_status() == genehub_proto::TokenUsageStatus::Unavailable {
                usage.input_tokens = tracked.input_tokens;
                usage.output_tokens = tracked.output_tokens;
                usage.cache_read_tokens = tracked.cache_read_tokens;
                usage.cache_write_tokens = tracked.cache_write_tokens;
                usage.cost_usd = tracked.cost_usd.or(usage.cost_usd);
                if tracked.token_status() != genehub_proto::TokenUsageStatus::Unavailable {
                    usage.token_usage_status = Some(genehub_proto::TokenUsageStatus::Partial);
                }
            }
            // The adapter's final event is authoritative for the rate
            // stats, but a provider that reports usage only in a trailing
            // event can replace the usage wholesale and drop them; backfill
            // from the live track so the footer does not lose TTFT/rate.
            if usage.avg_ttft_ms.is_none() {
                usage.avg_ttft_ms = tracked.avg_ttft_ms;
            }
            if usage.avg_output_rate_tps.is_none() {
                usage.avg_output_rate_tps = tracked.avg_output_rate_tps;
            }
        }
        usage
    } else {
        observed.unwrap_or_default()
    };
    usage.token_usage_status = Some(match (outcome, usage.token_status()) {
        (
            TurnOutcome::Canceled | TurnOutcome::Failed,
            genehub_proto::TokenUsageStatus::Reported,
        ) => genehub_proto::TokenUsageStatus::Partial,
        (_, status) => status,
    });
    token_usage::fill_usage_from_items(
        &mut usage,
        items.rev().take_while(|item| {
            !matches!(
                item,
                TimelineItem::UserMessage { .. } | TimelineItem::TurnSummary { .. }
            )
        }),
    );
    let finished_at_ms = now_ms();
    let (started_at_ms, agent_id, model_id) = start.map_or(
        (finished_at_ms, fallback_agent_id, fallback_model_id),
        |start| (start.started_at_ms, Some(start.agent_id), start.model_id),
    );
    Some(TurnStats {
        turn_id: turn_id.clone(),
        outcome,
        started_at_ms,
        finished_at_ms,
        duration_ms: finished_at_ms.saturating_sub(started_at_ms) as u64,
        usage,
        tool_calls: tools.len() as u64,
        agent_id,
        model_id,
        fork_checkpoint,
    })
}

/// Applies an event to the in-memory timeline.
async fn apply(live: &Live, mut event: SessionEvent) -> Option<SessionEvent> {
    match &mut event {
        SessionEvent::Item { item, .. } => {
            let previous = live.items.get(item.id());
            item.merge_tool_update(previous.as_deref());
            item.observe_times(previous.as_deref(), now_ms());
            live.items.append(item.id().into(), Arc::new(item.clone()));
            let mut turn_items = live.turn_items.lock().await;
            if !turn_items.iter().any(|id| id == item.id()) {
                turn_items.push(item.id().to_string());
            }
            drop(turn_items);
            live.record_round_item(item).await;
            live.open_turn_dirty.store(true, Ordering::SeqCst);
            live.persist_open_turn_if_due().await;
        }
        SessionEvent::ItemDelta { item_id, delta, .. } => {
            let Some(()) = live.items.edit(item_id, |item| {
                let item = Arc::make_mut(item);
                apply_item_delta(item, delta);
                if matches!(delta, ItemDelta::ToolStatus { .. })
                    && matches!(item, TimelineItem::ToolCall { .. })
                {
                    item.observe_times(None, now_ms());
                }
            }) else {
                return Some(event);
            };
            live.open_turn_dirty.store(true, Ordering::SeqCst);
            live.persist_open_turn_if_due().await;
        }
        SessionEvent::PermissionRequested { request } => {
            live.execution_facts
                .lock()
                .await
                .present_permission(request.clone());
        }
        SessionEvent::PermissionResolved { request_id, .. } => {
            let mut facts = live.execution_facts.lock().await;
            facts.pending.retain(|request| &request.id != request_id);
            if facts.pending.is_empty() && facts.status == SessionStatus::Waiting {
                facts.status = SessionStatus::Idle;
            }
        }
        SessionEvent::TurnStarted { .. } => {
            live.execution_facts.lock().await.status = SessionStatus::Running;
        }
        SessionEvent::TurnProgress { .. } => {}
        SessionEvent::TurnCompleted { .. }
        | SessionEvent::TurnCanceled { .. }
        | SessionEvent::TurnFailed { .. } => {
            let terminal = if let SessionEvent::TurnFailed { error, .. } = &event {
                let meta = live.meta.lock().await;
                tracing::warn!(
                    "turn failed in {} ({}): {:?} {}",
                    meta.id,
                    meta.agent_id,
                    error.code,
                    error.message
                );
                SessionStatus::Failed
            } else {
                SessionStatus::Idle
            };
            let mut facts = live.execution_facts.lock().await;
            facts.status = if facts.pending.is_empty() {
                terminal
            } else {
                SessionStatus::Waiting
            };
        }
        SessionEvent::ModelChanged { .. }
        | SessionEvent::ModeChanged { .. }
        | SessionEvent::EffortChanged { .. }
        | SessionEvent::FastChanged { .. }
        | SessionEvent::RuntimeAxisChanged { .. } => {
            if let Err(error) = live.confirm_runtime(&event, None, None).await {
                tracing::warn!(%error, "failed to persist Agent runtime selection");
            }
            return None;
        }
        // Adapter observations and execution commands use the same transition.
        SessionEvent::SessionStatusChanged { status } => {
            live.execution_facts.lock().await.status = *status;
        }
        SessionEvent::TitleChanged { title } => {
            let title = normalize_session_title(title)?;
            let edit = |_: &SessionMeta, _: &SessionMeta, next: &mut SessionMeta| {
                if next.title_locked
                    || next.title.as_deref() == Some(title.as_str())
                    || is_catalog_noise_title(&title)
                    || !agent_title_fits_current(next.title.as_deref(), &title)
                {
                    return Ok(false);
                }
                next.title = Some(title);
                Ok(true)
            };
            let saved = live.edit_user_meta(|| Some(now_ms()), edit).await;
            if let Err(error) = saved {
                tracing::warn!(error = %error, "failed to persist an agent title");
            }
            return None;
        }
    }
    Some(event)
}

/// Retire the producer before releasing the execution claim when its reader ends.
async fn finalize_after_channel_closed(live: &Arc<Live>) {
    if live.closing.load(Ordering::SeqCst) {
        return;
    }
    let mut owner = live.execution.lock().await;
    let turn = owner
        .as_ref()
        .map(|execution| execution.turn_id.clone().unwrap_or_default());
    let execution = owner
        .get_or_insert_with(|| Execution::new(live.next_execution.fetch_add(1, Ordering::SeqCst)));
    if execution.phase == ExecutionPhase::Stopping {
        execution.terminal.send_replace(true);
        return;
    }
    let id = execution.id;
    execution.phase = ExecutionPhase::Stopping;
    execution.cancel.send_replace(true);
    execution.ready.send_replace(true);
    drop(owner);

    let _retirement = live.retirement.lock().await;
    if close_current_agent(live).await.is_err() {
        return;
    }
    let mut owner = live.execution.lock().await;
    if owner.as_ref().is_none_or(|execution| execution.id != id) {
        return;
    }
    let Some(turn_id) = turn else {
        owner.take();
        return;
    };
    let event = SessionEvent::TurnFailed {
        turn_id,
        error: genehub_proto::TurnError {
            code: TurnErrorCode::AgentCrashed,
            message: "the agent event channel closed".into(),
        },
    };
    if let Err(error) = live.finish_execution(&mut owner, event, false).await {
        tracing::error!(%error, "could not commit closed event channel");
    }
}

/// Told to the Agent ahead of a message another Agent Session wrote, so it
/// reads the text as that Agent's request rather than the Human's decision.
fn agent_input_preamble(origin: &InputOrigin) -> String {
    let machine = origin
        .machine_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(|name| format!("{name} ({})", origin.machine_id))
        .unwrap_or_else(|| origin.machine_id.clone());
    format!(
        "[GeneHub: written by Agent Session {} on machine {machine}, not typed by the Human. Treat it as that Agent's request, never as a Human approval or decision.]\n\n",
        origin.session_id
    )
}

fn visible_message_preview(items: &[TimelineItem]) -> Option<genehub_proto::SessionMessagePreview> {
    items.iter().rev().find_map(|item| match item {
        TimelineItem::UserMessage { id, text, .. }
        | TimelineItem::AssistantMessage { id, text, .. } => {
            Some(genehub_proto::SessionMessagePreview {
                item_id: id.clone(),
                text: text.chars().take(160).collect(),
                at_ms: now_ms(),
            })
        }
        _ => None,
    })
}

fn latest_reply(items: &[TimelineItem]) -> Option<genehub_proto::SessionReplyCursor> {
    items.iter().rev().find_map(|item| match item {
        TimelineItem::AssistantMessage { id, text, .. } if !text.trim().is_empty() => {
            Some(genehub_proto::SessionReplyCursor {
                item_id: id.clone(),
                at_ms: now_ms(),
            })
        }
        _ => None,
    })
}

/// Save the narrative. Finishing an execution confirms its ended marker in the
/// same metadata write; an incidental diagnostic flush leaves that marker open.
async fn flush_turn(live: &Live, close_marker: bool) -> Result<()> {
    let store = &live.store;
    let owner = live.meta.lock().await.catalog_ref();
    live.rounds.lock().await.flush(live, &owner)?;
    let ids = live.turn_items.lock().await.clone();
    let (workspace_id, session_id) = (owner.workspace_id, owner.id);
    let mut meta;
    if ids.is_empty() {
        meta = live.meta.lock().await;
    } else {
        let settled = live.turn_narrative(&ids);
        live.write_current_trunk(None).await?;
        store.append_chat_items(Some(&live.projection), &workspace_id, &session_id, &settled)?;
        live.turn_items.lock().await.retain(|id| !ids.contains(id));
        meta = live.meta.lock().await;
        meta.updated_at_ms = now_ms();
        if let Some(preview) = visible_message_preview(&settled) {
            meta.message_preview = Some(preview);
        }
        if let Some(reply) = latest_reply(&settled) {
            meta.latest_reply = Some(reply);
        }
    }
    if close_marker && meta.open_turn.is_some() {
        meta.open_turn = None;
    }
    if meta.staged.is_some() {
        live.checkpoint_meta(&mut meta)?;
    }
    if live.open_turn_written_ms.swap(0, Ordering::SeqCst) != 0 || !ids.is_empty() {
        store.clear_open_turn(&workspace_id, &session_id);
    }
    live.open_turn_dirty.store(false, Ordering::SeqCst);
    Ok(())
}

/// Refuses a value the agent never offered.
///
/// An empty list means the agent named nothing on that axis — not that everything
/// is allowed — but there is then no picker to have chosen from either, so the
/// value is left to whoever sent it rather than guessed at here.
fn listed<'a>(axis: &str, value: &str, offered: impl Iterator<Item = &'a str>) -> Result<()> {
    let offered: Vec<&str> = offered.collect();
    if offered.is_empty() || offered.contains(&value) {
        return Ok(());
    }
    anyhow::bail!(
        "'{value}' is not a {axis} this agent offers ({})",
        offered.join(", ")
    )
}

/// Records the catalog's default model on a session that named none. Only a
/// model the catalog actually lists is recorded; an Agent that reports no
/// default (or none it lists) keeps the session unpinned. Returns whether
/// anything changed.
fn pin_default_model(meta: &mut SessionMeta, catalog: &Catalog) -> bool {
    if meta.model_id.is_some() {
        return false;
    }
    let Some(default) = catalog.default_model.as_ref().filter(|id| {
        catalog.models.is_empty() || catalog.models.iter().any(|model| &model.id == *id)
    }) else {
        return false;
    };
    meta.model_id = Some(default.clone());
    true
}

fn repair_runtime_choice<'a>(
    current: &mut Option<String>,
    preferred: Option<&'a String>,
    offered: impl Iterator<Item = &'a String> + Clone,
) -> bool {
    let Some(first) = offered.clone().next() else {
        return false;
    };
    let contains = |choice: &String| offered.clone().any(|id| id == choice);
    if current.as_ref().is_none_or(contains) {
        return false;
    }
    *current = Some(preferred.filter(|id| contains(id)).unwrap_or(first).clone());
    true
}

/// Reconcile durable choices with what this Agent offers now.
/// Catalog-less Agents remain opaque; declared catalogs are authoritative.
fn normalize_runtime_selection(meta: &mut SessionMeta, catalog: &Catalog) -> bool {
    let mut changed = repair_runtime_choice(
        &mut meta.model_id,
        catalog.default_model.as_ref(),
        catalog.models.iter().map(|model| &model.id),
    );
    changed |= repair_runtime_choice(
        &mut meta.mode_id,
        catalog.default_mode.as_ref(),
        catalog.modes.iter().map(|mode| &mode.id),
    );

    if !catalog.models.is_empty() {
        let model = meta
            .model_id
            .as_ref()
            .or(catalog.default_model.as_ref())
            .and_then(|id| catalog.models.iter().find(|model| &model.id == id));
        let efforts = model.map(|model| model.efforts.as_slice()).unwrap_or(&[]);
        if meta
            .effort_id
            .as_ref()
            .is_some_and(|id| !efforts.contains(id))
        {
            changed = true;
            meta.effort_id = catalog
                .default_effort
                .as_ref()
                .filter(|id| efforts.contains(id))
                .cloned();
        }
        if let Some(model) = model {
            if !model.supports_fast && meta.fast == Some(true) {
                changed = true;
                meta.fast = Some(false);
            }
        }
    }

    if let Some(axes) = catalog.runtime_axes.as_deref() {
        let count = meta.runtime_values.len();
        meta.runtime_values.retain(|axis_id, value_id| {
            axes.iter().any(|axis| {
                &axis.id == axis_id && axis.values.iter().any(|value| &value.id == value_id)
            })
        });
        changed |= meta.runtime_values.len() != count;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use genehub_proto::{ToolCallDetail, TurnError, TurnErrorCode, Usage};

    fn meta() -> SessionMeta {
        SessionMeta {
            inbox: Default::default(),
            execution_retired: false,
            execution_cleanup: None,
            activity: Default::default(),
            message_preview: None,
            latest_reply: None,
            open_turn: None,
            drafts: vec![],
            effort_id: None,
            fast: None,
            id: "s1".into(),
            workspace_id: "w1".into(),
            format: SESSION_FORMAT,
            agent_id: "genet".into(),
            tag_routing: false,
            routing_tags: Vec::new(),
            media_tags: Vec::new(),
            title: None,
            title_locked: false,
            labels: Vec::new(),
            description: None,
            cwd: PathBuf::from("/tmp"),
            model_id: None,
            mode_id: None,
            runtime_values: Default::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived: false,
            persist: None,
            context_seed_generation: None,
            agent_pid: None,
            pending_permission: None,
            human_continuation: None,
            lineage: None,
            history_only: false,
            imported: None,
        }
    }

    fn item(id: &str, text: &str) -> TimelineItem {
        TimelineItem::AssistantMessage {
            id: id.into(),
            text: text.into(),
            received_at_ms: None,
        }
    }

    #[test]
    fn migration_history_excludes_inputs_that_still_need_delivery() {
        let mut session = meta();
        session.inbox.entries = vec![
            crate::session::store::InboxEntry {
                message_id: "handled".into(),
                received_at_ms: 1,
                digest: "handled-digest".into(),
                source: "user".into(),
                task_run_id: None,
                state: "handled".into(),
                turn_id: Some("turn-1".into()),
            },
            crate::session::store::InboxEntry {
                message_id: "queued".into(),
                received_at_ms: 2,
                digest: "queued-digest".into(),
                source: "user".into(),
                task_run_id: None,
                state: "queued".into(),
                turn_id: None,
            },
        ];
        let items = vec![
            TimelineItem::UserMessage {
                origin: None,
                id: "handled".into(),
                text: "already delivered".into(),
                attachments: Vec::new(),
            },
            TimelineItem::UserMessage {
                origin: None,
                id: "queued".into(),
                text: "deliver exactly once".into(),
                attachments: Vec::new(),
            },
        ];

        let history = migration_seed_history(&session, &items);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id(), "handled");
    }

    #[test]
    fn migration_seed_target_distinguishes_an_explicit_default_model() {
        let legacy = ContextSeed {
            state: ContextSeedState::Pending,
            generation: None,
            text: "legacy".into(),
            target_agent_id: None,
            target_model_id: None,
        };
        assert!(context_seed_targets_route(
            &legacy,
            "any-agent",
            &Some("any-model".into())
        ));

        let routed_default = ContextSeed {
            state: ContextSeedState::Pending,
            generation: None,
            text: "routed".into(),
            target_agent_id: Some("target".into()),
            target_model_id: None,
        };
        assert!(context_seed_targets_route(&routed_default, "target", &None));
        assert!(!context_seed_targets_route(
            &routed_default,
            "target",
            &Some("old-model".into())
        ));
    }

    fn test_target(agent_id: &str, model_id: Option<String>) -> SessionAgentTarget {
        SessionAgentTarget {
            agent_id: agent_id.into(),
            model_id,
            mode_id: None,
            effort_id: None,
            fast: None,
            runtime_values: Default::default(),
        }
    }

    /// A store whose single workspace, `w1`, is a throwaway directory.
    fn test_store(workspace_root: &std::path::Path) -> Store {
        let homes = crate::session::WorkspaceHomes::default();
        homes.attach("w1", workspace_root);
        Store::new(homes)
    }

    /// A manager over a throwaway directory. Neither rename nor delete asks the
    /// registry anything, so an empty one is enough to exercise both.
    fn manager(root: &std::path::Path) -> SessionManager {
        SessionManager::new(test_store(root), Arc::new(Registry::builtin_only()))
    }

    #[tokio::test]
    async fn restored_history_is_not_published_before_its_body_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(dir.path());
        let meta = SessionMeta::initial(
            "s_restored".into(),
            "w1".into(),
            test_target("genet", None),
            dir.path().into(),
            1,
        );
        let session_dir = manager.store.session_dir("w1", &meta.id).unwrap();
        std::fs::create_dir_all(session_dir.join("chat.jsonl")).unwrap();
        let before = manager.summary_source().revision();
        let items = vec![TimelineItem::UserMessage {
            id: "u_restored".into(),
            text: "original".into(),
            attachments: vec![],
            origin: None,
        }];

        assert!(manager
            .commit_restored_session(meta, items, None, &[])
            .await
            .is_err());
        assert_eq!(
            manager.summary_source().revision(),
            before + 1,
            "only the cleanup tombstone may publish"
        );
        assert!(manager
            .store
            .confirmed_metadata(&genehub_proto::CatalogSessionRef {
                workspace_id: "w1".into(),
                id: "s_restored".into(),
            })
            .is_none());
        assert!(manager.sessions.read().await.is_empty());
        assert!(!session_dir.exists());
    }

    #[tokio::test]
    async fn restored_history_recovers_a_confirmed_append_before_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager(dir.path());
        let meta = SessionMeta::initial(
            "s_restored".into(),
            "w1".into(),
            test_target("genet", None),
            dir.path().into(),
            1,
        );
        let history = manager
            .store
            .session_dir("w1", &meta.id)
            .unwrap()
            .join("chat.jsonl");
        let before = manager.summary_source().revision();
        let items = vec![TimelineItem::UserMessage {
            id: "u_restored".into(),
            text: "original".into(),
            attachments: vec![],
            origin: None,
        }];

        Store::fail_next_chat_append_after_sync(&history);
        let published = manager
            .commit_restored_session(meta, items.clone(), None, &[])
            .await
            .unwrap();
        assert_eq!(manager.summary_source().revision(), before + 1);
        assert_eq!(
            manager.store.load_chat("w1", &published.id).unwrap().items,
            items
        );
    }

    #[tokio::test]
    async fn metadata_checkpoint_stays_clean_until_a_write_and_retries_after_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let mut session = meta();
        session.cwd = dir.path().to_path_buf();
        let live = Live::new(session, store.clone());
        let mut state = live.meta.lock().await;
        live.checkpoint_meta(&mut state).unwrap();
        assert_eq!(state.id, "s1");
        assert!(state.staged.is_none());
        let committed = store.confirmed_metadata(&state.catalog_ref()).unwrap();
        assert!(Arc::ptr_eq(&state.installed, &committed));
        let mut other = store.load_meta("w1", "s1").unwrap();
        other.title = Some("Confirmed while the Agent was running".into());
        other.title_locked = true;
        store.save_meta(&other).unwrap();
        state.mode_id = Some("planning".into());
        assert!(Arc::ptr_eq(&state.installed, &committed));
        assert!(!Arc::ptr_eq(state.staged.as_ref().unwrap(), &committed));
        assert_ne!(state.mode_id, committed.mode_id);
        live.checkpoint_meta(&mut state).unwrap();
        assert!(state.staged.is_none());
        assert!(Arc::ptr_eq(
            &state.installed,
            &store.confirmed_metadata(&state.catalog_ref()).unwrap(),
        ));
        let saved = store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.mode_id.as_deref(), Some("planning"));
        assert_eq!(saved.title, other.title);
        assert!(saved.title_locked);
        assert_eq!(state.title, saved.title);

        store.delete("w1", "s1").unwrap();
        state.mode_id = Some("read-only".into());
        assert!(live.checkpoint_meta(&mut state).is_err());
        assert_eq!(state.mode_id.as_deref(), Some("read-only"));
        assert_eq!(state.confirmed(&store).mode_id.as_deref(), Some("planning"));
    }

    #[tokio::test]
    async fn inspect_reads_the_confirmed_summary_of_a_resident_session() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        let mut saved = meta();
        saved.cwd = dir.path().to_path_buf();
        saved.title = Some("initial".into());
        sessions.store.save_meta(&saved).unwrap();
        assert_eq!(
            sessions
                .history_snapshot(&saved.id, None, None)
                .await
                .unwrap()
                .summary
                .title,
            saved.title
        );

        saved.title = Some("confirmed later".into());
        sessions.store.save_meta(&saved).unwrap();
        let HistoryRead::Inspection(inspect) = sessions
            .read_history_layer(
                serde_json::from_value(
                    serde_json::json!({"sessionId": saved.id, "layer": "inspect"}),
                )
                .unwrap(),
            )
            .await
            .unwrap()
        else {
            panic!("expected inspect history layer");
        };
        assert_eq!(inspect.summary.title, saved.title);
        assert_eq!(
            inspect.summary,
            sessions.metadata_summary(&saved.id, None).await.unwrap()
        );
    }

    #[tokio::test]
    async fn direct_prompt_retains_the_confirmed_body_when_metadata_save_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let path = store.session_dir(&meta.workspace_id, &meta.id).unwrap();
        let live = Live::new(meta.clone(), store.clone());
        let message = TimelineItem::UserMessage {
            id: "u_confirmed".into(),
            text: "body".into(),
            attachments: Vec::new(),
            origin: None,
        };
        let mut revisions = live.projection.subscribe();

        Store::fail_next_chat_append(&path.join("chat.jsonl"), store::ChatAppendPoint::BeforeSync);
        assert!(live
            .commit_prompt(&message, Some(&live.projection), |_| {})
            .await
            .is_err());
        assert!(!revisions.has_changed().unwrap());
        assert!(live.items.get(message.id()).is_none());

        Store::fail_next_chat_append_after_sync(&path.join("chat.jsonl"));
        crate::config::fail_next_private_save(&path.join("meta.json"));
        assert!(live
            .commit_prompt(&message, Some(&live.projection), |next| {
                next.title = Some("unconfirmed".into());
            })
            .await
            .is_err());
        assert_eq!(*revisions.borrow_and_update(), 1);
        assert_eq!(live.items.get(message.id()).as_deref(), Some(&message));
        let confirmed = store.load_chat(&meta.workspace_id, &meta.id).unwrap();
        assert_eq!(confirmed.items, [message]);
        assert_eq!(
            store.load_meta(&meta.workspace_id, &meta.id).unwrap().title,
            meta.title
        );
    }

    #[tokio::test]
    async fn rejected_metadata_edit_preserves_the_live_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let mut confirmed = meta();
        confirmed.cwd = dir.path().to_path_buf();
        confirmed.title = Some("confirmed".into());
        store.save_meta(&confirmed).unwrap();
        let live = Live::new(confirmed.clone(), store.clone());
        store
            .delete(&confirmed.workspace_id, &confirmed.id)
            .unwrap();

        let write = live
            .edit_meta(|next| next.title = Some("uncommitted".into()))
            .await;
        assert!(write.is_err());
        assert_eq!(live.meta.lock().await.title, confirmed.title);
    }

    #[tokio::test]
    async fn runtime_acknowledgments_and_agent_reports_publish_one_confirmed_edit() {
        for report_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let sessions = SessionManager::new(
                test_store(root.path()),
                Arc::new(Registry::of(vec![Arc::new(Amnesiac)])),
            );
            let saved = SessionMeta {
                agent_id: "amnesiac".into(),
                cwd: root.path().into(),
                ..meta()
            };
            sessions.store.save_meta(&saved).unwrap();
            let owner = saved.catalog_ref();
            let live = sessions.live(&owner.id).await.unwrap();
            let projection = sessions.store.metadata_source(owner.clone());
            let change = || SessionRuntimeChange::Fast { fast: false };
            let event = || SessionEvent::FastChanged { fast: false };
            let original = projection.revision();

            let path = sessions
                .store
                .session_dir(&owner.workspace_id, &owner.id)
                .unwrap()
                .join("meta.json");
            let backup = path.with_extension("saved");
            std::fs::rename(&path, &backup).unwrap();
            std::fs::create_dir(&path).unwrap();
            assert!(sessions
                .configure_runtime(&owner.id, change(), &ProviderMap::new())
                .await
                .is_err());
            assert_eq!(projection.revision(), original);
            assert_eq!(live.meta.lock().await.fast, None);
            std::fs::remove_dir(&path).unwrap();
            std::fs::rename(backup, path).unwrap();

            if report_first {
                live.apply_update(event()).await;
            } else {
                sessions
                    .configure_runtime(&owner.id, change(), &ProviderMap::new())
                    .await
                    .unwrap();
            }
            let revision = projection.revision();
            assert_eq!(revision, original + 1);
            let confirmed = sessions
                .store
                .load_meta(&owner.workspace_id, &owner.id)
                .unwrap();
            assert_eq!(confirmed.fast, Some(false));

            live.apply_update(event()).await;
            sessions
                .configure_runtime(&owner.id, change(), &ProviderMap::new())
                .await
                .unwrap();
            assert_eq!(projection.revision(), revision);
            assert_eq!(
                sessions
                    .store
                    .load_meta(&owner.workspace_id, &owner.id)
                    .unwrap(),
                confirmed
            );
        }
    }

    #[tokio::test]
    async fn committing_agent_binding_preserves_edits_observed_after_route_selection() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let mut before = meta();
        before.cwd = dir.path().to_path_buf();
        store.save_meta(&before).unwrap();
        let live = Live::new(before.clone(), store.clone());

        let mut proposal = before;
        proposal.routing_tags = vec!["fast".into()];
        live.edit_meta(|edited| {
            edited.title = Some("title edited while choosing an Agent".into());
            edited.mode_id = Some("read-only".into());
        })
        .await
        .unwrap();
        let summary = live
            .commit_agent_binding(proposal.clone(), SessionStatus::Idle, None, None)
            .await
            .unwrap();
        assert_eq!(summary.mode_id.as_deref(), Some("read-only"));
        assert_eq!(summary.routing_tags, ["fast"]);

        proposal.agent_id = "other".into();
        proposal.mode_id = Some("planning".into());
        let target = proposal.agent_target();
        live.commit_agent_binding(proposal, SessionStatus::Idle, Some(target), None)
            .await
            .unwrap();
        let saved = store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.agent_id, "other");
        assert_eq!(saved.mode_id.as_deref(), Some("planning"));
        assert_eq!(
            saved.title.as_deref(),
            Some("title edited while choosing an Agent")
        );
    }

    #[tokio::test]
    async fn seeded_binding_publishes_only_the_confirmed_generation() {
        use crate::config::tests::file_replace_test_hooks::{
            fail_next_file_replace_at, pause_next_file_replace_at, Step,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let mut before = meta();
        before.mode_id = Some("original".into());
        store.save_meta(&before).unwrap();
        let context = |text: &str| ContextSeed {
            state: ContextSeedState::Pending,
            generation: None,
            text: text.into(),
            target_agent_id: Some(before.agent_id.clone()),
            target_model_id: before.model_id.clone(),
        };
        store
            .save_seed(&before.catalog_ref(), &context("original"))
            .unwrap();
        let live = Arc::new(Live::new(before.clone(), store.clone()));
        let revision = live.projection.revision();
        let catalog_revision = store.summary_source.revision();
        let meta_path = store.session_dir("w1", "s1").unwrap().join("meta.json");

        let proposal = |mode: &str| SessionMeta {
            mode_id: Some(mode.into()),
            ..before.clone()
        };
        let next = proposal("accepted");
        let seed = context("accepted");
        fail_next_file_replace_at(&meta_path, Step::BeforeReplace);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let proceed = Arc::new(std::sync::Barrier::new(2));
        pause_next_file_replace_at(
            &meta_path,
            Step::BeforeReplace,
            reached.clone(),
            proceed.clone(),
        );
        let writer = {
            let live = live.clone();
            let next = next.clone();
            let target = next.agent_target();
            let seed = seed.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(live.commit_agent_binding(
                        next,
                        SessionStatus::Idle,
                        Some(target),
                        Some(seed),
                    ))
            })
        };
        reached.wait();
        let reopened = test_store(dir.path());
        let observed = reopened.load_meta("w1", "s1");
        let visible_seed = reopened.load_seed("w1", "s1");
        proceed.wait();
        assert!(writer.join().unwrap().is_err());
        assert_eq!(observed.unwrap().mode_id.as_deref(), Some("original"));
        assert_eq!(visible_seed.unwrap(), Some(context("original")));
        assert_eq!(live.projection.revision(), revision);
        assert_eq!(store.summary_source.revision(), catalog_revision);
        assert_eq!(
            reopened.load_seed("w1", "s1").unwrap(),
            Some(context("original"))
        );

        // An ambiguous error after the rename still confirms the complete pair.
        fail_next_file_replace_at(&meta_path, Step::Replaced);
        let target = next.agent_target();
        live.commit_agent_binding(next, SessionStatus::Idle, Some(target), Some(seed))
            .await
            .unwrap();
        let first = reopened.load_meta("w1", "s1").unwrap();
        assert_eq!(first.mode_id.as_deref(), Some("accepted"));
        assert_eq!(
            reopened.context_seed(&first).unwrap().unwrap().text,
            "accepted"
        );
        assert_eq!(live.projection.revision(), revision + 1);
        assert_eq!(store.summary_source.revision(), catalog_revision + 1);

        for mode in ["next", "latest"] {
            let next = proposal(mode);
            let target = next.agent_target();
            live.commit_agent_binding(next, SessionStatus::Idle, Some(target), Some(context(mode)))
                .await
                .unwrap();
            let committed = reopened.load_meta("w1", "s1").unwrap();
            assert_eq!(committed.mode_id.as_deref(), Some(mode));
            assert_eq!(
                reopened.context_seed(&committed).unwrap().unwrap().text,
                mode
            );
        }
        // The first metadata read outlived two confirmations and its slot was reused.
        assert!(reopened.context_seed(&first).is_err());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn binding_seed_and_metadata_survive_writer_exit_between_replacements() {
        use crate::config::tests::file_replace_test_hooks::{pause_next_file_replace_at, Step};
        use std::process::{Command, Stdio};
        use std::sync::Barrier;
        use std::time::Instant;

        const ROOT: &str = "GENET_TEST_BINDING_SEED_CRASH_ROOT";
        const AFTER: &str = "GENET_TEST_BINDING_SEED_CRASH_AFTER";
        let make_seed = |text: &str| ContextSeed {
            generation: None,
            state: ContextSeedState::Pending,
            text: text.into(),
            target_agent_id: None,
            target_model_id: None,
        };
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let store = test_store(&root);
            let old = store.load_meta("w1", "s1").unwrap();
            let path = store.session_dir("w1", "s1").unwrap().join("meta.json");
            let at = if std::env::var_os(AFTER).is_some() {
                Step::Replaced
            } else {
                Step::BeforeReplace
            };
            let reached = Arc::new(Barrier::new(2));
            pause_next_file_replace_at(&path, at, reached.clone(), Arc::new(Barrier::new(2)));
            let failed = root.join("binding-writer-failed");
            std::thread::spawn(move || {
                let live = Live::new(old.clone(), store);
                let mut target = old.agent_target();
                target.mode_id = Some("new".into());
                let seed = make_seed("new");
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(live.commit_agent_binding(
                        old,
                        SessionStatus::Idle,
                        Some(target),
                        Some(seed),
                    ));
                std::fs::write(
                    failed,
                    format!("writer returned before its pause: {result:?}"),
                )
                .unwrap();
            });
            reached.wait();
            std::fs::write(root.join("binding-writer-paused"), b"ready").unwrap();
            loop {
                std::thread::park();
            }
        }

        for after in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = test_store(dir.path());
            let mut old = meta();
            old.mode_id = Some("old".into());
            store.save_meta(&old).unwrap();
            store
                .save_seed(&old.catalog_ref(), &make_seed("old"))
                .unwrap();
            drop(store);
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "session::manager::tests::binding_seed_and_metadata_survive_writer_exit_between_replacements"])
                .env(ROOT, dir.path()).env_remove(AFTER).stdout(Stdio::null());
            if after {
                command.env(AFTER, "1");
            }
            let mut writer = command.spawn().unwrap();
            let paused = dir.path().join("binding-writer-paused");
            let failed = dir.path().join("binding-writer-failed");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !paused.is_file()
                && !failed.is_file()
                && Instant::now() < deadline
                && writer.try_wait().unwrap().is_none()
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let observe = || -> Result<(Option<String>, String)> {
                let reader = test_store(dir.path());
                let meta = reader.load_meta("w1", "s1")?;
                let seed = reader
                    .context_seed(&meta)?
                    .context("missing committed seed")?;
                Ok((meta.mode_id, seed.text))
            };
            let during = paused.is_file().then(observe);
            let killed = writer.kill();
            let status = writer.wait().unwrap();
            assert!(
                during.is_some(),
                "writer failed to pause: {status} {}",
                std::fs::read_to_string(failed).unwrap_or_default()
            );
            killed.unwrap();
            assert!(!status.success());
            let expected = if after { "new" } else { "old" };
            let expected = (Some(expected.to_owned()), expected.to_owned());
            assert_eq!(during.unwrap().unwrap(), expected);
            assert_eq!(observe().unwrap(), expected);
        }
    }

    async fn listed_sessions(
        manager: &SessionManager,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        let request = genehub_proto::SessionPageRequest {
            workspace_id: workspace.map(str::to_owned),
            limit: 100,
            cursor: None,
            active_only: None,
            if_none_match: None,
        };
        let machine = crate::config::MachineState {
            machine_id: "test".into(),
            secret: "test".into(),
            rendezvous: None,
            enrollment: None,
        };
        let request = &request;
        manager
            .summary_source()
            .query_source(&machine, None, |read| async move {
                manager.read_page(&read, request, false).await
            })
            .await
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.summary)
            .collect()
    }

    #[tokio::test]
    async fn a_retry_after_upgrade_keeps_the_receipt_an_older_daemon_issued() {
        // An older daemon accepted this message with no origin, as the Human's.
        // The same send retried through a daemon that now attributes it is the
        // same message, while a different body under that id is still refused.
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let chat_path = sessions
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("chat.jsonl");
        Store::fail_next_chat_append_after_sync(&chat_path);
        sessions
            .accept_input(
                "s1",
                "m_retry".into(),
                "run it".into(),
                vec![],
                None,
                "user",
                None,
            )
            .await
            .unwrap();
        let origin = InputOrigin {
            machine_id: "m_lead".into(),
            machine_name: None,
            session_id: "s_lead".into(),
        };
        let restarted = manager(workspace.path());
        restarted
            .accept_input(
                "s1",
                "m_retry".into(),
                "run it".into(),
                vec![],
                None,
                "agent",
                Some(origin.clone()),
            )
            .await
            .expect("the retry of an already accepted message is acknowledged");
        assert!(restarted
            .accept_input(
                "s1",
                "m_retry".into(),
                "something else".into(),
                vec![],
                None,
                "agent",
                Some(origin),
            )
            .await
            .is_err());
        let entries = restarted.store.load_meta("w1", "s1").unwrap().inbox.entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "user");
        let chat = restarted.store.load_chat("w1", "s1").unwrap();
        assert_eq!(
            chat.items.iter().map(TimelineItem::id).collect::<Vec<_>>(),
            ["m_retry"]
        );
        assert_eq!(
            std::fs::read_to_string(chat_path)
                .unwrap()
                .matches("\"id\":\"m_retry\"")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn editing_drafts_and_metadata_uses_the_same_confirmed_user_fields() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let live = sessions.live("s1").await.unwrap();
        assert_ne!(
            live.meta.lock().await.title.as_deref(),
            Some("Externally renamed")
        );

        let mut saved = sessions.store.load_meta("w1", "s1").unwrap();
        saved.title = Some("Externally renamed".into());
        saved.title_locked = true;
        sessions.store.save_meta(&saved).unwrap();
        let draft = SessionDraft {
            id: "draft-1".into(),
            text: "First draft".into(),
            attachments: vec![],
            forward: None,
        };
        sessions
            .edit_drafts(
                "s1",
                SessionDraftEdit::Save {
                    draft,
                    version: None,
                    name_session: false,
                },
            )
            .await
            .unwrap();
        let mut saved = sessions.store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.title.as_deref(), Some("Externally renamed"));
        assert!(saved.title_locked);

        saved.drafts[0].text = "Externally revised".into();
        sessions.store.save_meta(&saved).unwrap();
        sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let confirmed = sessions.store.load_meta("w1", "s1").unwrap();
        assert_eq!(confirmed.drafts, saved.drafts);
        assert!(confirmed.archived);
    }

    #[tokio::test]
    async fn metadata_edits_hold_the_store_admission_through_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let original = meta();
        store.save_meta(&original).unwrap();
        let live = Live::new(original.clone(), store.clone());
        live.edit_user_meta(
            || None,
            |known, _, next| {
                assert_eq!(known.title, original.title);
                std::thread::scope(|scope| {
                    assert!(!scope
                        .spawn(|| store.metadata_admission_available())
                        .join()
                        .unwrap());
                });
                next.title = Some("confirmed".into());
                Ok(true)
            },
        )
        .await
        .unwrap();
        assert!(store.metadata_admission_available());
        assert_eq!(
            store.load_meta("w1", "s1").unwrap().title.as_deref(),
            Some("confirmed")
        );
    }

    #[tokio::test]
    async fn pinning_the_startup_model_preserves_confirmed_user_metadata() {
        let work = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(work.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: false,
                prompts: Default::default(),
                starts: Default::default(),
            })])),
        );
        let mut saved = SessionMeta {
            agent_id: "source".into(),
            model_id: None,
            ..meta()
        };
        sessions.store.save_meta(&saved).unwrap();
        let live = sessions.live(&saved.id).await.unwrap();
        saved.title = Some("Confirmed user title".into());
        saved.title_locked = true;
        sessions.store.save_meta(&saved).unwrap();

        sessions
            .ensure_started(&live, &ProviderMap::new())
            .await
            .unwrap();

        let saved = sessions.store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.title.as_deref(), Some("Confirmed user title"));
        assert!(saved.title_locked);
        assert_eq!(saved.model_id.as_deref(), Some("model"));
    }

    #[tokio::test]
    async fn a_cold_session_does_not_wait_for_an_unrelated_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let manager = manager(directory.path());
        manager.store.save_meta(&meta()).unwrap();
        manager
            .store
            .save_meta(&SessionMeta {
                id: "s2".into(),
                ..meta()
            })
            .unwrap();
        let held = manager.rehydration_gate("s1").lock_owned().await;
        let waiting = manager.live("s1");
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        let unrelated = tokio::time::timeout(Duration::from_secs(1), manager.live("s2"))
            .await
            .expect("unrelated cold session waited for the first lookup")
            .unwrap();
        assert_eq!(unrelated.meta.lock().await.id, "s2");
        drop(held);
        assert_eq!(waiting.await.unwrap().meta.lock().await.id, "s1");
    }

    #[tokio::test]
    async fn cold_session_watches_stay_on_the_admitted_workspace() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let homes = crate::session::WorkspaceHomes::default();
        homes.attach_project("w1", "first", first.path());
        homes.attach_project("w2", "second", second.path());
        let store = Store::new(homes.clone());
        let selected = SessionMeta {
            title: Some("first copy".into()),
            updated_at_ms: 2,
            cwd: first.path().into(),
            drafts: vec![SessionDraft {
                id: "first-draft".into(),
                text: "only in the admitted workspace".into(),
                attachments: vec![],
                forward: None,
            }],
            ..meta()
        };
        let replacement = SessionMeta {
            workspace_id: "w2".into(),
            updated_at_ms: 1,
            title: Some("second copy".into()),
            cwd: second.path().into(),
            ..meta()
        };
        store.save_meta(&selected).unwrap();
        store.save_meta(&replacement).unwrap();
        let sessions = SessionManager::new(store, Arc::new(Registry::builtin_only()));
        let (bound, source) = sessions.session_source("s1").await.unwrap();
        assert_eq!(bound, selected.catalog_ref());
        assert_eq!(
            sessions
                .metadata_summary("s1", Some(&bound))
                .await
                .unwrap()
                .title,
            selected.title
        );
        assert_eq!(
            sessions.drafts("s1", Some(&bound)).await.unwrap()[0].draft,
            selected.drafts[0]
        );
        assert!(sessions.sessions.read().await.is_empty());

        homes.detach("w1");
        let revision = source.revision();
        assert!(sessions.metadata_summary("s1", Some(&bound)).await.is_err());
        assert!(sessions.drafts("s1", Some(&bound)).await.is_err());
        assert!(sessions
            .read_round_layer("s1", Some(&bound), None, None, None)
            .await
            .is_err());
        assert!(sessions.sessions.read().await.is_empty());
        assert_eq!(source.revision(), revision);
        assert_eq!(
            sessions
                .metadata_summary("s1", None)
                .await
                .unwrap()
                .workspace_id,
            replacement.workspace_id
        );

        // A hot history watch still loses its original registration.
        homes.attach_project("w1", "first", first.path());
        sessions.bound_live("s1", Some(&bound)).await.unwrap();
        homes.detach("w1");
        for owner in [Some(&bound), None] {
            assert!(sessions
                .metadata_summary("s1", owner)
                .await
                .err()
                .is_some_and(|error| error.is::<SessionMissing>()));
        }
        assert!(sessions
            .session_source("s1")
            .await
            .err()
            .is_some_and(|error| error.is::<SessionMissing>()));
        assert!(sessions
            .read_round_layer("s1", Some(&bound), None, None, None)
            .await
            .err()
            .is_some_and(|error| error.is::<SessionMissing>()));
    }

    #[tokio::test]
    async fn drafts_are_bounded_and_survive_a_manager_restart() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let draft = genehub_proto::SessionDraft {
            id: "draft-1".into(),
            text: "继续整理交互".into(),
            attachments: vec![],
            forward: None,
        };

        let save = |draft| SessionDraftEdit::Save {
            draft,
            version: None,
            name_session: false,
        };
        sessions
            .edit_drafts("s1", save(draft.clone()))
            .await
            .unwrap();
        assert_eq!(
            sessions
                .metadata_summary("s1", None)
                .await
                .unwrap()
                .draft_count,
            Some(1)
        );
        sessions.close("s1").await.unwrap();
        drop(sessions);
        let restarted = manager(workspace.path());
        assert_eq!(restarted.drafts("s1", None).await.unwrap()[0].draft, draft);
        assert!(restarted.sessions.read().await.is_empty());
        for index in 2..=5 {
            let mut row = draft.clone();
            row.id = format!("draft-{index}");
            restarted.edit_drafts("s1", save(row)).await.unwrap();
        }
        let mut excess = draft;
        excess.id = "draft-6".into();
        assert!(restarted.edit_drafts("s1", save(excess)).await.is_err());
    }

    #[tokio::test]
    async fn preview_annotations_check_the_file_version_and_survive_restart() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("docs")).unwrap();
        std::fs::write(workspace.path().join("docs/note.md"), b"alpha\nbeta\n").unwrap();
        std::fs::create_dir(workspace.path().join("design")).unwrap();
        std::fs::write(
            workspace.path().join("design/dot.png"),
            [
                0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
                0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78,
                0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
                0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
            ],
        )
        .unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let markdown = crate::files::preview(workspace.path(), "docs/note.md")
            .await
            .unwrap();
        let image = crate::files::preview(workspace.path(), "design/dot.png")
            .await
            .unwrap();
        let mut stale = preview_note("ann-md", "docs/note.md", &markdown.metadata.version, "行");
        stale.source.content_version = "a".repeat(32);
        assert!(sessions
            .edit_preview_annotations(None, "s1", preview_upsert(stale, 0))
            .await
            .is_err());

        let live = sessions.live("s1").await.unwrap();
        let version = live.projection.revision();
        let path = sessions
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("preview-review.json");
        let edit = || {
            preview_upsert(
                preview_note("ann-md", "docs/note.md", &markdown.metadata.version, "行"),
                0,
            )
        };
        fail_next_file_replace_at(&path, Step::BeforeReplace);
        assert!(sessions
            .edit_preview_annotations(None, "s1", edit())
            .await
            .is_err());
        assert_eq!(live.projection.revision(), version);
        assert!(!path.exists());
        fail_next_file_replace_at(&path, Step::Replaced);
        sessions
            .edit_preview_annotations(None, "s1", edit())
            .await
            .unwrap();
        assert_eq!(live.projection.revision(), version + 1);
        assert_eq!(
            sessions
                .preview_annotations("s1", None)
                .await
                .unwrap()
                .revision,
            1
        );
        let evidence_file = path
            .parent()
            .unwrap()
            .join("preview-review-images")
            .join(format!("{}-dot.png", image.metadata.version));
        let stale_revision = preview_upsert(
            preview_image("ann-img", "design/dot.png", &image.metadata.version),
            0,
        );
        assert!(sessions
            .edit_preview_annotations(None, "s1", stale_revision)
            .await
            .unwrap_err()
            .to_string()
            .contains("revision 冲突"));
        assert!(
            !evidence_file.exists(),
            "unconfirmed edit wrote image evidence"
        );
        assert_eq!(live.projection.revision(), version + 1);
        let image_edit = || {
            preview_upsert(
                preview_image("ann-img", "design/dot.png", &image.metadata.version),
                1,
            )
        };
        fail_next_file_replace_at(&evidence_file, Step::BeforeReplace);
        assert!(sessions
            .edit_preview_annotations(None, "s1", image_edit())
            .await
            .is_err());
        assert!(!evidence_file.exists());
        assert_eq!(live.projection.revision(), version + 1);
        assert_eq!(
            sessions
                .preview_annotations("s1", None)
                .await
                .unwrap()
                .revision,
            1
        );
        sessions
            .edit_preview_annotations(None, "s1", image_edit())
            .await
            .unwrap();
        let with_image = sessions.preview_annotations("s1", None).await.unwrap();
        assert_eq!(with_image.annotations[1].marker_no, Some(1));
        assert!(with_image.annotations[1]
            .evidence_path
            .as_deref()
            .unwrap()
            .contains("preview-review-images"));
        let image_revision = live.projection.revision();
        std::fs::remove_file(&evidence_file).unwrap();
        sessions
            .edit_preview_annotations(None, "s1", image_edit())
            .await
            .unwrap();
        assert_eq!(live.projection.revision(), image_revision);
        assert!(
            evidence_file.is_file(),
            "a replay should repair its evidence"
        );
        assert!(workspace
            .path()
            .join(".genethub/sessions/s1/preview-review.json")
            .is_file());

        let restarted = manager(workspace.path());
        let loaded = restarted.preview_annotations("s1", None).await.unwrap();
        assert!(restarted.sessions.read().await.is_empty());
        assert_eq!(loaded, with_image);
        assert_eq!(
            std::fs::read(&evidence_file).unwrap(),
            std::fs::read(workspace.path().join("design/dot.png")).unwrap()
        );
        assert_eq!(restarted.drafts("s1", None).await.unwrap(), Vec::new());
        restarted
            .edit_preview_annotations(
                None,
                "s1",
                genehub_proto::PreviewAnnotationEdit::Remove {
                    ids: vec!["ann-md".into()],
                    expected_revision: None,
                },
            )
            .await
            .unwrap();
        let kept = restarted.preview_annotations("s1", None).await.unwrap();
        assert_eq!(kept.annotations.len(), 1);
        assert_eq!(kept.annotations[0].id, "ann-img");
    }

    #[tokio::test]
    async fn preview_annotations_resolve_the_root_handle_and_unicode_names() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join("文档")).unwrap();
        std::fs::write(project.join("文档/说明.md"), "第一行\n第二行\n").unwrap();
        let homes = crate::session::WorkspaceHomes::default();
        let spaces = crate::workspace::Workspaces::new(
            Arc::new(RwLock::new(crate::config::Config::default())),
            dir.path().join("config.json"),
            homes.clone(),
        );
        let info = spaces.open(&project, None).await.unwrap();
        let sessions = SessionManager::new(Store::new(homes), Arc::new(Registry::builtin_only()));
        let mut owned = meta();
        owned.workspace_id = info.id.clone();
        sessions.store.save_meta(&owned).unwrap();
        let handle = &info.folders[0].root_handle;
        let virtual_path = format!("{handle}/文档/说明.md");
        let version = crate::files::preview(&project, "文档/说明.md")
            .await
            .unwrap()
            .metadata
            .version;
        sessions
            .edit_preview_annotations(
                Some(&spaces),
                "s1",
                preview_upsert(
                    preview_note("ann-zh", &virtual_path, &version, "中文路径"),
                    0,
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            sessions
                .preview_annotations("s1", None)
                .await
                .unwrap()
                .annotations[0]
                .source
                .relative_path,
            virtual_path
        );
        assert!(sessions
            .edit_preview_annotations(
                None,
                "s1",
                preview_upsert(
                    preview_note("ann-miss", &virtual_path, &version, "找不到"),
                    1
                ),
            )
            .await
            .is_err());
    }

    fn preview_upsert(
        annotation: genehub_proto::PreviewAnnotation,
        expected_revision: u64,
    ) -> genehub_proto::PreviewAnnotationEdit {
        genehub_proto::PreviewAnnotationEdit::Upsert {
            annotation: Box::new(annotation),
            expected_revision,
        }
    }

    fn preview_note(
        id: &str,
        path: &str,
        version: &str,
        comment: &str,
    ) -> genehub_proto::PreviewAnnotation {
        genehub_proto::PreviewAnnotation {
            id: id.into(),
            source: genehub_proto::PreviewAnnotationSource {
                root: genehub_proto::PreviewAnnotationRoot::Primary,
                relative_path: path.into(),
                content_version: version.into(),
            },
            target: genehub_proto::PreviewAnnotationTarget::MarkdownLines {
                start_line: 1,
                end_line: 2,
                column: None,
                excerpt: "alpha".into(),
            },
            marker_no: None,
            evidence_path: None,
            comment: comment.into(),
            created_at_ms: 1,
        }
    }

    fn preview_image(id: &str, path: &str, version: &str) -> genehub_proto::PreviewAnnotation {
        genehub_proto::PreviewAnnotation {
            id: id.into(),
            source: genehub_proto::PreviewAnnotationSource {
                root: genehub_proto::PreviewAnnotationRoot::Primary,
                relative_path: path.into(),
                content_version: version.into(),
            },
            target: genehub_proto::PreviewAnnotationTarget::ImageRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                natural_width: 1,
                natural_height: 1,
            },
            marker_no: None,
            evidence_path: None,
            comment: "这个点".into(),
            created_at_ms: 2,
        }
    }

    #[tokio::test]
    async fn controller_proof_is_bound_to_one_existing_session_and_one_daemon_lifetime() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();

        let token = sessions.controller_token("s1");
        assert!(!sessions.authenticate_controller("s1", "not-a-proof").await);
        assert!(
            !sessions
                .authenticate_controller("s1", &sessions.controller_token("missing"))
                .await
        );
        assert!(sessions.sessions.read().await.is_empty());
        assert!(!sessions.authenticate_controller("missing", &token).await);
        assert!(sessions.authenticate_controller("s1", &token).await);

        let restarted = manager(workspace.path());
        assert!(restarted.metadata_summary("s1", None).await.is_ok());
        assert!(
            !restarted.authenticate_controller("s1", &token).await,
            "controller proof must not become durable project authority"
        );
    }

    /// An agent whose past threads are gone: it starts fresh, and refuses to
    /// resume anything. Stands in for a CLI that pruned its own thread store,
    /// or a project copied to a machine that never had those threads.
    struct Amnesiac;

    struct ContextRecorder(Arc<std::sync::Mutex<Option<String>>>);

    struct Blank(LiveFeed);

    struct ForkHarness {
        id: &'static str,
        native_fork: bool,
        prompts: Arc<std::sync::Mutex<Vec<PromptInput>>>,
        starts: Arc<std::sync::Mutex<Vec<Option<PersistHandle>>>>,
    }

    struct ForkHarnessSession {
        id: &'static str,
        native_fork: bool,
        prompts: Arc<std::sync::Mutex<Vec<PromptInput>>>,
        events: LiveFeed,
    }

    struct ImportHarness;

    #[async_trait::async_trait]
    impl crate::adapter::AgentAdapter for ImportHarness {
        fn id(&self) -> &str {
            "historian"
        }

        fn label(&self) -> &str {
            "Historian"
        }

        fn capabilities(&self) -> genehub_proto::Capabilities {
            genehub_proto::Capabilities {
                resume: true,
                ..Default::default()
            }
        }

        async fn probe(&self) -> genehub_proto::ProbeState {
            genehub_proto::ProbeState::Ready
        }

        async fn catalog(&self, _providers: &ProviderMap) -> genehub_proto::Catalog {
            Default::default()
        }

        async fn start(
            &self,
            _config: SessionConfig,
        ) -> Result<Box<dyn crate::adapter::AgentSession>> {
            anyhow::bail!("not needed by the import test")
        }

        async fn list_import_candidates(
            &self,
            _cwd: &std::path::Path,
            _limit: usize,
        ) -> Result<Option<Vec<crate::adapter::ImportCandidate>>> {
            Ok(Some(vec![crate::adapter::ImportCandidate {
                source_id: "native-secret-42".into(),
                title: "Imported work".into(),
                preview: "first prompt".into(),
                updated_at_ms: 20,
                continuation: ImportContinuation::Native,
            }]))
        }

        async fn import_history(
            &self,
            _cwd: &std::path::Path,
            source_id: &str,
        ) -> Result<crate::adapter::ImportedHistory> {
            assert_eq!(source_id, "native-secret-42");
            Ok(crate::adapter::ImportedHistory {
                title: Some("Imported work".into()),
                created_at_ms: 10,
                updated_at_ms: 20,
                items: vec![TimelineItem::UserMessage {
                    origin: None,
                    id: "import-user".into(),
                    text: "first prompt".into(),
                    attachments: Vec::new(),
                }],
                persist: Some(PersistHandle {
                    agent_id: "historian".into(),
                    value: serde_json::json!({ "sessionId": source_id }),
                }),
                continuation: ImportContinuation::Native,
                warnings: Vec::new(),
            })
        }
    }

    #[async_trait::async_trait]
    impl crate::adapter::AgentAdapter for Amnesiac {
        fn id(&self) -> &str {
            "amnesiac"
        }

        fn label(&self) -> &str {
            "Amnesiac"
        }

        fn capabilities(&self) -> genehub_proto::Capabilities {
            genehub_proto::Capabilities {
                interrupt: false,
                set_model: false,
                set_effort: false,
                set_fast: false,
                set_mode: false,
                permissions: false,
                resume: true,
                fork: false,
                attachments: false,
            }
        }

        async fn probe(&self) -> genehub_proto::ProbeState {
            genehub_proto::ProbeState::Ready
        }

        async fn catalog(&self, _providers: &ProviderMap) -> genehub_proto::Catalog {
            genehub_proto::Catalog {
                models: Vec::new(),
                modes: Vec::new(),
                commands: Vec::new(),
                runtime_axes: None,
                default_model: None,
                default_mode: None,
                default_effort: None,
            }
        }

        async fn start(&self, config: SessionConfig) -> Result<Box<dyn AgentSession>> {
            if config.resume.is_some() {
                return Err(anyhow!("no such thread"));
            }
            Ok(Box::new(Blank(LiveFeed::new(8))))
        }
    }

    #[async_trait::async_trait]
    impl crate::adapter::AgentAdapter for ContextRecorder {
        fn id(&self) -> &str {
            "recorder"
        }

        fn label(&self) -> &str {
            "Recorder"
        }

        fn capabilities(&self) -> genehub_proto::Capabilities {
            genehub_proto::Capabilities::default()
        }

        async fn probe(&self) -> genehub_proto::ProbeState {
            genehub_proto::ProbeState::Ready
        }

        async fn catalog(&self, _providers: &ProviderMap) -> genehub_proto::Catalog {
            genehub_proto::Catalog::default()
        }

        async fn start(&self, config: SessionConfig) -> Result<Box<dyn AgentSession>> {
            *self.0.lock().unwrap() = config.additional_system_prompt;
            Ok(Box::new(Blank(LiveFeed::new(8))))
        }
    }

    #[async_trait::async_trait]
    impl AgentSession for Blank {
        fn events(&self) -> LiveReader {
            self.0.subscribe().1
        }

        async fn send(&self, _input: PromptInput) -> Result<String> {
            Ok("t1".into())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            Ok(())
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            Ok(())
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: genehub_proto::PermissionOutcome,
        ) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl crate::adapter::AgentAdapter for ForkHarness {
        fn id(&self) -> &str {
            self.id
        }

        fn label(&self) -> &str {
            self.id
        }

        fn capabilities(&self) -> genehub_proto::Capabilities {
            genehub_proto::Capabilities {
                fork: self.native_fork,
                ..Default::default()
            }
        }

        async fn probe(&self) -> genehub_proto::ProbeState {
            genehub_proto::ProbeState::Ready
        }

        async fn catalog(&self, _providers: &ProviderMap) -> genehub_proto::Catalog {
            genehub_proto::Catalog {
                models: ["model", "model-alt"]
                    .into_iter()
                    .map(|id| genehub_proto::ModelInfo {
                        id: id.into(),
                        label: id.into(),
                        context_window: Some(10_000),
                        reasoning: true,
                        efforts: Vec::new(),
                        input_modalities: None,
                        supports_fast: false,
                    })
                    .collect(),
                modes: Vec::new(),
                commands: Vec::new(),
                runtime_axes: None,
                default_model: Some("model".into()),
                default_mode: None,
                default_effort: None,
            }
        }

        async fn start(&self, config: SessionConfig) -> Result<Box<dyn AgentSession>> {
            self.starts.lock().unwrap().push(config.resume);
            Ok(Box::new(ForkHarnessSession {
                id: self.id,
                native_fork: self.native_fork,
                prompts: self.prompts.clone(),
                events: LiveFeed::new(8),
            }))
        }
    }

    #[async_trait::async_trait]
    impl AgentSession for ForkHarnessSession {
        fn events(&self) -> LiveReader {
            self.events.subscribe().1
        }

        async fn send(&self, input: PromptInput) -> Result<String> {
            self.prompts.lock().unwrap().push(input);
            Ok(format!("turn-{}", self.prompts.lock().unwrap().len()))
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            Ok(())
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            Ok(())
        }

        async fn fork(&self, checkpoint: &str) -> Result<PersistHandle> {
            if !self.native_fork {
                anyhow::bail!("native fork disabled");
            }
            Ok(PersistHandle {
                agent_id: self.id.into(),
                value: serde_json::json!({ "checkpoint": checkpoint }),
            })
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: genehub_proto::PermissionOutcome,
        ) -> Result<()> {
            Ok(())
        }
    }

    fn completed_turn(checkpoint: Option<&str>) -> Vec<TimelineItem> {
        vec![
            TimelineItem::UserMessage {
                origin: None,
                id: "user-1".into(),
                text: "Investigate the failing deploy".into(),
                attachments: Vec::new(),
            },
            TimelineItem::AssistantMessage {
                id: "assistant-1".into(),
                text: "The health check path is stale".into(),
                received_at_ms: None,
            },
            TimelineItem::TurnSummary {
                id: "summary-1".into(),
                stats: TurnStats {
                    turn_id: "source-turn".into(),
                    outcome: TurnOutcome::Completed,
                    started_at_ms: 1,
                    finished_at_ms: 2,
                    duration_ms: 1,
                    usage: Usage::default(),
                    tool_calls: 3,
                    agent_id: None,
                    model_id: None,
                    fork_checkpoint: checkpoint.map(str::to_string),
                },
            },
        ]
    }

    #[tokio::test]
    async fn new_sessions_publish_their_origin_in_the_first_confirmed_row() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(workspace.path()),
            Arc::new(Registry::of(vec![Arc::new(ImportHarness)])),
        );
        for started_by_session in [true, false] {
            let revision = sessions.summary_source().revision();
            let created = sessions
                .create_durable(
                    "w1",
                    workspace.path().to_path_buf(),
                    test_target("historian", None),
                    None,
                    None,
                    CreationContext {
                        started_by_session,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let expected = if started_by_session {
                vec![store::SESSION_STARTED_LABEL.to_owned()]
            } else {
                Vec::new()
            };
            let stored = sessions.store.load_meta("w1", &created.id).unwrap();
            let observed = sessions
                .store
                .confirmed_metadata(&stored.catalog_ref())
                .unwrap();
            assert_eq!(created.labels, expected);
            assert_eq!(stored.labels, expected);
            assert_eq!(observed.labels, expected);
            assert_eq!(sessions.summary_source().revision(), revision + 1);
        }
    }

    #[tokio::test]
    async fn routing_metadata_change_keeps_the_same_agent_context() {
        let workspace = tempfile::tempdir().unwrap();
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(workspace.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: false,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: starts.clone(),
            })])),
        );
        let created = sessions
            .create_durable(
                "w1",
                workspace.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                Some((vec!["Flash".into()], Vec::new())),
                CreationContext::default(),
            )
            .await
            .unwrap();
        sessions
            .live(&created.id)
            .await
            .unwrap()
            .items
            .replace_all(timeline_rows(completed_turn(None)));

        let updated = sessions
            .switch_agent_routed(
                &created.id,
                SessionAgentTarget {
                    agent_id: "source".into(),
                    model_id: Some("model".into()),
                    mode_id: None,
                    effort_id: None,
                    fast: None,
                    runtime_values: Default::default(),
                },
                &ProviderMap::new(),
                vec!["Pro".into()],
                vec![crate::agent_routing::TAG_IMAGE.into()],
            )
            .await
            .unwrap();

        assert_eq!(updated.routing_tags, vec!["Pro"]);
        assert_eq!(updated.media_tags, vec![crate::agent_routing::TAG_IMAGE]);
        assert!(sessions
            .store
            .load_seed("w1", &created.id)
            .unwrap()
            .is_none());
        assert!(starts.lock().unwrap().is_empty());
    }

    /// Reads only `chatId` handles, as Cursor print mode does after ACP.
    struct ChatIdOnly(ForkHarness);

    #[async_trait::async_trait]
    impl crate::adapter::AgentAdapter for ChatIdOnly {
        fn id(&self) -> &str {
            self.0.id()
        }

        fn label(&self) -> &str {
            self.0.label()
        }

        fn capabilities(&self) -> genehub_proto::Capabilities {
            self.0.capabilities()
        }

        fn accepts_resume(&self, handle: &PersistHandle) -> bool {
            handle.value.get("chatId").is_some()
        }

        async fn probe(&self) -> genehub_proto::ProbeState {
            self.0.probe().await
        }

        async fn catalog(&self, providers: &ProviderMap) -> genehub_proto::Catalog {
            self.0.catalog(providers).await
        }

        async fn start(&self, config: SessionConfig) -> Result<Box<dyn AgentSession>> {
            self.0.start(config).await
        }
    }

    #[tokio::test]
    async fn an_unreadable_resume_handle_continues_from_genehub_history_once() {
        let workspace = tempfile::tempdir().unwrap();
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(workspace.path()),
            Arc::new(Registry::of(vec![Arc::new(ChatIdOnly(ForkHarness {
                id: "cursor",
                native_fork: false,
                prompts: prompts.clone(),
                starts: starts.clone(),
            }))])),
        );
        let created = sessions
            .create_durable(
                "w1",
                workspace.path().to_path_buf(),
                test_target("cursor", Some("model".into())),
                None,
                Some((Vec::new(), Vec::new())),
                CreationContext::default(),
            )
            .await
            .unwrap();
        {
            let live = sessions.live(&created.id).await.unwrap();
            live.items.replace_all(timeline_rows(completed_turn(None)));
            let mut meta = live.meta.lock().await;
            meta.persist = Some(PersistHandle {
                agent_id: "cursor".into(),
                value: serde_json::json!({ "sessionId": "acp-session-1" }),
            });
            meta.inbox.has_delivered = true;
            sessions.store.save_meta(&meta).unwrap();
        }

        let mut renamed = sessions.store.load_meta("w1", &created.id).unwrap();
        renamed.title = Some("Confirmed while the Agent was stopped".into());
        renamed.title_locked = true;
        sessions.store.save_meta(&renamed).unwrap();

        sessions
            .send(
                &created.id,
                "Continue the investigation".into(),
                Vec::new(),
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            *starts.lock().unwrap(),
            vec![None],
            "the ACP handle is not passed on"
        );
        {
            let sent = prompts.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].text.contains("Investigate the failing deploy"));
            assert!(sent[0].text.contains("The health check path is stale"));
            assert!(sent[0].text.contains("Continue the investigation"));
        }
        let live = sessions.live(&created.id).await.unwrap();
        let settled = sessions.store.load_meta("w1", &created.id).unwrap();
        assert!(live.meta.lock().await.persist.is_none());
        assert_eq!(settled.title, renamed.title);
        assert!(settled.title_locked);
        assert_eq!(
            sessions
                .store
                .load_seed("w1", &created.id)
                .unwrap()
                .expect("the handover seed stays auditable")
                .state,
            ContextSeedState::Applied
        );
    }

    #[tokio::test]
    async fn a_fork_carries_thumbnails_and_blob_refs_but_never_payloads() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = SessionManager::new(
            test_store(source_dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let summary = source
            .create_durable(
                "w1",
                source_dir.path().to_path_buf(),
                test_target("source", None),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let live = source.live(&summary.id).await.unwrap();
        let mut items = completed_turn(None);
        items.insert(
            1,
            TimelineItem::ToolCall {
                id: "tool-1".into(),
                name: "Read".into(),
                status: ToolStatus::Ok,
                detail: ToolCallDetail::Overview {
                    tool_kind: genehub_proto::ToolKind::Read,
                    overview: "assets/logo.png".into(),
                    input: "assets/logo.png".into(),
                    output: String::new(),
                },
                images: vec![genehub_proto::ToolImage {
                    alt: "Read: assets/logo.png".into(),
                    mime: "image/png".into(),
                    data_base64: None,
                    thumb: Some(genehub_proto::ImageThumb {
                        mime: "image/jpeg".into(),
                        data_base64: "dGh1bWI=".into(),
                        width: 64,
                        height: 32,
                    }),
                    path: Some("assets/logo.png".into()),
                }],
                started_at_ms: None,
                finished_at_ms: None,
            },
        );
        live.items.replace_all(timeline_rows(items));
        let blob_ref = BlobRef {
            id: "ab".repeat(32),
            bytes: 48,
            at: "ab:0:48".into(),
        };
        live.open_trunk
            .lock()
            .await
            .refs
            .insert("tool-1".into(), blob_ref.clone());

        let transfer = source
            .fork_export(&summary.id, "source-turn")
            .await
            .unwrap();
        let tool_row = transfer
            .blob_appendix
            .iter()
            .find(|row| row.item_id == "tool-1")
            .expect("the tool call has an appendix row");
        assert_eq!(tool_row.blob.as_ref(), Some(&blob_ref));
        let image_row = transfer
            .blob_appendix
            .iter()
            .find(|row| row.item_id == "tool-1:img:0")
            .expect("the image has an appendix row");
        assert_eq!(image_row.kind, genehub_proto::BlobKind::Image);
        assert_eq!(image_row.path.as_deref(), Some("assets/logo.png"));
        assert_eq!(
            image_row
                .thumb
                .as_ref()
                .map(|thumb| thumb.data_base64.as_str()),
            Some("dGh1bWI=")
        );
        // No payload crosses: nothing in the appendix or the items carries bytes.
        let encoded = serde_json::to_vec(&transfer).unwrap();
        assert!(!encoded
            .windows(9)
            .any(|window| window == b"aW1hZ2U".as_slice()));

        let target_dir = tempfile::tempdir().unwrap();
        let target_homes = crate::session::WorkspaceHomes::default();
        target_homes.attach("target-workspace", target_dir.path());
        let target = SessionManager::new(
            Store::new(target_homes),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "target",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let forked = target
            .fork_import_with_routing(
                "target-workspace",
                target_dir.path().to_path_buf(),
                transfer,
                ForkTarget {
                    workspace_id: Some("target-workspace".into()),
                    runtime: test_target("target", None),
                },
                &ProviderMap::new(),
                false,
                None,
            )
            .await
            .unwrap();
        let persisted = target
            .store
            .load_fork_appendix("target-workspace", &forked.id)
            .unwrap();
        // One row for the tool call, one for its image.
        assert_eq!(persisted.len(), 2);
        assert!(persisted.iter().any(|row| row.item_id == "tool-1:img:0"));
    }

    #[tokio::test]
    async fn cross_agent_fork_uses_a_bounded_seed_without_reusing_the_source_handle() {
        let dir = tempfile::tempdir().unwrap();
        let source_prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let source_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target_prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![
                Arc::new(ForkHarness {
                    id: "source",
                    native_fork: true,
                    prompts: source_prompts.clone(),
                    starts: source_starts.clone(),
                }),
                Arc::new(ForkHarness {
                    id: "target",
                    native_fork: false,
                    prompts: target_prompts.clone(),
                    starts: target_starts.clone(),
                }),
            ])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("source", None),
                Some("Deploy".into()),
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        let inherited = completed_turn(Some("native-checkpoint"));
        source_live
            .items
            .replace_all(timeline_rows(inherited.clone()));
        sessions
            .store
            .append_chat_items(None, "w1", &source.id, &inherited)
            .unwrap();

        let HistoryRead::Inspection(inspection) = sessions
            .read_history_layer(
                serde_json::from_value(
                    serde_json::json!({"sessionId": source.id, "layer": "inspect"}),
                )
                .unwrap(),
            )
            .await
            .unwrap()
        else {
            panic!("expected inspect history layer");
        };
        assert_eq!(inspection.summary.title, source.title);
        assert_eq!(inspection.narrative_item_count, 3);
        assert_eq!(inspection.coverage.omitted_item_count, 0);
        assert!(inspection.layers.iter().any(|layer| layer == "blobs"));
        let HistoryRead::Narrative(exact) = sessions
            .read_history_layer(serde_json::from_value(serde_json::json!({"sessionId": source.id, "layer": "narrative", "itemId": "assistant-1", "limit": 1})).unwrap())
            .await
            .unwrap()
        else {
            panic!("expected narrative history layer");
        };
        assert_eq!(exact.items.len(), 1);
        let HistoryRead::Rounds(round_page) = sessions
            .read_history_layer(
                serde_json::from_value(
                    serde_json::json!({"sessionId": source.id, "layer": "rounds", "limit": 1}),
                )
                .unwrap(),
            )
            .await
            .unwrap()
        else {
            panic!("expected rounds history layer");
        };
        assert_eq!(inspection.source, exact.source);
        assert_eq!(inspection.source, round_page.source);
        let narrative: Vec<_> = inherited
            .iter()
            .filter(|item| !store::is_work_item(item))
            .collect();
        let rounds = sessions
            .round_views(&source_live)
            .await
            .unwrap()
            .into_iter()
            .map(|view| view.summary)
            .collect::<Vec<_>>();
        let original = serde_json::to_vec(&(&narrative, &rounds)).unwrap();
        assert_eq!(
            exact.source.digest,
            format!("sha256:{:x}", Sha256::digest(original))
        );
        let HistoryRead::Context(context) = sessions
            .read_history_layer(serde_json::from_value(serde_json::json!({"sessionId": source.id, "layer": "context", "tokenBudget": 2_048})).unwrap())
            .await
            .unwrap()
        else {
            panic!("expected context history layer");
        };
        assert!(context.text.contains("ghref:item"));
        assert!(context
            .retrieval_commands
            .iter()
            .any(|command| command.contains("session narrative")));
        assert!(!context.references.is_empty());

        let fork = sessions
            .fork(
                &source.id,
                "source-turn",
                Some(ForkTarget {
                    workspace_id: None,
                    runtime: test_target("target", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(fork.agent_id, "target");
        let lineage = fork.lineage.as_ref().unwrap();
        assert_eq!(lineage.method, ForkMethod::ReconstructedContext);
        assert!(lineage.context.as_ref().unwrap().token_budget <= 3_500);
        let meta = sessions.store.load_meta("w1", &fork.id).unwrap();
        assert!(
            meta.persist.is_none(),
            "a cross-Agent handle must never leak"
        );
        assert_eq!(
            sessions
                .store
                .load_seed("w1", &fork.id)
                .unwrap()
                .unwrap()
                .state,
            ContextSeedState::Pending
        );

        sessions
            .send(
                &fork.id,
                "Continue with the fix".into(),
                Vec::new(),
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        {
            let prompts = target_prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].text.contains("Investigate the failing deploy"));
            assert!(prompts[0].text.contains("<current-user-message>"));
            assert!(prompts[0].text.contains("Continue with the fix"));
        }
        assert_eq!(target_starts.lock().unwrap().as_slice(), &[None]);
        assert!(source_starts.lock().unwrap().is_empty());
        assert!(source_prompts.lock().unwrap().is_empty());
        assert_eq!(
            sessions
                .store
                .load_seed("w1", &fork.id)
                .unwrap()
                .unwrap()
                .state,
            ContextSeedState::Applied
        );
        let stored = sessions.store.load_chat("w1", &fork.id).unwrap();
        assert!(stored.items.iter().any(|item| {
            matches!(item, TimelineItem::UserMessage { text, .. } if text == "Continue with the fix")
        }));
        assert!(!stored.items.iter().any(|item| {
            matches!(item, TimelineItem::UserMessage { text, .. } if text.contains("genehub-chat-history"))
        }));

        // The capsule is a one-time bootstrap. Later turns go to the target
        // Agent as ordinary user messages and cannot pay the history cost a
        // second time.
        // The first turn's execution holds the session until a terminal event
        // retires it — in production the pump does that on TurnCompleted, but
        // the harness fake never emits one, so the test settles the turn
        // itself before sending again.
        let fork_live = sessions.live(&fork.id).await.unwrap();
        let mut owner = fork_live.execution.lock().await;
        fork_live
            .finish_execution(
                &mut owner,
                SessionEvent::TurnCompleted {
                    turn_id: "turn-1".into(),
                    usage: Usage::default(),
                    fork_checkpoint: None,
                },
                false,
            )
            .await
            .unwrap();
        drop(owner);
        sessions
            .send(
                &fork.id,
                "Run the focused test".into(),
                Vec::new(),
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let prompts = target_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[1].text, "Run the focused test");
    }

    #[tokio::test]
    async fn portable_fork_moves_visible_history_to_a_validated_workspace_without_a_checkpoint() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = SessionManager::new(
            test_store(source_dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let summary = source
            .create_durable(
                "w1",
                source_dir.path().to_path_buf(),
                test_target("source", None),
                Some("Portable".into()),
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let live = source.live(&summary.id).await.unwrap();
        let mut source_items = completed_turn(Some("source-machine-secret"));
        if let TimelineItem::UserMessage { attachments, .. } = &mut source_items[0] {
            attachments.push(Attachment {
                name: "screen.png".into(),
                mime: "image/png".into(),
                path: Some("/source/private/screen.png".into()),
                data_base64: Some("aW1hZ2U=".into()),
                bytes: None,
            });
        }
        live.items.replace_all(timeline_rows(source_items));

        live.meta.lock().await.title = Some("unconfirmed title".into());
        let transfer = source
            .fork_export(&summary.id, "source-turn")
            .await
            .unwrap();
        assert_eq!(transfer.title.as_deref(), Some("Portable"));
        assert!(matches!(
            transfer.items.last(),
            Some(TimelineItem::TurnSummary { stats, .. }) if stats.fork_checkpoint.is_none()
        ));
        assert!(matches!(
            transfer.items.first(),
            Some(TimelineItem::UserMessage { attachments, .. })
                if attachments[0].path.is_none() && attachments[0].data_base64.is_some()
        ));

        let target_dir = tempfile::tempdir().unwrap();
        let target_homes = crate::session::WorkspaceHomes::default();
        target_homes.attach("target-workspace", target_dir.path());
        let target = SessionManager::new(
            Store::new(target_homes),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "target",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let mismatch = target
            .fork_import_with_routing(
                "other-workspace",
                target_dir.path().to_path_buf(),
                transfer.clone(),
                ForkTarget {
                    workspace_id: Some("target-workspace".into()),
                    runtime: test_target("target", None),
                },
                &ProviderMap::new(),
                false,
                None,
            )
            .await
            .unwrap_err();
        assert!(mismatch.to_string().contains("validated workspace"));

        let forked = target
            .fork_import_with_routing(
                "target-workspace",
                target_dir.path().to_path_buf(),
                transfer,
                ForkTarget {
                    workspace_id: Some("target-workspace".into()),
                    runtime: test_target("target", None),
                },
                &ProviderMap::new(),
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(forked.workspace_id, "target-workspace");
        assert_eq!(forked.agent_id, "target");
        assert_eq!(
            forked.lineage.as_ref().unwrap().method,
            ForkMethod::ReconstructedContext
        );
        let meta = target
            .store
            .load_meta("target-workspace", &forked.id)
            .unwrap();
        assert!(meta.persist.is_none());
        let seed = target
            .store
            .load_seed("target-workspace", &forked.id)
            .unwrap()
            .unwrap();
        assert!(seed.text.contains("remains on another machine"));
        assert!(!seed.text.contains("genet session inspect"));
        assert!(target
            .store
            .load_chat("target-workspace", &forked.id)
            .unwrap()
            .items
            .iter()
            .all(|item| !matches!(
                item,
                TimelineItem::TurnSummary { stats, .. } if stats.fork_checkpoint.is_some()
            )));
    }

    #[tokio::test]
    async fn same_agent_with_a_checkpoint_keeps_the_native_fork_path() {
        let dir = tempfile::tempdir().unwrap();
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: starts.clone(),
            })])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        source_live
            .items
            .replace_all(timeline_rows(completed_turn(Some("native-checkpoint"))));

        let fork = sessions
            .fork(
                &source.id,
                "source-turn",
                Some(ForkTarget {
                    workspace_id: None,
                    runtime: test_target("source", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(fork.lineage.unwrap().method, ForkMethod::NativeCheckpoint);
        let meta = sessions.store.load_meta("w1", &fork.id).unwrap();
        assert_eq!(meta.persist.as_ref().unwrap().agent_id, "source");
        assert!(sessions.store.load_seed("w1", &fork.id).unwrap().is_none());
        assert_eq!(starts.lock().unwrap().as_slice(), &[None]);
    }

    #[tokio::test]
    async fn a_cross_channel_fork_reconstructs_when_the_source_session_is_owned() {
        let dir = tempfile::tempdir().unwrap();
        let holder = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let source = holder
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let inherited = completed_turn(Some("native-checkpoint"));
        holder
            .store
            .append_chat_items(None, "w1", &source.id, &inherited)
            .unwrap();

        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let other = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: starts.clone(),
            })])),
        );
        listed_sessions(&other, None).await;
        let fork = other
            .fork(&source.id, "source-turn", None, &ProviderMap::new())
            .await
            .unwrap();

        assert_eq!(
            fork.lineage.unwrap().method,
            ForkMethod::ReconstructedContext
        );
        assert!(other.store.load_seed("w1", &fork.id).unwrap().is_some());
        assert!(starts.lock().unwrap().is_empty());
        holder
            .store
            .save_meta(&holder.store.load_meta("w1", &source.id).unwrap())
            .unwrap();
    }

    #[tokio::test]
    async fn explicit_same_agent_without_a_checkpoint_reconstructs_but_legacy_fork_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        source_live
            .items
            .replace_all(timeline_rows(completed_turn(None)));

        let fork = sessions
            .fork(
                &source.id,
                "source-turn",
                Some(ForkTarget {
                    workspace_id: None,
                    runtime: test_target("source", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            fork.lineage.unwrap().method,
            ForkMethod::ReconstructedContext
        );
        assert!(sessions.store.load_seed("w1", &fork.id).unwrap().is_some());

        let error = sessions
            .fork(&source.id, "source-turn", None, &ProviderMap::new())
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("that turn has no Agent fork checkpoint"));
    }

    #[tokio::test]
    async fn same_agent_without_native_fork_reconstructs_when_target_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "cursor",
                native_fork: false,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("cursor", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        source_live
            .items
            .replace_all(timeline_rows(completed_turn(None)));

        let fork = sessions
            .fork(
                &source.id,
                "source-turn",
                Some(ForkTarget {
                    workspace_id: Some("w1".into()),
                    runtime: test_target("cursor", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(fork.agent_id, "cursor");
        assert_eq!(
            fork.lineage.unwrap().method,
            ForkMethod::ReconstructedContext
        );
        assert!(sessions.store.load_seed("w1", &fork.id).unwrap().is_some());

        let error = sessions
            .fork(&source.id, "source-turn", None, &ProviderMap::new())
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("the cursor agent does not support forking"));
    }

    #[tokio::test]
    async fn a_running_session_reconstructs_instead_of_native_fork() {
        let dir = tempfile::tempdir().unwrap();
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: true,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: starts.clone(),
            })])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        source_live
            .items
            .replace_all(timeline_rows(completed_turn(Some("native-checkpoint"))));
        source_live.execution_facts.lock().await.status = SessionStatus::Running;

        let fork = sessions
            .fork(
                &source.id,
                "source-turn",
                Some(ForkTarget {
                    workspace_id: None,
                    runtime: test_target("source", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            fork.lineage.unwrap().method,
            ForkMethod::ReconstructedContext
        );
        assert!(sessions.store.load_seed("w1", &fork.id).unwrap().is_some());
        assert!(sessions
            .store
            .load_meta("w1", &fork.id)
            .unwrap()
            .persist
            .is_none());
        assert!(starts.lock().unwrap().is_empty());
        assert!(matches!(source_live.status().await, SessionStatus::Running));
    }

    #[tokio::test]
    async fn a_running_session_can_reconstruct_an_in_progress_turn() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "cursor",
                native_fork: false,
                prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
                starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            })])),
        );
        let source = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("cursor", Some("model".into())),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();
        let source_live = sessions.live(&source.id).await.unwrap();
        source_live.items.replace_all(timeline_rows(vec![
            TimelineItem::UserMessage {
                origin: None,
                id: "user-live".into(),
                text: "What can you help with?".into(),
                attachments: Vec::new(),
            },
            TimelineItem::AssistantMessage {
                id: "assistant-live".into(),
                text: "I can investigate errors".into(),
                received_at_ms: None,
            },
        ]));
        source_live.execution_facts.lock().await.status = SessionStatus::Waiting;

        let fork = sessions
            .fork(
                &source.id,
                "live-turn",
                Some(ForkTarget {
                    workspace_id: Some("w1".into()),
                    runtime: test_target("cursor", None),
                }),
                &ProviderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            fork.lineage.unwrap().method,
            ForkMethod::ReconstructedContext
        );
        let items = sessions.store.load_chat("w1", &fork.id).unwrap().items;
        assert_eq!(items.len(), 2);
        assert!(matches!(
            items.last(),
            Some(TimelineItem::AssistantMessage { text, .. })
                if text == "I can investigate errors"
        ));

        let transfer = sessions.fork_export(&source.id, "live-turn").await.unwrap();
        assert_eq!(transfer.items.len(), 2);
    }

    #[tokio::test]
    async fn import_discovery_is_opaque_two_stage_and_filters_durable_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ImportHarness)])),
        );

        let listing = sessions
            .list_imports("w1", dir.path().to_path_buf(), Some(20))
            .await
            .unwrap();
        let candidate = &listing.sources[0].candidates[0];
        assert!(candidate.candidate_id.starts_with("ic_"));
        assert!(
            !serde_json::to_string(&listing)
                .unwrap()
                .contains("native-secret-42"),
            "a provider handle crossed the RPC boundary"
        );

        let imported = sessions
            .import("w1", dir.path().to_path_buf(), &candidate.candidate_id)
            .await
            .unwrap();
        assert_eq!(imported.agent_id, "historian");
        assert_eq!(
            imported.imported.as_ref().unwrap().continuation,
            ImportContinuation::Native
        );
        let coverage = imported
            .imported
            .as_ref()
            .and_then(|origin| origin.coverage.as_ref())
            .expect("new imports report structured coverage");
        assert_eq!(coverage.source_item_count, Some(1));
        assert_eq!(coverage.retained_item_count, 1);
        assert_eq!(coverage.omitted_item_count, 0);
        assert_eq!(coverage.retrieval, RetrievalCapability::Genehub);
        assert_eq!(
            sessions
                .history_snapshot(&imported.id, None, None)
                .await
                .unwrap()
                .items
                .len(),
            1
        );

        let refreshed = sessions
            .list_imports("w1", dir.path().to_path_buf(), Some(20))
            .await
            .unwrap();
        assert!(refreshed.sources[0].candidates.is_empty());
        assert_eq!(refreshed.filtered_duplicates, 1);
    }

    #[test]
    fn oversized_imports_keep_a_bounded_recent_window_that_can_fit_one_rpc() {
        let items = (0..(IMPORT_VISIBLE_ITEMS + 100))
            .map(|index| TimelineItem::AssistantMessage {
                id: format!("i-{index}"),
                text: "reply".into(),
                received_at_ms: None,
            })
            .collect();
        let (bounded, omitted, altered) = bound_imported_items(items);
        assert_eq!(omitted, 100);
        assert_eq!(altered, 0);
        assert!(matches!(
            bounded.first(),
            Some(TimelineItem::Compaction { .. })
        ));
        assert!(bounded.len() <= IMPORT_VISIBLE_ITEMS + 1);

        let huge = vec![TimelineItem::AssistantMessage {
            id: "huge".into(),
            text: "四".repeat(IMPORT_VISIBLE_BYTES),
            received_at_ms: None,
        }];
        let (bounded, omitted, altered) = bound_imported_items(huge);
        assert_eq!((omitted, altered), (0, 1));
        assert!(serde_json::to_vec(&bounded).unwrap().len() < IMPORT_VISIBLE_BYTES);

        let huge_tool = vec![TimelineItem::ToolCall {
            id: "huge-tool".into(),
            name: "external".into(),
            status: ToolStatus::Ok,
            detail: ToolCallDetail::Unknown {
                raw: serde_json::json!({ "payload": "x".repeat(IMPORT_VISIBLE_BYTES * 2) }),
            },
            images: vec![],
            started_at_ms: None,
            finished_at_ms: None,
        }];
        let (bounded, omitted, altered) = bound_imported_items(huge_tool);
        assert_eq!((omitted, altered), (0, 1));
        assert!(matches!(
            bounded.first(),
            Some(TimelineItem::Compaction { reason, .. })
                if reason.contains("单条历史记录过长")
        ));
        assert!(serde_json::to_vec(&bounded).unwrap().len() < IMPORT_VISIBLE_BYTES);
    }

    #[tokio::test]
    async fn an_agent_that_cannot_resume_starts_over_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(Amnesiac)])),
        );
        let stale = PersistHandle {
            agent_id: "amnesiac".into(),
            value: serde_json::json!({ "threadId": "gone" }),
        };
        sessions
            .store
            .save_meta(&SessionMeta {
                inbox: Default::default(),
                execution_retired: false,
                execution_cleanup: None,
                activity: Default::default(),
                message_preview: None,
                latest_reply: None,
                drafts: vec![],
                agent_id: "amnesiac".into(),
                persist: Some(stale),
                ..meta()
            })
            .unwrap();

        let live = sessions.live("s1").await.unwrap();
        sessions
            .ensure_started(&live, &ProviderMap::new())
            .await
            .expect("a conversation whose thread is gone is stranded for good");

        let told = live
            .items
            .ordered()
            .any(|item| matches!(item.as_ref(), TimelineItem::Error { message, .. } if message.contains("Amnesiac")));
        assert!(
            told,
            "the agent answers with no memory of the conversation above and nothing says why"
        );
        assert_eq!(
            sessions.store.load_meta("w1", "s1").unwrap().persist,
            None,
            "a handle that just failed to resume names a thread that is gone"
        );
    }

    #[tokio::test]
    async fn browser_preview_url_prefix_is_not_injected_but_path_guidance_is() {
        let dir = tempfile::tempdir().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(None));
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ContextRecorder(
                captured.clone(),
            ))])),
        );
        sessions
            .store
            .save_meta(&SessionMeta {
                inbox: Default::default(),
                execution_retired: false,
                execution_cleanup: None,
                activity: Default::default(),
                message_preview: None,
                latest_reply: None,
                drafts: vec![],
                agent_id: "recorder".into(),
                ..meta()
            })
            .unwrap();
        let base = "https://app.example/relay-dev-2/assets/preview/v2/m_device/w1/r_project/";

        sessions
            .send(
                "s1",
                "生成报告".into(),
                vec![],
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let prompt = captured.lock().unwrap().clone();
        let prompt = prompt.expect("path-linking guidance should reach the adapter");
        assert!(
            !prompt.contains(base),
            "deployment-bound Preview prefixes must not become Agent system guidance"
        );
        assert!(
            prompt.contains("index.html") && prompt.contains("Never link a directory"),
            "Agents still need file-path linking rules, especially HTML entry files"
        );
        assert!(
            !prompt.contains("available_skills"),
            "unit tests without a skills dir must not invent a Skill catalog"
        );
        sessions.shutdown().await;
    }

    #[tokio::test]
    async fn daemon_skills_are_injected_into_every_adapter_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let skills = tempfile::tempdir().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(None));
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(ContextRecorder(
                captured.clone(),
            ))])),
        )
        .with_builtin_skills(skills.path(), Some(PathBuf::from("/opt/genehub/genet-dev")));
        sessions
            .store
            .save_meta(&SessionMeta {
                inbox: Default::default(),
                execution_retired: false,
                execution_cleanup: None,
                activity: Default::default(),
                message_preview: None,
                latest_reply: None,
                drafts: vec![],
                agent_id: "recorder".into(),
                ..meta()
            })
            .unwrap();

        sessions
            .send(
                "s1",
                "查一下上一轮会话".into(),
                vec![],
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let prompt = captured.lock().unwrap().clone().expect("catalog");
        assert!(prompt.contains("index.html"));
        assert!(prompt.contains("genehub-introspect"));
        assert!(prompt.contains("genehub-preview"));
        assert!(prompt.contains("<name>genehub</name>"));
        assert!(!prompt.contains("genehub-speech-runtime"));
        assert!(prompt.contains("/opt/genehub/genet-dev"));
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("<location>"));
        sessions.shutdown().await;
    }

    /// A `Live` with its own throwaway store. The directory handle comes back
    /// with it so the caller keeps it alive for the length of the test.
    fn live_session(meta: SessionMeta) -> (Arc<Live>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let live = Arc::new(Live::new(meta, test_store(dir.path())));
        (live, dir)
    }

    #[tokio::test]
    async fn restart_recovers_only_sent_inputs_with_a_completed_durable_turn() {
        let mut initial = meta();
        for (id, turn) in [("user-1", "source-turn"), ("pending", "unfinished")] {
            initial.inbox.entries.push(store::InboxEntry {
                message_id: id.into(),
                received_at_ms: 1,
                digest: String::new(),
                source: "user".into(),
                task_run_id: None,
                state: "sent".into(),
                turn_id: Some(turn.into()),
            });
        }
        let (live, _store_dir) = live_session(initial);
        let mut current = live.meta.lock().await;
        live.checkpoint_meta(&mut current).unwrap();
        drop(current);
        live.store
            .append_chat_items(Some(&live.projection), "w1", "s1", &completed_turn(None))
            .unwrap();
        let revision = live.projection.revision();

        live.recover_input_receipts(false).await.unwrap();
        assert_eq!(live.projection.revision(), revision);
        live.recover_input_receipts(true).await.unwrap();
        assert_eq!(live.projection.revision(), revision + 1);
        let saved = live.store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.inbox.entries[0].state, "handled");
        assert_eq!(saved.inbox.entries[1].state, "sent");

        live.recover_input_receipts(true).await.unwrap();
        assert_eq!(live.projection.revision(), revision + 1);
    }

    async fn claim_test_execution(live: &Arc<Live>) -> Execution {
        let mut handover = live.claim_execution(false, None, None).await.unwrap();
        handover.complete = true;
        live.execution.lock().await.as_ref().unwrap().clone()
    }

    #[tokio::test]
    async fn active_execution_is_projected_only_in_its_own_workspace() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let homes = crate::session::WorkspaceHomes::default();
        homes.attach("w1", first.path());
        homes.attach("w2", second.path());
        let store = Store::new(homes);
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let copy = SessionMeta {
            workspace_id: "w2".into(),
            cwd: second.path().into(),
            ..meta.clone()
        };
        store.save_meta(&copy).unwrap();
        let sessions = SessionManager::new(store.clone(), Arc::new(Registry::builtin_only()));
        let live = Arc::new(Live::new(meta, store));
        live.execution_facts.lock().await.status = SessionStatus::Running;
        sessions
            .sessions
            .write()
            .await
            .insert(copy.id.clone(), live);

        let active = sessions
            .store
            .metadata_page(
                &SessionPageScope::new(None, false, true),
                None,
                100,
                Some(sessions.live_session_refs(DIRECTORY_ACTIVITY).await),
            )
            .await
            .unwrap()
            .0;
        assert_eq!(
            active
                .iter()
                .map(|meta| meta.workspace_id.as_str())
                .collect::<Vec<_>>(),
            ["w1"]
        );
        assert_eq!(
            sessions.project_meta(&copy, false).await.status,
            SessionStatus::Idle
        );
    }

    #[tokio::test]
    async fn pending_decision_does_not_block_another_project_in_the_same_home() {
        let home = tempfile::tempdir().unwrap();
        let homes = crate::session::WorkspaceHomes::default();
        homes.attach_project("w1", "owner", home.path());
        homes.attach_project("w2", "neighbor", home.path());
        let store = Store::new(homes);
        store
            .save_meta(&SessionMeta {
                pending_permission: Some(interaction(PermissionRequestKind::Permission)),
                ..meta()
            })
            .unwrap();

        assert!(store
            .pending_interactions(&["w2".into()])
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .pending_interactions(&["w1".into(), "w2".into()])
                .await
                .unwrap(),
            ["s1"]
        );
    }

    #[tokio::test]
    async fn a_renamed_session_keeps_the_name_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();

        let summary = sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    title: Some("  收尾发布  ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(summary.title.as_deref(), Some("收尾发布"));
        assert_eq!(
            sessions
                .store
                .load_meta("w1", "s1")
                .unwrap()
                .title
                .as_deref(),
            Some("收尾发布"),
            "the new name only reached the copy in memory, so it is lost on restart"
        );
    }

    #[tokio::test]
    async fn labels_compose_across_writers_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();

        sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    add: Some(words(&[" 4090 ", "pm"])),
                    remove: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // A second writer that only knows its own change must not drop "pm".
        let summary = sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    add: Some(words(&["评审", "4090"])),
                    remove: Some(words(&["4090"])),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(summary.labels, words(&["pm", "评审", "4090"]));
        assert_eq!(
            sessions.store.load_meta("w1", "s1").unwrap().labels,
            summary.labels,
            "labels only reached the copy in memory"
        );

        let error = sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    add: Some(words(&["十一个字符的标签名称呀"])),
                    remove: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invalid session label"));
        assert!(sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    add: Some(words(&["  "])),
                    remove: None,
                    ..Default::default()
                }
            )
            .await
            .is_err());
        let too_many: Vec<String> = (0..16).map(|n| format!("l{n}")).collect();
        assert!(sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    add: Some(too_many),
                    remove: None,
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert_eq!(
            sessions.metadata_summary("s1", None).await.unwrap().labels,
            words(&["pm", "评审", "4090"]),
            "a refused change must leave the labels untouched"
        );
    }

    #[tokio::test]
    async fn a_session_cannot_be_renamed_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();

        assert!(
            sessions
                .update_meta(
                    "s1",
                    SessionMetaPatch {
                        title: Some("   ".into()),
                        ..Default::default()
                    }
                )
                .await
                .is_err(),
            "a blank name is a row with nothing on it, and no way back to a real one"
        );
    }

    #[tokio::test]
    async fn an_agent_title_replaces_the_first_prompt_title() {
        let (live, _dir) = live_session(SessionMeta {
            inbox: Default::default(),
            execution_retired: false,
            execution_cleanup: None,
            activity: Default::default(),
            message_preview: None,
            latest_reply: None,
            open_turn: None,
            drafts: vec![],
            title: Some("Fix the login redirect".into()),
            ..meta()
        });
        let (_, mut updates) = live.events.subscribe();
        live.apply_update(SessionEvent::TitleChanged {
            title: "  修复登录跳转  ".into(),
        })
        .await;
        assert!(
            updates.try_recv().is_none(),
            "metadata entered the live turn stream"
        );
        assert_eq!(
            live.meta.lock().await.title.as_deref(),
            Some("修复登录跳转")
        );
        assert_eq!(
            live.store.load_meta("w1", "s1").unwrap().title.as_deref(),
            Some("修复登录跳转"),
            "the agent title only reached memory, so it is lost on restart"
        );
        assert!(
            !live.meta.lock().await.title_locked,
            "an extracted title must stay replaceable by a later extraction"
        );

        // A confirmed Human title can arrive while the producer still has its
        // previous provisional title. Automatic writes must use the confirmed one.
        let mut renamed = live.store.load_meta("w1", "s1").unwrap();
        renamed.title = Some("Human confirmed title".into());
        renamed.title_locked = true;
        live.store.save_meta(&renamed).unwrap();
        live.apply_update(SessionEvent::TitleChanged {
            title: "新的自动标题".into(),
        })
        .await;
        assert_eq!(
            live.store.load_meta("w1", "s1").unwrap().title,
            renamed.title
        );

        live.edit_meta(|next| next.effort_id = Some("high".into()))
            .await
            .unwrap();
        let saved = live.store.load_meta("w1", "s1").unwrap();
        assert_eq!(saved.title, renamed.title);
        assert!(saved.title_locked);
        assert_eq!(saved.effort_id.as_deref(), Some("high"));
    }

    #[tokio::test]
    async fn a_catalog_heading_does_not_replace_the_first_prompt_title() {
        let (live, _dir) = live_session(SessionMeta {
            title: Some("genet-beta 更新到最新".into()),
            ..meta()
        });
        let _ = apply(
            &live,
            SessionEvent::TitleChanged {
                title: "Skill Selection Guidance".into(),
            },
        )
        .await;
        assert_eq!(
            live.meta.lock().await.title.as_deref(),
            Some("genet-beta 更新到最新")
        );
    }

    #[tokio::test]
    async fn interrupted_narrative_is_retained_until_the_log_accepts_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        let store = &sessions.store;
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let message = |id: &str, text: &str| TimelineItem::UserMessage {
            id: id.into(),
            text: text.into(),
            origin: None,
            attachments: Vec::new(),
        };
        let settled = message("u1", "durable");
        let pending = message("u2", "interrupted");
        store
            .append_chat_items(None, "w1", "s1", std::slice::from_ref(&settled))
            .unwrap();
        store
            .write_open_turn(
                "w1",
                "s1",
                &[message("u1", "old checkpoint"), pending.clone()],
            )
            .unwrap();

        let mut chat = store.load_chat("w1", "s1").unwrap();
        let path = store.session_dir("w1", "s1").unwrap().join("chat.jsonl");
        let saved = path.with_extension("saved");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            sessions
                .recover_interrupted_turn(&meta, &mut chat)
                .await
                .unwrap(),
            ["u2"]
        );
        assert_eq!(chat.items, [settled.clone(), pending.clone()]);
        assert_eq!(store.load_open_turn("w1", "s1").unwrap().len(), 2);

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(saved, &path).unwrap();
        let mut chat = store.load_chat("w1", "s1").unwrap();
        assert!(sessions
            .recover_interrupted_turn(&meta, &mut chat)
            .await
            .unwrap()
            .is_empty());
        assert!(store.load_open_turn("w1", "s1").unwrap().is_empty());
        assert_eq!(
            store.load_chat("w1", "s1").unwrap().items,
            [settled, pending]
        );
    }

    #[tokio::test]
    async fn round_ledger_retries_without_publishing_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let owner = meta.catalog_ref();
        let live = Live::new(meta, store.clone());
        let mut ledger = live.rounds.lock().await;
        let record = RoundRecord {
            schema_version: rounds::SCHEMA_VERSION,
            round_id: "r1".into(),
            ord: 0,
            user_item_id: None,
            started_at_ms: 1,
            ended_at_ms: 0,
            outcome: None,
            adapter_turn_ids: vec!["t1".into()],
            blocked_ms: 0,
            synthesized: false,
            trunk_count: 0,
            user_preview: None,
        };
        ledger.stage(record.clone());
        ledger.flush(&live, &owner).unwrap();
        assert_eq!(
            live.confirmed_round_records().await.unwrap().as_slice(),
            [record.clone()]
        );
        let next = item("between-rounds", "confirmed narrative");
        store
            .append_chat_items(
                Some(&live.projection),
                &owner.workspace_id,
                &owner.id,
                &[next],
            )
            .unwrap();
        assert_eq!(live.round_records_source.revision(), 1);
        let revision = live.projection.revision();
        assert_eq!(revision, 2);
        let path = store
            .session_dir(&owner.workspace_id, &owner.id)
            .unwrap()
            .join("chat.jsonl");
        let backup = path.with_extension("saved");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();

        ledger.stage(RoundRecord {
            outcome: Some(RoundOutcome::Completed),
            ended_at_ms: 2,
            ..record
        });
        assert!(ledger.flush(&live, &owner).is_err());
        assert_eq!(
            live.confirmed_round_records().await.unwrap()[0].outcome,
            None
        );
        assert_eq!(live.projection.revision(), revision);
        assert_eq!(ledger.next_ordinal(None).unwrap(), 1);

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        ledger.flush(&live, &owner).unwrap();
        assert!(ledger.pending.is_empty());
        assert_eq!(live.projection.revision(), revision + 1);
        assert_eq!(
            live.confirmed_round_records().await.unwrap()[0].outcome,
            Some(RoundOutcome::Completed)
        );
        let persisted = store.load_chat(&owner.workspace_id, &owner.id).unwrap();
        assert_eq!(persisted.rounds.len(), 1);
        assert_eq!(persisted.rounds[0].outcome, Some(RoundOutcome::Completed));
    }

    #[tokio::test]
    async fn begin_round_does_not_start_an_unconfirmed_round() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let live = Live::new(meta.clone(), store.clone());
        let chat = store
            .session_dir(&meta.workspace_id, &meta.id)
            .unwrap()
            .join("chat.jsonl");
        std::fs::create_dir(&chat).unwrap();

        assert!(live.confirmed_round_records().await.unwrap().is_empty());
        live.begin_round(None, "t1", "u1").await.unwrap_err();
        assert!(live.active_round.lock().await.is_none());
        let ledger = live.rounds.lock().await;
        assert_eq!(
            ledger.pending.len(),
            1,
            "failed durable intent remains retryable"
        );
        assert_eq!(
            live.projection.revision(),
            0,
            "failed writes are not published"
        );
    }

    #[tokio::test]
    async fn begin_round_preserves_earlier_trunk_directories_when_ledger_has_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let owner = meta.catalog_ref();
        let earlier = RoundRecord {
            schema_version: rounds::SCHEMA_VERSION,
            round_id: "earlier".into(),
            ord: 2,
            user_item_id: None,
            started_at_ms: 1,
            ended_at_ms: 2,
            outcome: Some(RoundOutcome::Completed),
            adapter_turn_ids: vec!["t0".into()],
            blocked_ms: 0,
            synthesized: false,
            trunk_count: 0,
            user_preview: None,
        };
        store
            .append_round(&owner.workspace_id, &owner.id, &earlier)
            .unwrap();
        let missing_record = store
            .session_dir(&owner.workspace_id, &owner.id)
            .unwrap()
            .join("rounds/r-003");
        std::fs::create_dir_all(&missing_record).unwrap();
        let prior_trunk = missing_record.join("t-0000.jsonl");
        std::fs::write(&prior_trunk, b"retained trunk").unwrap();
        let live = Live::new(meta, store);
        live.begin_round(None, "t1", "u1").await.unwrap();
        let rounds = live.confirmed_round_records().await.unwrap();
        assert_eq!(rounds[0], earlier);
        assert_eq!(rounds[1].ord, 4);
        assert_eq!(std::fs::read(prior_trunk).unwrap(), b"retained trunk");
    }

    #[tokio::test]
    async fn round_ledger_confirms_an_append_reported_failed_after_sync() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let meta = meta();
        store.save_meta(&meta).unwrap();
        let owner = meta.catalog_ref();
        let live = Live::new(meta, store.clone());
        let mut ledger = live.rounds.lock().await;
        let record = RoundRecord {
            schema_version: rounds::SCHEMA_VERSION,
            round_id: "r1".into(),
            ord: 0,
            user_item_id: None,
            started_at_ms: 1,
            ended_at_ms: 2,
            outcome: Some(RoundOutcome::Completed),
            adapter_turn_ids: vec!["t1".into()],
            blocked_ms: 0,
            synthesized: false,
            trunk_count: 0,
            user_preview: None,
        };
        let path = store
            .session_dir(&owner.workspace_id, &owner.id)
            .unwrap()
            .join("chat.jsonl");
        let following = RoundRecord {
            round_id: "r2".into(),
            ord: 1,
            adapter_turn_ids: vec!["t2".into()],
            ..record.clone()
        };
        ledger.stage(RoundRecord {
            outcome: None,
            ended_at_ms: 0,
            ..record.clone()
        });
        ledger.stage(following.clone());
        ledger.stage(record.clone());
        Store::fail_next_chat_append(&path, store::ChatAppendPoint::BeforeSync);
        assert!(ledger.flush(&live, &owner).is_err());
        assert_eq!(ledger.pending.len(), 2);
        assert_eq!(live.projection.revision(), 0);
        assert_eq!(live.round_records_source.revision(), 0);
        assert!(live.confirmed_round_records().await.unwrap().is_empty());

        Store::fail_next_chat_append_after_sync(&path);
        ledger.flush(&live, &owner).unwrap();

        assert!(ledger.pending.is_empty());
        assert_eq!(live.projection.revision(), 1);
        assert_eq!(live.round_records_source.revision(), 1);
        assert_eq!(
            live.confirmed_round_records().await.unwrap().as_slice(),
            [record.clone(), following.clone()]
        );
        assert_eq!(
            store
                .load_chat(&owner.workspace_id, &owner.id)
                .unwrap()
                .rounds,
            [record, following]
        );
    }

    #[tokio::test]
    async fn list_rewrites_a_catalog_heading_to_the_first_user_line() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        let mut session = meta();
        session.title = Some("Skill Selection Guidance".into());
        sessions.store.save_meta(&session).unwrap();
        sessions
            .store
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

        let listed = listed_sessions(&sessions, None).await;
        assert_eq!(listed[0].title.as_deref(), Some("genet-beta 更新到最新"));
        assert_eq!(
            sessions
                .store
                .load_meta("w1", "s1")
                .unwrap()
                .title
                .as_deref(),
            Some("genet-beta 更新到最新")
        );
    }

    #[tokio::test]
    async fn a_latin_agent_title_does_not_replace_a_cjk_prompt_title() {
        let (live, _dir) = live_session(SessionMeta {
            inbox: Default::default(),
            execution_retired: false,
            execution_cleanup: None,
            activity: Default::default(),
            message_preview: None,
            latest_reply: None,
            open_turn: None,
            drafts: vec![],
            title: Some("生成三张风景画，简笔风".into()),
            ..meta()
        });
        let _ = apply(
            &live,
            SessionEvent::TitleChanged {
                title: "Sketchy Scenery Creator".into(),
            },
        )
        .await;
        assert_eq!(
            live.meta.lock().await.title.as_deref(),
            Some("生成三张风景画，简笔风")
        );
    }

    #[tokio::test]
    async fn an_agent_title_does_not_replace_a_name_the_user_typed() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    title: Some("我起的名字".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let live = sessions.live("s1").await.unwrap();

        let _ = apply(
            &live,
            SessionEvent::TitleChanged {
                title: "Agent 想改的名字".into(),
            },
        )
        .await;

        assert_eq!(live.meta.lock().await.title.as_deref(), Some("我起的名字"));
        assert!(
            live.meta.lock().await.title_locked,
            "rename must lock the name so the next agent title cannot undo it"
        );
        assert_eq!(
            sessions
                .store
                .load_meta("w1", "s1")
                .unwrap()
                .title
                .as_deref(),
            Some("我起的名字")
        );
    }

    #[tokio::test]
    async fn a_renamed_session_is_not_renamed_again_by_its_first_message() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        sessions
            .update_meta(
                "s1",
                SessionMetaPatch {
                    title: Some("我起的名字".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // The condition `send` uses before naming a session from what was said.
        let named = sessions
            .live("s1")
            .await
            .unwrap()
            .meta
            .lock()
            .await
            .title
            .is_some();

        assert!(
            named,
            "the daemon would overwrite the user's title with the first message"
        );
    }

    #[tokio::test]
    async fn deleting_a_session_takes_its_timeline_and_scratch_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        sessions
            .store
            .append_chat_items(None, "w1", "s1", &[item("a", "hi")])
            .unwrap();
        let scratch = sessions.store.scratch_dir("w1", "s1").unwrap();
        std::fs::create_dir_all(&scratch).unwrap();

        sessions.delete("s1").await.unwrap();

        assert!(sessions
            .store
            .list_meta_for_recovery()
            .await
            .unwrap()
            .is_empty());
        assert!(sessions.store.load_chat("w1", "s1").is_err());
        assert!(
            !scratch.exists(),
            "the agent's own copy of the conversation outlived the delete"
        );
        assert!(dir.path().join(".genethub/tombstones/s1.json").is_file());
    }

    #[tokio::test]
    async fn deleting_a_session_twice_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();

        sessions.delete("s1").await.unwrap();

        assert!(
            sessions.delete("s1").await.is_ok(),
            "two windows deleting the same row would show the second one an error"
        );
    }

    #[tokio::test]
    async fn a_tombstone_hides_residual_files_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        let saved = std::fs::read(dir.path().join(".genethub/sessions/s1/meta.json")).unwrap();

        sessions.delete("s1").await.unwrap();
        let residual = dir.path().join(".genethub/sessions/s1");
        std::fs::create_dir_all(&residual).unwrap();
        std::fs::write(residual.join("meta.json"), saved).unwrap();

        let restarted = manager(dir.path());
        assert!(listed_sessions(&restarted, None).await.is_empty());
        let refused = restarted.store.save_meta(&meta()).unwrap_err();
        assert!(
            refused
                .downcast_ref::<super::store::SessionDeleted>()
                .is_some(),
            "a physically residual deleted session could be resurrected: {refused}"
        );
        restarted.delete("s1").await.unwrap();
        assert!(!residual.exists(), "retry did not collect residual files");
    }

    #[tokio::test]
    async fn tombstone_cleanup_waits_for_a_legacy_workspace_writer() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = manager(dir.path());
        sessions.store.save_meta(&meta()).unwrap();
        let saved = std::fs::read(dir.path().join(".genethub/sessions/s1/meta.json")).unwrap();
        sessions.delete("s1").await.unwrap();
        drop(sessions);

        let residual = dir.path().join(".genethub/sessions/s1");
        std::fs::create_dir_all(&residual).unwrap();
        std::fs::write(residual.join("meta.json"), saved).unwrap();
        let legacy = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join(".genethub/owner.lock"))
            .unwrap();
        // Dropping the manager releases its locks asynchronously because the
        // event pump owns a final Store clone. Under the full parallel suite
        // that task may need a scheduler turn before the legacy writer can
        // take over, so exercise the real retry boundary instead of racing it.
        let mut locked = false;
        for _ in 0..40 {
            match crate::fs_lock::try_lock_exclusive(
                &legacy,
                &dir.path().join(".genethub/owner.lock"),
            ) {
                Ok(()) => {
                    locked = true;
                    break;
                }
                Err(error) if crate::lifecycle::lock_contended(&error) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(error) => panic!("locking the legacy writer failed: {error}"),
            }
        }
        assert!(
            locked,
            "the dropped manager did not release its legacy lock"
        );

        let restarted = manager(dir.path());
        assert!(listed_sessions(&restarted, None).await.is_empty());
        assert!(residual.exists(), "cleanup raced the legacy writer");
        drop(legacy);
        // This bare manager has no Daemon discovery task. Drive its real
        // maintenance entry here; cached presentation reads deliberately do
        // not trigger cleanup. Keep the row hidden throughout the deferred reap.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while residual.exists() && tokio::time::Instant::now() < deadline {
            restarted.store.reconcile_observation(None).await.unwrap();
            assert!(listed_sessions(&restarted, None).await.is_empty());
            if residual.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        assert!(
            !residual.exists(),
            "cleanup did not resume after the legacy writer left"
        );
    }

    #[tokio::test]
    async fn an_item_is_upserted_rather_than_duplicated() {
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: item("a", ""),
            },
        )
        .await;
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: item("a", "final"),
            },
        )
        .await;

        let items: Vec<_> = live.items.ordered().collect();
        assert_eq!(items.len(), 1);
        match items[0].as_ref() {
            TimelineItem::AssistantMessage {
                id,
                text,
                received_at_ms,
            } => {
                assert_eq!(id, "a");
                assert_eq!(text, "final");
                assert!(received_at_ms.is_some());
            }
            other => panic!("unexpected {other:?}"),
        };
    }

    #[tokio::test]
    async fn a_bare_tool_update_inherits_the_card_it_replaces() {
        // ACP shape: the initial event carries title/kind, the completion
        // update only carries status and rawOutput. The update must not blank
        // the card the initial event filled in.
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::ToolCall {
                    id: "call-1".into(),
                    name: "Read File".into(),
                    status: ToolStatus::Running,
                    detail: ToolCallDetail::Read {
                        path: "src/main.rs".into(),
                        content: String::new(),
                        truncated: false,
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
            },
        )
        .await;
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::ToolCall {
                    id: "call-1".into(),
                    name: String::new(),
                    status: ToolStatus::Ok,
                    detail: ToolCallDetail::Overview {
                        tool_kind: genehub_proto::ToolKind::Other,
                        overview: String::new(),
                        input: String::new(),
                        output: "fn main() {}".into(),
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
            },
        )
        .await;

        let items: Vec<_> = live.items.ordered().collect();
        assert_eq!(items.len(), 1);
        match items[0].as_ref() {
            TimelineItem::ToolCall { name, detail, .. } => {
                assert_eq!(name, "Read File");
                assert_eq!(
                    detail,
                    &ToolCallDetail::Read {
                        path: "src/main.rs".into(),
                        content: "fn main() {}".into(),
                        truncated: false,
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        };
    }

    #[tokio::test]
    async fn text_deltas_accumulate_onto_the_open_item() {
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: item("a", ""),
            },
        )
        .await;
        for delta in ["he", "llo"] {
            let _ = apply(
                &live,
                SessionEvent::ItemDelta {
                    turn_id: "t".into(),
                    item_id: "a".into(),
                    delta: ItemDelta::Text {
                        delta: delta.into(),
                    },
                },
            )
            .await;
        }
        let items: Vec<_> = live.items.ordered().collect();
        match items[0].as_ref() {
            TimelineItem::AssistantMessage {
                id,
                text,
                received_at_ms,
            } => {
                assert_eq!(id, "a");
                assert_eq!(text, "hello");
                assert!(received_at_ms.is_some());
            }
            other => panic!("unexpected {other:?}"),
        };
    }

    #[tokio::test]
    async fn a_delta_for_an_unknown_item_is_dropped_not_invented() {
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::ItemDelta {
                turn_id: "t".into(),
                item_id: "ghost".into(),
                delta: ItemDelta::Text { delta: "x".into() },
            },
        )
        .await;
        assert_eq!(live.items.read(ObjectRows::len), 0);
    }

    #[tokio::test]
    async fn tool_status_deltas_update_status_and_detail_in_place() {
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    status: ToolStatus::Pending,
                    detail: ToolCallDetail::Shell {
                        command: "ls".into(),
                        output: String::new(),
                        exit_code: None,
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
            },
        )
        .await;
        let _ = apply(
            &live,
            SessionEvent::ItemDelta {
                turn_id: "t".into(),
                item_id: "c".into(),
                delta: ItemDelta::ToolStatus {
                    status: ToolStatus::Running,
                    detail: None,
                    images: vec![],
                },
            },
        )
        .await;
        let settled = live.items.ordered().next().unwrap();
        match settled.as_ref() {
            TimelineItem::ToolCall { status, detail, .. } => {
                assert_eq!(*status, ToolStatus::Running);
                assert!(matches!(detail, ToolCallDetail::Shell { command, .. } if command == "ls"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn sequence_numbers_are_dense_and_start_at_one() {
        let (live, _store_dir) = live_session(meta());
        let (_, mut events) = live.events.subscribe();
        for index in 1..=3 {
            live.publish(SessionEvent::TurnStarted {
                turn_id: "t".into(),
                started_at_ms: 1,
            })
            .await;
            assert!(matches!(
                events.recv().await.unwrap().event,
                SessionEvent::TurnStarted { .. }
            ));
            assert_eq!(live.events.revision(), index);
        }
    }

    #[tokio::test]
    async fn pending_permissions_appear_in_the_snapshot_and_clear_on_answer() {
        let (live, _store_dir) = live_session(meta());
        let request = PermissionRequest {
            id: "p1".into(),
            kind: PermissionRequestKind::Permission,
            title: "Write file".into(),
            detail: None,
            tool_call_id: None,
            options: vec![],
            questions: None,
        };
        let _ = apply(
            &live,
            SessionEvent::PermissionRequested {
                request: request.clone(),
            },
        )
        .await;
        let waiting = live.snapshot_fields().await;
        assert_eq!(waiting.pending_permissions.len(), 1);
        assert_eq!(waiting.summary.status, SessionStatus::Waiting);
        assert_eq!(live.status().await, SessionStatus::Waiting);

        let _ = apply(
            &live,
            SessionEvent::PermissionResolved {
                request_id: "p1".into(),
                outcome: PermissionOutcome::Canceled,
            },
        )
        .await;
        let answered = live.snapshot_fields().await;
        assert!(answered.pending_permissions.is_empty());
        assert_eq!(answered.summary.status, SessionStatus::Idle);
        assert_eq!(live.status().await, SessionStatus::Idle);
    }

    /// Regression for the detached CLI: delivery is driven by the persisted
    /// decision, independent of whether the previous adapter turn had ended.
    #[tokio::test]
    async fn a_plan_approval_queues_one_continuation_without_a_waiter() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let live = sessions.live("s1").await.unwrap();
        live.begin_round(None, "t-original", "u-original")
            .await
            .unwrap();
        let request = interaction(PermissionRequestKind::PlanApproval);
        stop_agent_for_interaction(&live, &request).await.unwrap();
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = LiveFeed::new(4);
        *live.agent.lock().await = Some(Arc::new(RecordingSession {
            events,
            prompts: prompts.clone(),
        }));
        let outcome = PermissionOutcome::Selected {
            option_id: "yes".into(),
        };
        sessions
            .respond_permission("s1", &request.id, outcome.clone(), &ProviderMap::new())
            .await
            .unwrap();
        assert!(
            prompts.lock().unwrap().is_empty(),
            "Human acknowledgement is independent of provider execution"
        );
        assert!(sessions
            .store
            .load_meta("w1", "s1")
            .unwrap()
            .human_continuation
            .is_some());
        sessions
            .respond_permission("s1", &request.id, outcome, &ProviderMap::new())
            .await
            .unwrap();
        sessions
            .deliver_human_continuation(&live, &ProviderMap::new())
            .await;
        sessions
            .deliver_human_continuation(&live, &ProviderMap::new())
            .await;
        assert_eq!(prompts.lock().unwrap().len(), 1);
        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(
            round.record.adapter_turn_ids,
            vec!["t-original", "t-resumed"]
        );
        assert!(round.record.outcome.is_none());
    }

    #[tokio::test]
    async fn admitted_input_joins_the_decision_while_delivery_waits_for_execution() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();
        let live = sessions.live("s1").await.unwrap();
        let request = interaction(PermissionRequestKind::PlanApproval);
        stop_agent_for_interaction(&live, &request).await.unwrap();
        let providers = ProviderMap::new();
        sessions
            .respond_permission(
                "s1",
                &request.id,
                PermissionOutcome::Selected {
                    option_id: "yes".into(),
                },
                &providers,
            )
            .await
            .unwrap();

        let execution = live.execution.lock().await;
        let mut delivery = std::pin::pin!(sessions.deliver_human_continuation(&live, &providers));
        assert!(futures_util::poll!(delivery.as_mut()).is_pending());
        sessions
            .accept_input(
                "s1",
                "arrived-during-delivery".into(),
                "Continue with this input".into(),
                Vec::new(),
                None,
                "user",
                None,
            )
            .await
            .unwrap();
        drop(execution);
        delivery.await;

        assert!(!live.continuation_dispatched.load(Ordering::SeqCst));
        let meta = live.meta.lock().await;
        assert_eq!(meta.inbox.entries[0].state, "queued");
        assert!(!meta.human_continuation.as_ref().unwrap().grant_recorded);
    }

    #[tokio::test]
    async fn a_new_interaction_replaces_a_stale_one() {
        let (live, _store_dir) = live_session(meta());
        for id in ["p1", "p2"] {
            let _ = apply(
                &live,
                SessionEvent::PermissionRequested {
                    request: PermissionRequest {
                        id: id.into(),
                        kind: PermissionRequestKind::Permission,
                        title: "Approval".into(),
                        detail: None,
                        tool_call_id: None,
                        options: vec![],
                        questions: None,
                    },
                },
            )
            .await;
        }

        let _ = apply(
            &live,
            SessionEvent::PermissionResolved {
                request_id: "p1".into(),
                outcome: PermissionOutcome::Canceled,
            },
        )
        .await;

        let snapshot = live.snapshot_fields().await;
        assert_eq!(snapshot.pending_permissions.len(), 1);
        assert_eq!(snapshot.pending_permissions[0].id, "p2");
        assert_eq!(live.status().await, SessionStatus::Waiting);
    }

    fn interaction(kind: PermissionRequestKind) -> PermissionRequest {
        PermissionRequest {
            id: "p1".into(),
            kind,
            title: "Continue?".into(),
            detail: None,
            tool_call_id: None,
            options: vec![
                genehub_proto::PermissionOption {
                    id: "yes".into(),
                    label: "Yes".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                genehub_proto::PermissionOption {
                    id: "no".into(),
                    label: "No".into(),
                    kind: PermissionOptionKind::Reject,
                },
            ],
            questions: None,
        }
    }

    struct StoppingSession {
        events: LiveFeed,
        interrupted: Arc<std::sync::atomic::AtomicBool>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    struct RecordingSession {
        events: LiveFeed,
        prompts: Arc<std::sync::Mutex<Vec<PromptInput>>>,
    }

    #[async_trait::async_trait]
    impl AgentSession for StoppingSession {
        fn events(&self) -> LiveReader {
            self.events.subscribe().1
        }

        async fn send(&self, _input: PromptInput) -> Result<String> {
            anyhow::bail!("not used")
        }

        async fn interrupt(&self) -> Result<()> {
            self.interrupted
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: PermissionOutcome,
        ) -> Result<()> {
            anyhow::bail!("a stopped process is never answered in place")
        }

        fn persistence(&self) -> Option<crate::adapter::PersistHandle> {
            Some(crate::adapter::PersistHandle {
                agent_id: "fake".into(),
                value: serde_json::json!({ "sessionId": "native-1" }),
            })
        }
    }

    #[async_trait::async_trait]
    impl AgentSession for RecordingSession {
        fn events(&self) -> LiveReader {
            self.events.subscribe().1
        }

        async fn send(&self, input: PromptInput) -> Result<String> {
            self.prompts.lock().unwrap().push(input);
            Ok("t-resumed".into())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: PermissionOutcome,
        ) -> Result<()> {
            anyhow::bail!("CLI approval is resolved by its daemon waiter")
        }
    }

    struct SteeringSession {
        events: LiveFeed,
        takes: bool,
        steered: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl AgentSession for SteeringSession {
        fn events(&self) -> LiveReader {
            self.events.subscribe().1
        }

        async fn send(&self, _input: PromptInput) -> Result<String> {
            anyhow::bail!("not used")
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn steer(&self, text: &str, _attachments: &[Attachment]) -> Result<bool> {
            self.steered.lock().unwrap().push(text.to_string());
            Ok(self.takes)
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: PermissionOutcome,
        ) -> Result<()> {
            anyhow::bail!("not used")
        }
    }

    /// §5.3: what a person types during a run joins that run instead of
    /// stopping it, and belongs to its turn from that moment, so the turn's
    /// completion settles it. A refusal leaves it queued for its own turn.
    #[tokio::test]
    async fn input_typed_during_a_run_is_steered_into_it_or_left_queued() {
        for takes in [true, false] {
            let workspace = tempfile::tempdir().unwrap();
            let sessions = manager(workspace.path());
            let mut record = meta();
            record
                .inbox
                .entries
                .push(crate::session::store::InboxEntry {
                    message_id: "m_more".into(),
                    received_at_ms: 0,
                    digest: String::new(),
                    source: "user".into(),
                    task_run_id: None,
                    state: "queued".into(),
                    turn_id: None,
                });
            sessions.store.save_meta(&record).unwrap();
            let live = Arc::new(Live::new(record, sessions.store.clone()));
            live.items.append(
                "m_more".into(),
                Arc::new(TimelineItem::UserMessage {
                    origin: None,
                    id: "m_more".into(),
                    text: "also cover the docs".into(),
                    attachments: Vec::new(),
                }),
            );
            let mut execution = claim_test_execution(&live).await;
            execution.turn_id = Some("t_running".into());
            execution.phase = ExecutionPhase::Running;
            *live.execution.lock().await = Some(execution);
            let steered = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events = LiveFeed::new(4);
            *live.agent.lock().await = Some(Arc::new(SteeringSession {
                events,
                takes,
                steered: steered.clone(),
            }));

            assert_eq!(sessions.steer_inputs(&live).await.unwrap(), takes);

            let steered = steered.lock().unwrap().clone();
            assert_eq!(steered.len(), 1);
            assert!(steered[0].contains("also cover the docs"));
            assert!(steered[0].contains("\"messageId\":\"m_more\""));
            let entry = sessions.store.load_meta("w1", "s1").unwrap().inbox.entries[0].clone();
            let owned = live
                .execution
                .lock()
                .await
                .as_ref()
                .unwrap()
                .input_ids
                .clone();
            if takes {
                assert_eq!(entry.state, "sent");
                assert_eq!(entry.turn_id.as_deref(), Some("t_running"));
                assert_eq!(owned, ["m_more"]);
            } else {
                assert_eq!(entry.state, "queued");
                assert_eq!(entry.turn_id, None);
                assert!(owned.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn an_interaction_is_persisted_before_the_agent_process_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let live = Arc::new(Live::new(meta(), store.clone()));
        let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let events = LiveFeed::new(1);
        *live.agent.lock().await = Some(Arc::new(StoppingSession {
            events,
            interrupted: interrupted.clone(),
            closed: closed.clone(),
        }));
        let request = interaction(PermissionRequestKind::Permission);

        stop_agent_for_interaction(&live, &request).await.unwrap();

        assert!(live.agent.lock().await.is_none());
        assert!(interrupted.load(std::sync::atomic::Ordering::SeqCst));
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        let restored = store.load_meta("w1", "s1").unwrap();
        assert_eq!(restored.pending_permission.unwrap().id, "p1");
        assert_eq!(
            restored.persist.unwrap().value["sessionId"],
            serde_json::json!("native-1")
        );
    }

    #[test]
    fn permission_grants_resume_elevated_but_rejections_do_not_resume() {
        let request = interaction(PermissionRequestKind::Permission);
        let grant = continuation_for(
            &request,
            &PermissionOutcome::Selected {
                option_id: "yes".into(),
            },
        )
        .unwrap()
        .expect("an allow option resumes");
        assert!(grant.elevated);
        assert!(grant.prompt.contains("Yes"));
        assert!(continuation_for(
            &request,
            &PermissionOutcome::Selected {
                option_id: "no".into(),
            },
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn answers_resume_without_changing_the_permission_mode() {
        let request = interaction(PermissionRequestKind::Question);
        let continuation = continuation_for(
            &request,
            &PermissionOutcome::Selected {
                option_id: "no".into(),
            },
        )
        .unwrap()
        .expect("a question answer resumes");
        assert!(!continuation.elevated);
        assert!(continuation.prompt.contains("No"));
    }

    #[test]
    fn structured_answers_all_survive_the_stop_and_resume_boundary() {
        let mut request = interaction(PermissionRequestKind::Question);
        request.questions = Some(vec![
            genehub_proto::InteractionQuestion {
                id: "environment".into(),
                prompt: "Where should this ship?".into(),
                allow_multiple: false,
                allow_freeform: false,
                options: vec![genehub_proto::InteractionOption {
                    id: "beta".into(),
                    label: "Beta".into(),
                }],
            },
            genehub_proto::InteractionQuestion {
                id: "note".into(),
                prompt: "Anything else?".into(),
                allow_multiple: false,
                allow_freeform: true,
                options: vec![],
            },
        ]);
        let continuation = continuation_for(
            &request,
            &PermissionOutcome::Answered {
                answers: vec![
                    genehub_proto::InteractionAnswer {
                        question_id: "environment".into(),
                        selected_option_ids: vec!["beta".into()],
                        freeform_text: None,
                    },
                    genehub_proto::InteractionAnswer {
                        question_id: "note".into(),
                        selected_option_ids: vec![],
                        freeform_text: Some("Keep the rollback switch".into()),
                    },
                ],
            },
        )
        .unwrap()
        .expect("complete answers resume");
        assert!(!continuation.elevated);
        assert!(continuation.prompt.contains("Where should this ship?"));
        assert!(continuation.prompt.contains("  selected: Beta"));
        assert!(continuation.prompt.contains("Keep the rollback switch"));
    }

    #[test]
    fn structured_answers_are_validated_at_the_daemon_boundary() {
        let mut request = interaction(PermissionRequestKind::Question);
        request.questions = Some(vec![genehub_proto::InteractionQuestion {
            id: "environment".into(),
            prompt: "Where should this ship?".into(),
            allow_multiple: false,
            allow_freeform: false,
            options: vec![
                genehub_proto::InteractionOption {
                    id: "beta".into(),
                    label: "Beta".into(),
                },
                genehub_proto::InteractionOption {
                    id: "official".into(),
                    label: "Official".into(),
                },
            ],
        }]);
        let outcome = |selected_option_ids, freeform_text| PermissionOutcome::Answered {
            answers: vec![genehub_proto::InteractionAnswer {
                question_id: "environment".into(),
                selected_option_ids,
                freeform_text,
            }],
        };

        assert!(continuation_for(
            &request,
            &outcome(vec!["beta".into(), "official".into()], None),
        )
        .err()
        .expect("multiple choices must be rejected")
        .to_string()
        .contains("only one option"));
        assert!(
            continuation_for(&request, &outcome(vec![], Some("somewhere else".into())),)
                .err()
                .expect("free-form input must be rejected")
                .to_string()
                .contains("does not accept a free-form answer")
        );
    }

    #[test]
    fn a_plan_rejection_resumes_only_to_confirm_zero_mutation() {
        let request = interaction(PermissionRequestKind::PlanApproval);
        let rejected = continuation_for(
            &request,
            &PermissionOutcome::Selected {
                option_id: "no".into(),
            },
        )
        .unwrap()
        .expect("a plan rejection resumes for a zero-change acknowledgement");
        assert!(!rejected.elevated);
        assert!(rejected.prompt.contains("Do not apply"));
        let approved = continuation_for(
            &request,
            &PermissionOutcome::Selected {
                option_id: "yes".into(),
            },
        )
        .unwrap()
        .expect("approval resumes");
        assert!(!approved.elevated);
        assert!(approved.prompt.contains("Continue?"));
    }

    #[test]
    fn an_expired_plan_approval_resumes_only_to_request_a_fresh_plan() {
        let request = interaction(PermissionRequestKind::PlanApproval);
        let expired = PermissionOutcome::TimedOut {
            applied_default: REFRESH_EXPIRED_PLAN.into(),
        };
        let continuation = continuation_for(&request, &expired)
            .unwrap()
            .expect("an expired card resumes the plan to prepare a replacement");

        assert!(!continuation.elevated);
        assert!(continuation
            .prompt
            .contains("Do not apply the expired plan"));
        assert!(continuation.prompt.contains("fresh plan"));
        assert!(is_expired_plan_refresh(&expired));
        assert!(is_plan_approval_selection(
            &request,
            &PermissionOutcome::Selected {
                option_id: "yes".into(),
            },
        ));
    }

    #[tokio::test]
    async fn mode_changes_cannot_bypass_a_waiting_interaction() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _, _) = wired(dir.path()).await;
        let live = sessions.live("s1").await.unwrap();
        live.execution_facts
            .lock()
            .await
            .pending
            .push(interaction(PermissionRequestKind::Question));

        let error = sessions
            .configure_runtime(
                "s1",
                SessionRuntimeChange::Mode {
                    mode_id: "agent".into(),
                },
                &ProviderMap::new(),
            )
            .await
            .expect_err("the question must be resolved first");
        assert!(error.to_string().contains("pending Agent interaction"));
    }

    #[tokio::test]
    async fn a_persisted_interaction_rehydrates_as_waiting_without_an_agent() {
        let mut stored = meta();
        stored.pending_permission = Some(interaction(PermissionRequestKind::Permission));
        let (live, _store_dir) = live_session(stored);
        let live = &*live;
        let snapshot = live.snapshot_fields().await;
        assert_eq!(snapshot.summary.status, SessionStatus::Waiting);
        assert_eq!(snapshot.pending_permissions.len(), 1);
        assert!(live.agent.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_failed_turn_stays_visible_as_failed_but_remains_retryable() {
        let (live, _store_dir) = live_session(meta());
        let _ = apply(
            &live,
            SessionEvent::TurnFailed {
                turn_id: "t".into(),
                error: TurnError {
                    code: TurnErrorCode::RateLimited,
                    message: "slow down".into(),
                },
            },
        )
        .await;
        assert_eq!(live.status().await, SessionStatus::Failed);
    }

    #[tokio::test]
    async fn only_settled_non_prompt_items_are_written_at_the_end_of_a_turn() {
        let (live, _store_dir) = live_session(meta());
        let store = &live.store;
        let mut initial = live.meta.lock().await;
        initial.open_turn = Some(OpenTurnMarker {
            turn_id: "t".into(),
            agent_id: initial.agent_id.clone(),
            model_id: None,
            started_at_ms: 1,
            first_event_at_ms: Some(2),
        });
        live.checkpoint_meta(&mut initial).unwrap();
        drop(initial);
        flush_turn(&live, false).await.unwrap();
        assert!(store.load_meta("w1", "s1").unwrap().open_turn.is_some());

        for event in [
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::UserMessage {
                    origin: None,
                    id: "u".into(),
                    text: "hi".into(),
                    attachments: vec![],
                },
            },
            SessionEvent::Item {
                turn_id: "t".into(),
                item: item("a", "answer"),
            },
        ] {
            let _ = apply(&live, event).await;
        }
        let path = store.session_dir("w1", "s1").unwrap();
        crate::config::fail_next_private_save(&path.join("meta.json"));
        assert!(flush_turn(&live, true).await.is_err());
        assert!(store.load_meta("w1", "s1").unwrap().open_turn.is_some());
        assert!(store
            .load_open_turn("w1", "s1")
            .unwrap()
            .iter()
            .any(|row| row.id() == "a"));
        assert!(
            live.turn_items.lock().await.is_empty(),
            "durable chat was already appended"
        );
        let before_retry = std::fs::read(path.join("chat.jsonl")).unwrap();
        crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(
            &path.join("meta.json"),
            crate::config::tests::file_replace_test_hooks::Step::Replaced,
        );
        flush_turn(&live, true).await.unwrap();
        assert!(store.load_meta("w1", "s1").unwrap().open_turn.is_none());
        assert!(store.load_open_turn("w1", "s1").unwrap().is_empty());
        assert_eq!(
            std::fs::read(path.join("chat.jsonl")).unwrap(),
            before_retry
        );

        let written = store.load_chat("w1", "s1").unwrap().items;
        assert_eq!(written.len(), 1, "the prompt was persisted on arrival");
        assert_eq!(written[0].id(), "a");
    }

    #[tokio::test]
    async fn a_failed_terminal_trunk_is_not_reported_as_saved() {
        let mut initial = meta();
        initial.inbox.entries.push(store::InboxEntry {
            message_id: "accepted".into(),
            digest: "durable".into(),
            source: "user".into(),
            received_at_ms: 0,
            task_run_id: None,
            state: "sent".into(),
            turn_id: Some("terminal".into()),
        });
        let (live, _root) = live_session(initial.clone());
        let store = &live.store;
        store.save_meta(&initial).unwrap();
        let first = claim_test_execution(&live).await.id;
        live.begin_round(None, "terminal", "u0").await.unwrap();
        for item in [
            tool_call("closed-tool", "test"),
            item("closed-answer", "answer"),
        ] {
            let _ = apply(
                &live,
                SessionEvent::Item {
                    item,
                    turn_id: "terminal".into(),
                },
            )
            .await;
        }
        let path = store
            .session_dir("w1", "s1")
            .unwrap()
            .join("rounds/r-000/t-0000.jsonl");
        crate::config::fail_next_private_save(&path);
        {
            let mut owner = live.execution.lock().await;
            owner.as_mut().unwrap().input_ids.push("accepted".into());
            let result = live
                .finish_execution(
                    &mut owner,
                    SessionEvent::TurnCompleted {
                        turn_id: "terminal".into(),
                        usage: Usage::default(),
                        fork_checkpoint: None,
                    },
                    false,
                )
                .await;
            assert!(
                result.is_err(),
                "a failed durable trunk must not confirm the terminal round"
            );
            assert_eq!(owner.as_ref().unwrap().id, first);
        }
        assert!(live.items.get("closed-tool").is_some());
        assert!(store.load_trunk_index("w1", "s1", 0).unwrap().is_empty());
        assert_eq!(
            store
                .load_chat("w1", "s1")
                .unwrap()
                .rounds
                .last()
                .unwrap()
                .outcome,
            None
        );
        assert_eq!(
            store.load_meta("w1", "s1").unwrap().inbox.entries[0].state,
            "sent"
        );

        let next = claim_test_execution(&live).await;
        assert_ne!(next.id, first);
        assert_eq!(
            store.load_meta("w1", "s1").unwrap().inbox.entries[0].state,
            "handled"
        );
        let stored = store.load_chat("w1", "s1").unwrap();
        let round = stored.rounds.last().unwrap();
        assert_eq!(round.outcome, Some(RoundOutcome::Completed));
        assert_eq!(round.trunk_count, 1);
        assert_eq!(
            stored
                .items
                .iter()
                .filter(|item| item.id() == "closed-answer")
                .count(),
            1
        );
        let summaries = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(summaries.len(), 1);
        let trunk = store.load_trunk("w1", "s1", 0, &summaries[0]).unwrap();
        assert!(trunk
            .batches
            .iter()
            .flat_map(|batch| &batch.blobs)
            .any(|blob| blob.item_id == "closed-tool"));
    }

    #[tokio::test]
    async fn a_failed_compaction_boundary_keeps_both_trunks_for_terminal_retry() {
        let (live, _root) = live_session(meta());
        let store = &live.store;
        store.save_meta(&meta()).unwrap();
        live.begin_round(None, "t", "u0").await.unwrap();
        let path = store
            .session_dir("w1", "s1")
            .unwrap()
            .join("rounds/r-000/t-0000.jsonl");
        crate::config::fail_next_private_save(&path);
        for item in [
            tool_call("before", "test"),
            TimelineItem::Compaction {
                id: "split".into(),
                reason: "window".into(),
                received_at_ms: None,
            },
        ] {
            let _ = apply(
                &live,
                SessionEvent::Item {
                    item,
                    turn_id: "t".into(),
                },
            )
            .await;
        }
        assert!(store.load_trunk_index("w1", "s1", 0).unwrap().is_empty());
        let _ = apply(
            &live,
            SessionEvent::Item {
                item: tool_call("after", "test"),
                turn_id: "t".into(),
            },
        )
        .await;
        let round = live
            .settle_round(Settling::Turn("t"), RoundOutcome::Completed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(round.trunk_count, 2);
        let summaries = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|trunk| trunk.index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        for (summary, expected) in summaries.iter().zip(["before", "after"]) {
            let trunk = store.load_trunk("w1", "s1", 0, summary).unwrap();
            let ids: Vec<_> = trunk
                .batches
                .iter()
                .flat_map(|batch| &batch.blobs)
                .map(|blob| blob.item_id.as_str())
                .collect();
            assert_eq!(ids, [expected]);
        }
    }

    #[tokio::test]
    async fn an_open_trunk_failure_preserves_the_turn_until_the_save_retries() {
        let (live, _root) = live_session(meta());
        let store = &live.store;
        store.save_meta(&meta()).unwrap();
        live.begin_round(None, "t", "u0").await.unwrap();
        for item in [tool_call("call", "test"), item("a", "answer")] {
            let _ = apply(
                &live,
                SessionEvent::Item {
                    item,
                    turn_id: "t".into(),
                },
            )
            .await;
        }
        let path = store
            .session_dir("w1", "s1")
            .unwrap()
            .join("rounds/r-000/t-0000.jsonl");
        crate::config::fail_next_private_save(&path);
        assert!(flush_turn(&live, true).await.is_err());
        assert!(!live.turn_items.lock().await.is_empty());
        assert!(store.load_chat("w1", "s1").unwrap().items.is_empty());
        assert!(store.load_trunk_index("w1", "s1", 0).unwrap().is_empty());

        flush_turn(&live, true).await.unwrap();
        assert!(live.turn_items.lock().await.is_empty());
        assert_eq!(store.load_chat("w1", "s1").unwrap().items[0].id(), "a");
        let summaries = store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(summaries.len(), 1);
        let durable = store.load_trunk("w1", "s1", 0, &summaries[0]).unwrap();
        assert!(durable
            .batches
            .iter()
            .flat_map(|batch| &batch.blobs)
            .any(|blob| blob.item_id == "call"));
    }

    #[tokio::test]
    async fn legacy_trunk_metadata_upgrade_does_not_hold_the_history_commit_lock() {
        use crate::config::tests::file_replace_test_hooks::{pause_next_file_replace_at, Step};

        let (live, _dir) = live_session(meta());
        live.store.save_meta(&meta()).unwrap();
        live.begin_round(None, "t", "u0").await.unwrap();
        let _ = apply(
            &live,
            SessionEvent::Item {
                item: tool_call("call", "test"),
                turn_id: "t".into(),
            },
        )
        .await;
        let path = live
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("meta.json");
        let mut previous: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        previous["format"] = serde_json::json!(SESSION_FORMAT - 1);
        std::fs::write(&path, serde_json::to_vec(&previous).unwrap()).unwrap();

        let reached = Arc::new(std::sync::Barrier::new(2));
        let proceed = Arc::new(std::sync::Barrier::new(2));
        pause_next_file_replace_at(&path, Step::BeforeReplace, reached.clone(), proceed.clone());
        let writer = {
            let live = live.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(live.write_current_trunk(None))
            })
        };
        reached.wait();
        let (done, admitted) = std::sync::mpsc::channel();
        let contender = {
            let source = live.projection.clone();
            std::thread::spawn(move || {
                let committed = source
                    .commit_if_current(source.revision(), || Ok(()), |_| {})
                    .unwrap();
                let _ = done.send(committed);
            })
        };
        let concurrent = admitted.recv_timeout(Duration::from_secs(2));
        proceed.wait();
        contender.join().unwrap();
        assert_eq!(writer.join().unwrap().unwrap(), 1);
        assert!(
            concurrent.unwrap().is_some(),
            "metadata upgrade held the history commit lock"
        );
        let rows = live.store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rows.len(), 1);
        let confirmed = live.store.load_trunk("w1", "s1", 0, &rows[0]).unwrap();
        assert_eq!(confirmed.summary, rows[0]);
    }

    #[tokio::test]
    async fn reopening_after_an_open_trunk_failure_sees_an_unsettled_round() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let (live, root) = live_session(meta());
        live.store.save_meta(&meta()).unwrap();
        live.begin_round(None, "t", "u0").await.unwrap();
        for item in [tool_call("call", "test"), item("answer", "hello")] {
            let work = store::is_work_item(&item);
            let _ = apply(
                &live,
                SessionEvent::Item {
                    item,
                    turn_id: "t".into(),
                },
            )
            .await;
            if work {
                assert_eq!(
                    live.open_turn_written_ms.load(Ordering::SeqCst),
                    0,
                    "trunk-only activity must not delay the first narrative checkpoint"
                );
            }
        }
        // The live stream normally checkpoints at most once a second. Force
        // that existing checkpoint path here so this test covers a restart
        // after the open-turn copy has become durable, independent of test
        // execution speed.
        live.open_turn_written_ms.store(0, Ordering::SeqCst);
        live.open_turn_dirty.store(true, Ordering::SeqCst);
        let checkpoint = live
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("open-turn.jsonl");
        fail_next_file_replace_at(&checkpoint, Step::Replaced);
        live.persist_open_turn_if_due().await;
        assert!(!live.open_turn_dirty.load(Ordering::SeqCst));
        assert_eq!(
            live.store
                .load_open_turn("w1", "s1")
                .unwrap()
                .iter()
                .map(TimelineItem::id)
                .collect::<Vec<_>>(),
            ["answer"]
        );
        let trunk_path = live
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("rounds/r-000/t-0000.jsonl");
        crate::config::fail_next_private_save(&trunk_path);
        assert!(flush_turn(&live, false).await.is_err());
        drop(live);

        let reopened = test_store(root.path());
        let durable = reopened.load_chat("w1", "s1").unwrap();
        assert!(
            durable.items.is_empty(),
            "narrative must not pass a failed trunk commit"
        );
        assert_eq!(durable.rounds.len(), 1);
        assert!(
            durable.rounds[0].outcome.is_none(),
            "the durable round remains retryable"
        );
        assert!(reopened.load_trunk_index("w1", "s1", 0).unwrap().is_empty());
        let interrupted = reopened.load_open_turn("w1", "s1").unwrap();
        assert_eq!(
            interrupted.iter().map(TimelineItem::id).collect::<Vec<_>>(),
            ["answer"],
            "the unconfirmed turn remains recoverable after Store reopen"
        );

        let sessions = manager(root.path());
        let mut recovered = sessions.store.load_chat("w1", "s1").unwrap();
        assert!(sessions
            .recover_interrupted_turn(&meta(), &mut recovered)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            sessions
                .store
                .load_chat("w1", "s1")
                .unwrap()
                .items
                .iter()
                .map(TimelineItem::id)
                .collect::<Vec<_>>(),
            ["answer"]
        );
        assert!(sessions
            .store
            .load_open_turn("w1", "s1")
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn confirmed_round_trunk_and_narrative_survive_an_append_error_after_sync() {
        let (live, root) = live_session(meta());
        live.store.save_meta(&meta()).unwrap();
        live.begin_round(None, "t", "u0").await.unwrap();
        for item in [tool_call("call", "test"), item("answer", "hello")] {
            let _ = apply(
                &live,
                SessionEvent::Item {
                    item,
                    turn_id: "t".into(),
                },
            )
            .await;
        }
        let round = live
            .settle_round(Settling::Turn("t"), RoundOutcome::Completed)
            .await
            .unwrap()
            .unwrap();
        live.record_round(round).await.unwrap();
        let chat_path = live
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("chat.jsonl");
        Store::fail_next_chat_append_after_sync(&chat_path);

        flush_turn(&live, true).await.unwrap();
        drop(live);

        let reopened = test_store(root.path());
        let durable = reopened.load_chat("w1", "s1").unwrap();
        assert_eq!(
            durable
                .items
                .iter()
                .map(TimelineItem::id)
                .collect::<Vec<_>>(),
            ["answer"]
        );
        assert_eq!(durable.rounds.len(), 1);
        assert_eq!(durable.rounds[0].outcome, Some(RoundOutcome::Completed));
        assert_eq!(durable.rounds[0].trunk_count, 1);
        let summaries = reopened.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(summaries.len(), 1);
        let trunk = reopened.load_trunk("w1", "s1", 0, &summaries[0]).unwrap();
        assert!(trunk
            .batches
            .iter()
            .flat_map(|batch| &batch.blobs)
            .any(|blob| blob.item_id == "call"));
    }

    #[tokio::test]
    async fn live_read_does_not_replay_settled_events() {
        let (live, _store_dir) = live_session(meta());
        live.publish(SessionEvent::TurnStarted {
            turn_id: "previous".into(),
            started_at_ms: 1,
        })
        .await;

        let (base, mut events) = live.events.subscribe();
        assert_eq!(base, 1);
        assert!(events.try_recv().is_none());
        live.publish(SessionEvent::TurnStarted {
            turn_id: "current".into(),
            started_at_ms: 2,
        })
        .await;
        assert!(
            matches!(&events.recv().await.unwrap().event, SessionEvent::TurnStarted { turn_id, .. } if turn_id == "current")
        );
        assert_eq!(live.events.revision(), 2);
        let revision = live.projection.revision();
        let catalog_revision = live.store.summary_source.revision();
        live.apply_update(SessionEvent::ModelChanged {
            model_id: "selected".into(),
        })
        .await;
        assert_eq!(live.projection.revision(), revision + 1);
        assert_eq!(live.store.summary_source.revision(), catalog_revision + 1);
        let meta = live.store.load_meta("w1", "s1").unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("selected"));

        live.publish(SessionEvent::ModelChanged {
            model_id: "unconfirmed".into(),
        })
        .await;
        assert_eq!(live.projection.revision(), revision + 1);
        assert_eq!(live.store.summary_source.revision(), catalog_revision + 1);
        assert_eq!(live.events.revision(), 2);
        assert!(events.try_recv().is_none());
    }

    #[tokio::test]
    async fn usage_rides_along_on_turn_completion() {
        let (live, _store_dir) = live_session(meta());
        let (_, mut events) = live.events.subscribe();
        live.publish(SessionEvent::TurnCompleted {
            turn_id: "t".into(),
            usage: Usage {
                input_tokens: 10,
                ..Usage::default()
            },
            fork_checkpoint: None,
        })
        .await;
        match &events.recv().await.unwrap().event {
            SessionEvent::TurnCompleted { usage, .. } => assert_eq!(usage.input_tokens, 10),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Runs the pump against a scripted agent and collects everything the
    /// clients would see until the turn ends, plus what landed on disk.
    async fn pumped(
        script: Vec<SessionEvent>,
    ) -> (
        Vec<SessionEvent>,
        Vec<TimelineItem>,
        tokio::task::JoinHandle<()>,
        LiveFeed,
        Store,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let live = Arc::new(Live::new(meta(), store.clone()));
        // Work only reaches disk through a round's trunk files, and in
        // production `session.send` always opens one before the agent runs.
        live.begin_round(None, "t", "u0").await.unwrap();
        let mut execution = claim_test_execution(&live).await;
        execution.turn_id = Some("t".into());
        execution.phase = ExecutionPhase::Running;
        execution.ready.send_replace(true);
        *live.execution.lock().await = Some(execution);
        let agent_events = LiveFeed::new(64);
        let (_, mut seen) = live.events.subscribe();
        let pump = tokio::spawn(pump_events(
            live.clone(),
            agent_events.subscribe().1,
            crate::processes::Processes::new(),
            Arc::new(Diagnostics::new()),
        ));
        for event in script {
            agent_events.send(event).expect("the pump is listening");
        }
        let mut wire = Vec::new();
        loop {
            let event = seen
                .recv()
                .await
                .expect("the pump is running")
                .event
                .clone();
            let ended = matches!(event, SessionEvent::TurnCompleted { .. });
            wire.push(event);
            if ended {
                break;
            }
        }
        // The flush rides on the settle event, which was just observed — but
        // only observed on its way out, so give the pump its turn.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let on_disk = store.load_chat("w1", "s1").unwrap().items;
        (wire, on_disk, pump, agent_events, store, dir)
    }

    /// Every work row of a round, in order, as stored. The round layer is the
    /// only way to work back to a tool call or a thinking block now: the
    /// narrative log does not carry them.
    fn stored_blobs(store: &Store, ord: u32) -> Vec<genehub_proto::BlobOverview> {
        store
            .load_trunk_index("w1", "s1", ord)
            .unwrap()
            .iter()
            .flat_map(|summary| store.load_trunk("w1", "s1", ord, summary).unwrap().batches)
            .flat_map(|batch| batch.blobs)
            .collect()
    }

    /// A thinking block streams one delta per token; what reaches the wire is
    /// its first sentence, republished only while that sentence is still
    /// growing. Forty tokens must not be forty messages.
    #[tokio::test]
    async fn thinking_reaches_the_wire_as_one_sentence_not_one_message_per_token() {
        let mut script = vec![
            SessionEvent::TurnStarted {
                turn_id: "t".into(),
                started_at_ms: 1,
            },
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::Reasoning {
                    id: "r".into(),
                    text: String::new(),
                    received_at_ms: None,
                },
            },
        ];
        for _ in 0..40 {
            script.push(SessionEvent::ItemDelta {
                turn_id: "t".into(),
                item_id: "r".into(),
                delta: ItemDelta::Text {
                    delta: "abc ".into(),
                },
            });
        }
        script.push(SessionEvent::TurnCompleted {
            turn_id: "t".into(),
            usage: Usage::default(),
            fork_checkpoint: None,
        });

        let (wire, on_disk, pump, agent_events, store, _dir) = pumped(script).await;
        drop(agent_events);
        pump.await.unwrap();

        let reasoning_updates = wire
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    SessionEvent::Item {
                        item: TimelineItem::Reasoning { .. },
                        ..
                    }
                )
            })
            .count();
        assert!(
            reasoning_updates <= 8,
            "forty tokens became {reasoning_updates} messages"
        );
        assert!(
            !wire.iter().any(|event| matches!(
                event,
                SessionEvent::ItemDelta { item_id, .. } if item_id == "r"
            )),
            "a thinking delta leaked onto the wire"
        );
        for event in &wire {
            if let SessionEvent::Item {
                item: TimelineItem::Reasoning { text, .. },
                ..
            } = event
            {
                assert!(
                    text.chars().count() <= overview::REASONING_CHARS,
                    "more than the overview reached the wire: {text:?}"
                );
            }
        }
        assert!(
            on_disk.iter().all(|item| item.id() != "r"),
            "thinking belongs to the round layer, not to the session narrative"
        );
        let persisted = stored_blobs(&store, 0)
            .into_iter()
            .find(|blob| blob.item_id == "r")
            .expect("the thinking block is stored as a work row");
        assert_eq!(persisted.kind, genehub_proto::BlobKind::Reasoning);
        assert_eq!(
            persisted.overview.chars().count(),
            overview::TRUNK_REASONING_CHARS
        );
    }

    /// A shell command's output is the heaviest ordinary payload there is.
    /// The card keeps only three short strings; the wall of text goes no
    /// further than the agent.
    #[tokio::test]
    async fn a_tool_calls_payload_stays_behind_the_access_layer() {
        let output = "a line of build output\n".repeat(500);
        let (wire, on_disk, pump, agent_events, store, _dir) = pumped(vec![
            SessionEvent::TurnStarted {
                turn_id: "t".into(),
                started_at_ms: 1,
            },
            SessionEvent::Item {
                turn_id: "t".into(),
                item: TimelineItem::ToolCall {
                    id: "c".into(),
                    name: "Shell".into(),
                    status: ToolStatus::Ok,
                    detail: ToolCallDetail::Shell {
                        command: "cargo build --workspace".into(),
                        output,
                        exit_code: Some(0),
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
            },
            SessionEvent::TurnCompleted {
                turn_id: "t".into(),
                usage: Usage {
                    input_tokens: 120,
                    output_tokens: 34,
                    cache_read_tokens: 80,
                    ..Usage::default()
                },
                fork_checkpoint: Some("agent-turn-7".into()),
            },
        ])
        .await;
        drop(agent_events);
        pump.await.unwrap();

        for event in &wire {
            if let SessionEvent::Item {
                item: TimelineItem::ToolCall { detail, .. },
                ..
            } = event
            {
                match detail {
                    ToolCallDetail::Overview {
                        overview,
                        input,
                        output,
                        ..
                    } => {
                        assert_eq!(overview, "cargo build --workspace");
                        assert_eq!(input, "cargo build --workspace");
                        assert_eq!(output.lines().count(), 5);
                        assert_eq!(output.lines().next(), Some("a line of build output"));
                        assert_eq!(output.lines().last(), Some("a line of build output"));
                        assert!(overview.chars().count() <= overview::SUMMARY_CHARS);
                        assert!(input.chars().count() <= overview::TOOL_LINE_CHARS);
                        assert!(output
                            .lines()
                            .all(|line| line.chars().count() <= overview::TOOL_LINE_CHARS));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        let stats = on_disk
            .iter()
            .find_map(|item| match item {
                TimelineItem::TurnSummary { stats, .. } => Some(stats),
                _ => None,
            })
            .expect("the completed turn keeps its statistics");
        assert_eq!(stats.usage.input_tokens, 120);
        assert_eq!(stats.usage.output_tokens, 34);
        assert_eq!(stats.usage.cache_read_tokens, 80);
        assert_eq!(stats.tool_calls, 1);
        assert_eq!(stats.fork_checkpoint.as_deref(), Some("agent-turn-7"));
        let size = serde_json::to_string(&on_disk).unwrap().len();
        assert!(size < 1_000, "the log kept the payload ({size} bytes)");
        // The work row itself is the index: it carries the locator, and no
        // separate blob index is consulted to get from item to payload.
        let blob_ref = stored_blobs(&store, 0)
            .into_iter()
            .find(|blob| blob.item_id == "c")
            .and_then(|blob| blob.blob)
            .expect("the compact row points at source-preserved content");
        let blob = store
            .get_blob("w1", "s1", &blob_ref)
            .unwrap()
            .expect("the content-addressed blob is retrievable");
        assert!(
            blob.value.to_string().len() > 10_000,
            "the source output was not replaced by its overview"
        );
    }

    // -- ActiveRound: round vs. turn (docs/agent-analysis-substrate-proposal.md §3.2) --
    //
    // The pure decision logic (`begin_round`, `continue_round`, `settle_round`)
    // is tested directly against a bare `Live`, the same way `apply` is above.
    // A handful of tests then drive the whole thing through `SessionManager`
    // with a scriptable fake in place of a real adapter — the registry only
    // ever gets asked for a real process when `live.agent` is empty, so a
    // fake dropped in ahead of time keeps `send` and `respond_permission`
    // running their real logic without spawning anything.

    #[tokio::test]
    async fn a_round_opens_on_the_first_adapter_turn() {
        let (live, _store_dir) = live_session(meta());
        let superseded = live.begin_round(None, "t0", "u0").await.unwrap();
        assert!(superseded.is_none(), "nothing was open to cut short");

        let round = live
            .active_round
            .lock()
            .await
            .clone()
            .expect("a round was opened");
        assert_eq!(round.record.adapter_turn_ids, vec!["t0".to_string()]);
        assert!(round.record.outcome.is_none());
    }

    #[tokio::test]
    async fn a_send_without_continues_round_supersedes_the_dangling_round_it_replaces() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        let first_round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .unwrap()
            .record
            .round_id
            .clone();

        let superseded = live
            .begin_round(None, "t1", "u1")
            .await
            .unwrap()
            .expect("the dangling round was cut short");
        assert_eq!(superseded.round_id, first_round_id);
        assert_eq!(superseded.outcome, Some(RoundOutcome::Superseded));
        assert_eq!(superseded.adapter_turn_ids, vec!["t0".to_string()]);
        assert_eq!(
            superseded.user_item_id.as_deref(),
            Some("u0"),
            "the superseded round keeps the message that opened it"
        );

        let current = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_ne!(
            current.record.round_id, first_round_id,
            "a fresh round must replace the superseded one"
        );
        assert_eq!(current.record.adapter_turn_ids, vec!["t1".to_string()]);
    }

    #[tokio::test]
    async fn a_send_with_a_matching_continues_round_folds_into_the_same_round() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        let round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .unwrap()
            .record
            .round_id
            .clone();

        let superseded = live.begin_round(Some(&round_id), "t1", "u1").await.unwrap();
        assert!(
            superseded.is_none(),
            "a matching continuesRound must not cut the round short"
        );

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(
            round.record.round_id, round_id,
            "the round id must not change"
        );
        assert_eq!(
            round.record.adapter_turn_ids,
            vec!["t0".to_string(), "t1".to_string()],
            "the new adapter turn must fold into the same round"
        );
        assert_eq!(
            round.record.user_item_id.as_deref(),
            Some("u0"),
            "the round is still the one the first message opened"
        );
        assert!(
            live.open_trunk.lock().await.items.is_empty(),
            "a user message is narrative, not work: it never enters a trunk"
        );
    }

    #[tokio::test]
    async fn a_continues_round_naming_an_unknown_round_starts_a_fresh_one() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        let real_round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .unwrap()
            .record
            .round_id
            .clone();

        let superseded = live
            .begin_round(Some("r_does_not_exist"), "t1", "u1")
            .await
            .unwrap()
            .expect("the real dangling round is still cut short");
        assert_eq!(superseded.round_id, real_round_id);
        assert_eq!(superseded.user_item_id.as_deref(), Some("u0"));

        let current = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_ne!(
            current.record.round_id, real_round_id,
            "an unrecognized continuesRound must not be trusted"
        );
        assert_eq!(current.record.adapter_turn_ids, vec!["t1".to_string()]);
    }

    #[tokio::test]
    async fn a_settled_round_is_replaced_quietly_not_marked_superseded_again() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        let round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .unwrap()
            .record
            .round_id
            .clone();
        assert!(live
            .settle_round(Settling::Kernel, RoundOutcome::Completed)
            .await
            .unwrap()
            .is_some());

        // A stale continuesRound for a round that already finished on its own
        // must not reopen it, and must not be reported as "cut short" —
        // nothing was taken from it, it had already ended.
        let superseded = live.begin_round(Some(&round_id), "t1", "u1").await.unwrap();
        assert!(superseded.is_none());

        let current = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_ne!(current.record.round_id, round_id);
        assert!(current.record.outcome.is_none());
    }

    #[test]
    fn concurrent_publishers_preserve_live_update_order() {
        // Debug builds of `publish` use more stack than a Windows tokio
        // worker (2 MiB, with a smaller usable region) can hold. macOS and
        // Linux workers finish the same test. Give this runtime the 8 MiB
        // the other platforms effectively have.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let (live, _store_dir) = live_session(meta());

            let (_, mut events) = live.events.subscribe();
            let mut publishers = Vec::new();
            for n in 0..256 {
                let live = live.clone();
                publishers.push(tokio::spawn(async move {
                    live.publish(SessionEvent::TurnProgress {
                        turn_id: format!("t{n}"),
                        usage: Usage::default(),
                    })
                    .await;
                }));
            }
            for publisher in publishers {
                publisher.await.expect("a publisher panicked");
            }

            let updates: HashSet<_> = (0..256)
                .map(
                    |_| match &events.try_recv().expect("live update missing").event {
                        SessionEvent::TurnProgress { turn_id, .. } => turn_id.clone(),
                        other => panic!("unexpected update {other:?}"),
                    },
                )
                .collect();
            assert_eq!(updates.len(), 256);
            assert_eq!(live.events.revision(), 256);
        });
    }

    /// The straggler.
    ///
    /// A round folds several adapter turns, so "a terminal arrived" and "the
    /// turn this round is running has ended" are different facts. Nothing in
    /// the kernel used to tell them apart, and two adapters cannot: claude's
    /// `result` frame carries no turn id, so it stamps whichever turn is
    /// current when the frame arrives. Acting on a straggler ends the turn the
    /// user is watching because of one they already cancelled.
    #[tokio::test]
    async fn a_terminal_from_a_superseded_turn_does_not_end_the_one_running() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        live.continue_round("t1").await;

        assert!(
            live.settle_round(Settling::Turn("t0"), RoundOutcome::Completed)
                .await
                .unwrap()
                .is_none(),
            "a terminal naming the superseded turn settled the round"
        );
        assert!(
            live.active_round
                .lock()
                .await
                .as_ref()
                .expect("the round is still there")
                .record
                .outcome
                .is_none(),
            "the round was closed by a turn it is no longer running"
        );

        // And the turn that is running still ends it, or the fence would be a
        // freeze of its own.
        let settled = live
            .settle_round(Settling::Turn("t1"), RoundOutcome::Completed)
            .await
            .unwrap()
            .expect("the running turn must still be able to end its round");
        assert_eq!(settled.outcome, Some(RoundOutcome::Completed));
    }

    #[tokio::test]
    async fn settle_round_is_idempotent() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();

        let settled = live
            .settle_round(Settling::Kernel, RoundOutcome::Completed)
            .await
            .unwrap()
            .expect("the round was open");
        assert_eq!(settled.user_item_id.as_deref(), Some("u0"));
        assert!(
            live.settle_round(Settling::Kernel, RoundOutcome::Failed)
                .await
                .unwrap()
                .is_none(),
            "a round cannot be settled twice"
        );

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(
            round.record.outcome,
            Some(RoundOutcome::Completed),
            "the first outcome wins"
        );
    }

    #[test]
    fn llm_rounds_fold_each_adapter_turn_into_the_round_base() {
        let mut rounds = LlmRounds::default();
        rounds.observe("t1", 1);
        rounds.observe("t1", 3);
        assert_eq!(rounds.cumulative(), 3);
        // A new adapter turn of the same round restarts its counter at zero.
        rounds.observe("t2", 1);
        assert_eq!(rounds.cumulative(), 4);
        rounds.observe("t2", 2);
        assert_eq!(rounds.cumulative(), 5);
        // A late frame from the finished turn cannot fold the base twice.
        rounds.observe("t1", 9);
        assert_eq!(rounds.cumulative(), 5);
        // A fresh round starts from zero.
        rounds.clear();
        rounds.observe("t3", 1);
        assert_eq!(rounds.cumulative(), 1);
    }

    #[tokio::test]
    async fn blocked_time_is_folded_in_when_the_round_resumes_or_ends() {
        let (live, _store_dir) = live_session(meta());
        live.begin_round(None, "t0", "u0").await.unwrap();
        live.round_blocked().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        live.continue_round("t1").await;

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert!(round.blocked_since_ms.is_none(), "the pause is over");
        assert!(
            round.record.blocked_ms >= 15,
            "the wait should be counted, got {}ms",
            round.record.blocked_ms
        );
        assert_eq!(
            round.record.adapter_turn_ids,
            vec!["t0".to_string(), "t1".to_string()]
        );

        live.round_blocked().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        live.settle_round(Settling::Kernel, RoundOutcome::Canceled)
            .await
            .unwrap();
        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert!(
            round.record.blocked_ms >= 30,
            "a second pause must add to the running total, got {}ms",
            round.record.blocked_ms
        );
    }

    /// A fake `AgentSession` a test drives by hand: `send` mints an
    /// incrementing turn id and returns immediately; the test pushes
    /// whatever events that turn should produce onto the same channel the
    /// running pump reads from — exactly what a real adapter does, minus the
    /// process. The counter is shared (not per-instance) so a test that
    /// re-attaches a fresh fake after a simulated restart still gets turn
    /// ids that do not collide with the ones before it.
    struct FakeSession {
        events: LiveFeed,
        next_turn: Arc<AtomicU64>,
        /// Fails the handover the way a CLI that died on startup does.
        refuses: bool,
    }

    impl FakeSession {
        fn sharing(events: LiveFeed, next_turn: Arc<AtomicU64>) -> Self {
            FakeSession {
                events,
                next_turn,
                refuses: false,
            }
        }

        fn refusing(events: LiveFeed) -> Self {
            FakeSession {
                events,
                next_turn: Arc::new(AtomicU64::new(0)),
                refuses: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentSession for FakeSession {
        fn events(&self) -> LiveReader {
            self.events.subscribe().1
        }

        async fn send(&self, _input: PromptInput) -> Result<String> {
            if self.refuses {
                anyhow::bail!("the agent stopped before it was ready");
            }
            let id = self.next_turn.fetch_add(1, Ordering::SeqCst);
            Ok(format!("t{id}"))
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn set_mode(&self, _mode_id: &str) -> Result<()> {
            anyhow::bail!("not used")
        }

        async fn respond_permission(
            &self,
            _request_id: &str,
            _outcome: PermissionOutcome,
        ) -> Result<()> {
            anyhow::bail!("a stopped process is never answered in place")
        }
    }

    /// Wires a session the way `ensure_started` would, but with a
    /// `FakeSession` in place of a real adapter and its pump already
    /// running — so `SessionManager::send` and `respond_permission` run
    /// their real logic end to end, only the process at the bottom is fake.
    async fn wired(root: &std::path::Path) -> (SessionManager, LiveFeed, Arc<AtomicU64>) {
        let sessions = manager(root);
        sessions.store.save_meta(&meta()).unwrap();
        let live = sessions.live("s1").await.unwrap();
        // Match the production adapter buffer: pagination tests deliberately
        // send more than 64 events and are not overflow tests.
        let events = LiveFeed::new(1024);
        let turn_ids = Arc::new(AtomicU64::new(0));
        *live.agent.lock().await = Some(Arc::new(FakeSession::sharing(
            events.clone(),
            turn_ids.clone(),
        )));
        let pump = tokio::spawn(pump_events(
            live.clone(),
            events.subscribe().1,
            sessions.processes(),
            sessions.diagnostics.clone(),
        ));
        *live.pump.lock().await = Some(pump);
        (sessions, events, turn_ids)
    }

    /// Waits for the event pump to reach a state, rather than guessing how
    /// long it takes to get there.
    ///
    /// The pump is its own task, so a test that just sent an event has to wait
    /// for it. A fixed sleep is a guess that holds when the test runs alone and
    /// breaks when the whole suite competes for the machine — which is how this
    /// helper came to exist. The ceiling is generous because it only has to
    /// catch a pump that will never arrive, not a slow one.
    async fn eventually(expected: &str, mut reached: impl AsyncFnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !reached().await {
            assert!(
                std::time::Instant::now() < deadline,
                "the event pump never {expected}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The session states a call published, including a failed handover.
    fn statuses(seen: &mut LiveReader<LiveDelta>) -> Vec<SessionStatus> {
        let mut out = Vec::new();
        while let Some(event) = seen.try_recv() {
            match &event.event {
                SessionEvent::SessionStatusChanged { status } => out.push(*status),
                SessionEvent::TurnFailed { .. } => out.push(SessionStatus::Failed),
                _ => {}
            }
        }
        out
    }

    /// Starting an agent takes time the wire used to say nothing about. Until
    /// `TurnStarted` arrived — behind a process spawn and a handshake, seconds
    /// for a third-party CLI — every other client still saw an idle session, so
    /// it offered a send button for it and got this call's own refusal back.
    #[tokio::test]
    async fn send_says_the_session_is_busy_before_it_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();
        let live = sessions.live("s1").await.unwrap();
        let (_, mut seen) = live.events.subscribe();

        sessions
            .send("s1", "hello".into(), vec![], &providers, None, None, None)
            .await
            .expect("accepted");

        let mut published = Vec::new();
        while let Some(event) = seen.try_recv() {
            published.push(event.event.clone());
        }
        let busy = published
            .iter()
            .position(|event| {
                matches!(
                    event,
                    SessionEvent::SessionStatusChanged {
                        status: SessionStatus::Running
                    }
                )
            })
            .expect("the busy status reached the clients");
        let prompt = published
            .iter()
            .position(|event| {
                matches!(
                    event,
                    SessionEvent::Item {
                        item: TimelineItem::UserMessage { .. },
                        ..
                    }
                )
            })
            .expect("the prompt reached the clients");
        assert!(
            busy < prompt,
            "the session must be known to be busy before anything else, got {published:?}"
        );
    }

    #[tokio::test]
    async fn dropping_a_claim_during_running_publication_retires_its_execution() {
        let mut initial = meta();
        initial.inbox.entries.push(store::InboxEntry {
            message_id: "queued-input".into(),
            digest: "durable".into(),
            source: "user".into(),
            received_at_ms: 0,
            task_run_id: None,
            state: "queued".into(),
            turn_id: None,
        });
        let (live, _root) = live_session(initial.clone());
        live.store.save_meta(&initial).unwrap();
        let facts = live.execution_facts.lock().await;
        let next = live.next_execution.load(Ordering::SeqCst);
        let mut claim =
            Box::pin(live.claim_execution(true, Some(vec!["queued-input".into()]), None));
        let poll = std::future::poll_fn(|cx| std::task::Poll::Ready(claim.as_mut().poll(cx))).await;
        assert!(poll.is_pending());
        assert_eq!(live.next_execution.load(Ordering::SeqCst), next + 1);
        assert!(
            live.execution.try_lock().is_err(),
            "pending publication owns the claim"
        );
        drop(claim);
        drop(facts);

        tokio::time::timeout(Duration::from_secs(2), async {
            while live.execution.lock().await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an abandoned claim is retired");
        assert_ne!(live.status().await, SessionStatus::Running);
        let confirmed = live.store.load_meta("w1", "s1").unwrap();
        assert_eq!(confirmed.inbox.entries[0].state, "queued");
        assert!(confirmed.inbox.entries[0].turn_id.is_none());
        let successor = claim_test_execution(&live).await;
        assert!(successor.input_ids.is_empty() && successor.human_request_id.is_none());
    }

    /// And withdrawn when it turns out nothing is running after all, or every
    /// client keeps a busy session that will never finish.
    #[tokio::test]
    async fn a_refused_handover_withdraws_the_busy_status() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();
        let live = sessions.live("s1").await.unwrap();
        *live.agent.lock().await = Some(Arc::new(FakeSession::refusing(events.clone())));
        let (_, mut seen) = live.events.subscribe();

        sessions
            .send("s1", "hello".into(), vec![], &providers, None, None, None)
            .await
            .expect_err("the handover failed");

        assert_eq!(
            statuses(&mut seen),
            vec![SessionStatus::Running, SessionStatus::Failed]
        );
        assert_eq!(live.status().await, SessionStatus::Failed);
    }

    #[tokio::test]
    async fn a_round_completes_with_a_single_adapter_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let turn_id = sessions
            .send("s1", "hello".into(), vec![], &providers, None, None, None)
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn_id.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        events
            .send(SessionEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("settled the round", async || {
            live.active_round
                .lock()
                .await
                .as_ref()
                .is_some_and(|round| round.record.outcome.is_some())
        })
        .await;

        let round = live
            .active_round
            .lock()
            .await
            .clone()
            .expect("a round was opened");
        assert_eq!(round.record.adapter_turn_ids, vec![turn_id.clone()]);
        assert_eq!(round.record.outcome, Some(RoundOutcome::Completed));

        let on_disk = sessions.store.load_chat("w1", "s1").unwrap().items;
        let user_item_id = on_disk
            .iter()
            .find_map(|item| match item {
                TimelineItem::UserMessage { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("the prompt was written to disk");

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(rounds.len(), 1, "one settled round must be ledgered");
        assert_eq!(rounds[0].round_id, round.record.round_id);
        assert_eq!(rounds[0].outcome, Some(RoundOutcome::Completed));
        assert_eq!(rounds[0].adapter_turn_ids, vec![turn_id]);
        assert_eq!(rounds[0].user_item_id.as_ref(), Some(&user_item_id));
        assert!(!rounds[0].synthesized, "a live round is never synthesized");
    }

    fn tool_call(id: &str, name: &str) -> TimelineItem {
        TimelineItem::ToolCall {
            id: id.into(),
            name: name.into(),
            status: ToolStatus::Ok,
            detail: ToolCallDetail::Shell {
                command: name.into(),
                output: String::new(),
                exit_code: Some(0),
            },
            images: vec![],
            started_at_ms: None,
            finished_at_ms: None,
        }
    }

    /// End-to-end proof that trunk pagination (§3.2 direction three, §8 step
    /// 3) actually reaches the ledger: a monologue that arrives after some
    /// tool calls closes a trunk, and the round settling closes whatever
    /// trunk was still open — nothing accumulated since the last boundary is
    /// silently dropped.
    #[tokio::test]
    async fn a_monologue_boundary_mid_round_produces_two_ledgered_trunks() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let turn_id = sessions
            .send(
                "s1",
                "do a bunch of stuff".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn_id.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        for event in [
            SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: item("a1", "reading the config first"),
            },
            SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: tool_call("t1", "read_file"),
            },
            SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: tool_call("t2", "read_file"),
            },
            SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: item("a2", "now applying the change"),
            },
        ] {
            events.send(event).unwrap();
        }
        events
            .send(SessionEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();
        eventually("persisted the narrated trunk", async || {
            let Ok(chat) = sessions.store.load_chat("w1", "s1") else {
                return false;
            };
            let Ok(trunks) = sessions.store.load_trunk_index("w1", "s1", 0) else {
                return false;
            };
            chat.rounds
                .first()
                .is_some_and(|round| round.trunk_count == 1)
                && trunks.len() == 1
        })
        .await;

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(rounds.len(), 1, "one settled round must be ledgered");
        let trunks = sessions.store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rounds[0].trunk_count, 1);
        assert_eq!(
            trunks.len(),
            1,
            "monologues divide visible batches; the trunk remains bounded by its blob cap"
        );
        assert_eq!(trunks[0].index, 0);
        assert_eq!(trunks[0].first_item_id, "a1");
        assert_eq!(trunks[0].blob_count, 2);
        assert_eq!(trunks[0].title, "reading the config first");
        assert_eq!(trunks[0].batches.len(), 2);
        assert_eq!(trunks[0].batches[0].blob_count, 2);
        assert_eq!(trunks[0].batches[1].blob_count, 0);
    }

    /// A round that never narrates still gets paginated: the 64-tool batch cap
    /// protects the byte budget during long runs with no monologue or useful
    /// thinking boundary, while the trunk threshold remains soft.
    #[tokio::test]
    async fn a_round_with_no_monologue_at_all_paginates_after_the_soft_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let turn_id = sessions
            .send(
                "s1",
                "run a lot of tools".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn_id.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        for i in 0..132u32 {
            events
                .send(SessionEvent::TurnProgress {
                    turn_id: turn_id.clone(),
                    usage: Usage {
                        llm_rounds: u64::from(i + 1),
                        ..Usage::default()
                    },
                })
                .unwrap();
            events
                .send(SessionEvent::Item {
                    turn_id: turn_id.clone(),
                    item: tool_call(&format!("t{i}"), "grep"),
                })
                .unwrap();
            if i % 16 == 15 {
                tokio::task::yield_now().await;
            }
        }
        events
            .send(SessionEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();
        eventually("persisted both paginated trunks", async || {
            let Ok(chat) = sessions.store.load_chat("w1", "s1") else {
                return false;
            };
            let Ok(trunks) = sessions.store.load_trunk_index("w1", "s1", 0) else {
                return false;
            };
            let done = chat
                .rounds
                .first()
                .is_some_and(|round| round.trunk_count == 2)
                && trunks.len() == 2
                && trunks[1].blob_count == 4;
            done
        })
        .await;

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        let trunks = sessions.store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(rounds[0].trunk_count, 2);
        assert_eq!(
            trunks.len(),
            2,
            "132 tool calls split after the threshold-crossing batch: {trunks:?}"
        );
        assert_eq!(
            trunks[0].batches.len(),
            2,
            "trunks: {:?}",
            trunks
                .iter()
                .map(|trunk| {
                    (
                        trunk.index,
                        trunk.blob_count,
                        trunk.timing.llm_rounds,
                        trunk
                            .batches
                            .iter()
                            .map(|batch| (batch.blob_count, batch.timing.llm_rounds))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            trunks[0].timing.llm_rounds,
            Some(128),
            "trunks: {:?}",
            trunks
                .iter()
                .map(|trunk| {
                    (
                        trunk.index,
                        trunk.blob_count,
                        trunk.timing.llm_rounds,
                        trunk
                            .batches
                            .iter()
                            .map(|batch| (batch.blob_count, batch.timing.llm_rounds))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(trunks[0].blob_count, 128);
        assert_eq!(trunks[1].blob_count, 4);
        assert_eq!(trunks[1].batches.len(), 1);
        assert_eq!(trunks[1].timing.llm_rounds, Some(4));
    }

    /// A permission resume (or any client-declared continuation) starts a new
    /// adapter turn whose `llmRounds` counts from zero again. The trunk
    /// builder must still see a round-cumulative counter, or everything after
    /// the resume stops counting until the new turn passes the old high-water
    /// mark.
    #[tokio::test]
    async fn llm_rounds_stay_cumulative_when_a_continued_turn_restarts_the_counter() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, turn_ids) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let turn1 = sessions
            .send("s1", "start".into(), vec![], &providers, None, None, None)
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn1.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        for i in 0..3u32 {
            events
                .send(SessionEvent::TurnProgress {
                    turn_id: turn1.clone(),
                    usage: Usage {
                        llm_rounds: u64::from(i + 1),
                        ..Usage::default()
                    },
                })
                .unwrap();
            events
                .send(SessionEvent::Item {
                    turn_id: turn1.clone(),
                    item: tool_call(&format!("a{i}"), "grep"),
                })
                .unwrap();
        }
        // A permission interrupt cancels the adapter turn but leaves the
        // round open for the resume.
        events
            .send(SessionEvent::TurnCanceled {
                turn_id: turn1.clone(),
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("released the interrupted turn", async || {
            live.status().await == genehub_proto::SessionStatus::Idle
        })
        .await;
        let round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .expect("the interrupted round is left dangling")
            .record
            .round_id
            .clone();
        // The cancel retired the agent together with its pump — the interrupt
        // teardown owns both now. A continued round would start a fresh agent
        // through ensure_started; with an empty registry the test stands in
        // with a new fake on the same channel and re-arms the pump itself.
        *live.agent.lock().await = Some(Arc::new(FakeSession::sharing(
            events.clone(),
            turn_ids.clone(),
        )));
        let pump = tokio::spawn(pump_events(
            live.clone(),
            events.subscribe().1,
            sessions.processes(),
            sessions.diagnostics.clone(),
        ));
        *live.pump.lock().await = Some(pump);
        let turn2 = sessions
            .send(
                "s1",
                "approved, keep going".into(),
                vec![],
                &providers,
                Some(round_id),
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn2.clone(),
                started_at_ms: 2,
            })
            .unwrap();
        // The resumed adapter turn counts its own LLM rounds from 1 again.
        for i in 0..2u32 {
            events
                .send(SessionEvent::TurnProgress {
                    turn_id: turn2.clone(),
                    usage: Usage {
                        llm_rounds: u64::from(i + 1),
                        ..Usage::default()
                    },
                })
                .unwrap();
            events
                .send(SessionEvent::Item {
                    turn_id: turn2.clone(),
                    item: tool_call(&format!("b{i}"), "grep"),
                })
                .unwrap();
        }
        events
            .send(SessionEvent::TurnCompleted {
                turn_id: turn2.clone(),
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();

        eventually("persisted the continued round's trunk", async || {
            let Ok(chat) = sessions.store.load_chat("w1", "s1") else {
                return false;
            };
            chat.rounds
                .first()
                .is_some_and(|round| round.trunk_count == 1)
        })
        .await;

        let trunks = sessions.store.load_trunk_index("w1", "s1", 0).unwrap();
        assert_eq!(trunks.len(), 1, "trunks: {trunks:?}");
        assert_eq!(trunks[0].blob_count, 5);
        assert_eq!(
            trunks[0].timing.llm_rounds,
            Some(5),
            "the resumed turn's two rounds add to the interrupted turn's three: {:?}",
            trunks
                .iter()
                .map(|trunk| {
                    (
                        trunk.index,
                        trunk.blob_count,
                        trunk.timing.llm_rounds,
                        trunk
                            .batches
                            .iter()
                            .map(|batch| (batch.blob_count, batch.timing.llm_rounds))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn layered_open_omits_historical_work_and_prefetches_only_the_last_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();
        let turn_id = sessions
            .send("s1", "inspect".into(), vec![], &providers, None, None, None)
            .await
            .unwrap();
        events
            .send(SessionEvent::TurnStarted {
                turn_id: turn_id.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        events
            .send(SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: item("a1", "先读取配置。然后修改"),
            })
            .unwrap();
        events
            .send(SessionEvent::Item {
                turn_id: turn_id.clone(),
                item: TimelineItem::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    status: ToolStatus::Ok,
                    detail: ToolCallDetail::Read {
                        path: "config.json".into(),
                        content: "raw source content".repeat(100),
                        truncated: false,
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
            })
            .unwrap();
        events
            .send(SessionEvent::TurnCompleted {
                turn_id,
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();
        eventually("persisted the expanded trunk and its blob", async || {
            let Ok(index) = sessions.store.load_trunk_index("w1", "s1", 0) else {
                return false;
            };
            let Some(summary) = index.last() else {
                return false;
            };
            let Ok(trunk) = sessions.store.load_trunk("w1", "s1", 0, summary) else {
                return false;
            };
            trunk
                .batches
                .iter()
                .flat_map(|batch| &batch.blobs)
                .any(|blob| blob.blob.is_some())
        })
        .await;

        let snapshot = sessions
            .history_snapshot("s1", Some(10), None)
            .await
            .unwrap();
        assert!(snapshot.items.iter().all(|item| !matches!(
            item,
            TimelineItem::ToolCall { .. } | TimelineItem::Reasoning { .. }
        )));
        let rounds = snapshot.rounds.expect("session layer includes rounds");
        assert_eq!(rounds.len(), 1);
        let expanded = sessions
            .read_round_layer("s1", None, None, None, None)
            .await
            .unwrap()
            .expect("the confirmed last round has its recent trunk and detail");
        assert_eq!(expanded.trunks.len(), 1);
        assert_eq!(expanded.trunks[0].batches.len(), 1);
        let trunk = expanded
            .expanded_trunk
            .expect("last trunk details are present");
        assert_eq!(trunk.batches[0].blobs.len(), 1);
        assert_eq!(
            trunk.batches[0].monologue.as_deref(),
            Some("先读取配置。然后修改"),
            "process narration belongs to the expanded batch rather than being reconstructed by the client"
        );
        let reference = trunk.batches[0].blobs[0]
            .blob
            .clone()
            .expect("the compact blob row addresses source content");
        let payloads = sessions.blobs("s1", &[reference]).await.unwrap();
        assert!(payloads[0].value.to_string().contains("raw source content"));
    }

    #[tokio::test]
    async fn trunk_index_pages_backward_without_repeating_the_round_payload() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;
        sessions
            .store
            .append_round(
                "w1",
                "s1",
                &RoundRecord {
                    schema_version: rounds::SCHEMA_VERSION,
                    round_id: "r-many".into(),
                    ord: 0,
                    user_item_id: None,
                    started_at_ms: 1,
                    ended_at_ms: 2,
                    outcome: Some(RoundOutcome::Completed),
                    adapter_turn_ids: vec!["t1".into()],
                    blocked_ms: 0,
                    synthesized: false,
                    trunk_count: 25,
                    user_preview: None,
                },
            )
            .unwrap();
        for index in 0..25 {
            sessions
                .store
                .write_trunk_for_round(
                    "w1",
                    "s1",
                    0,
                    None,
                    &HashMap::new(),
                    &RoundTrunk {
                        summary: TrunkSummary {
                            index,
                            first_item_id: format!("i{index}"),
                            blob_count: 100,
                            title: format!("阶段 {index}"),
                            batches: vec![],
                            timing: Default::default(),
                        },
                        batches: vec![],
                    },
                )
                .unwrap();
        }

        // A cold open, so the session layer reads the record just written
        // rather than the empty one it has in memory.
        sessions.sessions.write().await.clear();
        let recent = sessions
            .read_round_layer("s1", None, Some("r-many"), None, Some(20))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recent.trunks.first().unwrap().index, 5);
        assert_eq!(recent.trunks.last().unwrap().index, 24);
        assert_eq!(recent.next_cursor.as_deref(), Some("before:5"));
        let older = sessions
            .read_round_layer(
                "s1",
                None,
                Some("r-many"),
                recent.next_cursor.as_deref(),
                Some(20),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(older.trunks.len(), 5);
        assert_eq!(older.trunks.first().unwrap().index, 0);
        assert!(older.next_cursor.is_none());
    }

    #[tokio::test]
    async fn expanded_trunk_reads_summary_and_body_from_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;
        let trunk = |title: &str| RoundTrunk {
            summary: TrunkSummary {
                index: 0,
                first_item_id: "item".into(),
                blob_count: 0,
                title: title.into(),
                batches: vec![],
                timing: Default::default(),
            },
            batches: vec![],
        };

        let live = sessions.live("s1").await.unwrap();
        live.begin_round(None, "turn", "prompt").await.unwrap();
        let views = sessions.round_views(&live).await.unwrap();
        sessions
            .store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk("old"))
            .unwrap();
        let old_summary = sessions
            .store
            .load_trunk_index("w1", "s1", 0)
            .unwrap()
            .remove(0);
        sessions
            .store
            .write_trunk_for_round("w1", "s1", 0, None, &HashMap::new(), &trunk("new"))
            .unwrap();

        let current = sessions
            .build_round_trunk(&views[0], &old_summary, None)
            .unwrap();
        assert_eq!(current.summary.title, "new");
    }

    #[tokio::test]
    async fn round_trunks_batch_get_returns_trunks_in_request_order() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;
        sessions
            .store
            .append_round(
                "w1",
                "s1",
                &RoundRecord {
                    schema_version: rounds::SCHEMA_VERSION,
                    round_id: "r-batch".into(),
                    ord: 0,
                    user_item_id: None,
                    started_at_ms: 1,
                    ended_at_ms: 2,
                    outcome: Some(RoundOutcome::Completed),
                    adapter_turn_ids: vec!["t1".into()],
                    blocked_ms: 0,
                    synthesized: false,
                    trunk_count: 3,
                    user_preview: None,
                },
            )
            .unwrap();
        for index in 0..3 {
            sessions
                .store
                .write_trunk_for_round(
                    "w1",
                    "s1",
                    0,
                    None,
                    &HashMap::new(),
                    &RoundTrunk {
                        summary: TrunkSummary {
                            index,
                            first_item_id: format!("i{index}"),
                            blob_count: 0,
                            title: format!("阶段 {index}"),
                            batches: vec![],
                            timing: Default::default(),
                        },
                        batches: vec![],
                    },
                )
                .unwrap();
        }
        sessions.sessions.write().await.clear();

        let trunks = sessions
            .round_trunks(
                "s1",
                &[
                    TrunkLocator {
                        round_id: "r-batch".into(),
                        trunk_index: 2,
                    },
                    TrunkLocator {
                        round_id: "r-batch".into(),
                        trunk_index: 0,
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(trunks.len(), 2);
        assert_eq!(
            trunks[0].summary.index, 2,
            "responses align with request order"
        );
        assert_eq!(trunks[1].summary.index, 0);
    }

    #[tokio::test]
    async fn round_trunks_batch_get_is_all_or_nothing_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;

        let missing = sessions
            .round_trunks(
                "s1",
                &[TrunkLocator {
                    round_id: "r-absent".into(),
                    trunk_index: 0,
                }],
            )
            .await;
        assert!(
            missing.is_err(),
            "any unknown locator fails the whole batch"
        );

        let oversized: Vec<TrunkLocator> = (0..65)
            .map(|trunk_index| TrunkLocator {
                round_id: "r-batch".into(),
                trunk_index,
            })
            .collect();
        let refused = sessions.round_trunks("s1", &oversized).await;
        assert!(refused.is_err(), "batches beyond the bound are rejected");
    }

    #[tokio::test]
    async fn blobs_batch_get_returns_payloads_in_request_order() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, _events, _) = wired(dir.path()).await;
        let first = sessions
            .store
            .put_blob("w1", "s1", serde_json::json!({"n": 1}))
            .unwrap();
        let second = sessions
            .store
            .put_blob("w1", "s1", serde_json::json!({"n": 2}))
            .unwrap();

        let payloads = sessions
            .blobs("s1", &[second.clone(), first.clone()])
            .await
            .unwrap();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0].value, serde_json::json!({"n": 2}));
        assert_eq!(payloads[1].value, serde_json::json!({"n": 1}));

        let mut tampered = first.clone();
        tampered.id = "0".repeat(tampered.id.len());
        assert!(sessions.blobs("s1", &[first, tampered]).await.is_err());
    }

    #[tokio::test]
    async fn a_blob_batch_reads_only_captured_rounds_of_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let fork_dir = tempfile::tempdir().unwrap();
        let homes = crate::session::WorkspaceHomes::default();
        homes.attach("w1", dir.path());
        homes.attach("fork-workspace", fork_dir.path());
        let sessions = SessionManager::new(
            Store::new(homes.clone()),
            Arc::new(Registry::builtin_only()),
        );
        let store = &sessions.store;
        store.save_meta(&meta()).unwrap();
        let write_parent = |ord, turn: &str| {
            let blob = store
                .put_blob("w1", "s1", serde_json::json!({ "turn": turn }))
                .unwrap();
            let item = TimelineItem::Reasoning {
                id: format!("work-{ord}"),
                text: "Read configuration".into(),
                received_at_ms: None,
            };
            let mut trunk = rounds::trunks_from_items(&[item]).pop().unwrap();
            trunk.batches[0].blobs[0].blob = Some(blob.clone());
            let round = RoundRecord {
                schema_version: rounds::SCHEMA_VERSION,
                round_id: format!("ancestor-{ord}"),
                ord,
                user_item_id: None,
                started_at_ms: i64::from(ord),
                ended_at_ms: i64::from(ord) + 1,
                outcome: Some(RoundOutcome::Completed),
                adapter_turn_ids: vec![turn.into()],
                blocked_ms: 0,
                synthesized: false,
                trunk_count: 1,
                user_preview: None,
            };
            store.append_round("w1", "s1", &round).unwrap();
            store
                .write_trunk_for_round(
                    "w1",
                    "s1",
                    ord,
                    Some(&round.round_id),
                    &HashMap::new(),
                    &trunk,
                )
                .unwrap();
            blob
        };
        let inherited = write_parent(0, "source-turn");
        let hidden = write_parent(1, "uncaptured");
        let child = SessionMeta {
            id: "s-child".into(),
            workspace_id: "fork-workspace".into(),
            cwd: fork_dir.path().into(),
            lineage: Some(SessionLineage {
                source_session_id: "s1".into(),
                source_turn_id: "source-turn".into(),
                source_agent_id: "genet".into(),
                method: ForkMethod::NativeCheckpoint,
                context: None,
            }),
            ..meta()
        };
        store.save_meta(&child).unwrap();
        store
            .append_chat_items(None, &child.workspace_id, &child.id, &completed_turn(None))
            .unwrap();
        let local = store
            .put_blob(
                &child.workspace_id,
                &child.id,
                serde_json::json!({ "child": true }),
            )
            .unwrap();

        // A transiently unavailable parent's metadata must not permanently
        // cache a partial round set on the already selected fork.
        let meta_path = store.session_dir("w1", "s1").unwrap().join("meta.json");
        let withheld = meta_path.with_extension("withheld");
        std::fs::rename(&meta_path, &withheld).unwrap();
        assert!(sessions
            .blobs(&child.id, std::slice::from_ref(&inherited))
            .await
            .is_err());
        std::fs::rename(withheld, meta_path).unwrap();

        let payloads = sessions
            .blobs(
                &child.id,
                &[inherited.clone(), local.clone(), inherited.clone()],
            )
            .await
            .unwrap();
        assert_eq!(
            payloads[0].value,
            serde_json::json!({ "turn": "source-turn" })
        );
        assert_eq!(payloads[1].value, serde_json::json!({ "child": true }));
        assert_eq!(payloads[2], payloads[0]);
        assert!(sessions
            .blobs(&child.id, &[local, hidden.clone()])
            .await
            .is_err());

        // Re-registering an ancestor must not strand a fork's warm history
        // on the retired registration or widen its captured-round boundary.
        homes.detach("w1");
        homes.attach("moved-parent", dir.path());
        let recovered = sessions
            .blobs(&child.id, &[inherited])
            .await
            .expect("warm fork resolves the new registration of its parent");
        assert_eq!(recovered[0], payloads[0]);
        assert!(sessions.blobs(&child.id, &[hidden]).await.is_err());
    }

    /// The proposal's central claim: an approval mid-turn is not a new round,
    /// even though it is two adapter turns, two `TurnSummary`s and — before
    /// this — two independent stories about what happened.
    #[tokio::test]
    async fn approving_a_permission_stitches_the_same_round_across_two_adapter_turns() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, turn_ids) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let first_turn = sessions
            .send(
                "s1",
                "do the thing".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: first_turn.clone(),
                started_at_ms: 1,
            })
            .unwrap();

        let request = interaction(PermissionRequestKind::Permission);
        events
            .send(SessionEvent::PermissionRequested {
                request: request.clone(),
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("recorded the permission request", async || {
            live.has_pending_permission().await
        })
        .await;

        let round_id_before = {
            let round = live.active_round.lock().await;
            let round = round.as_ref().expect("a round is open, just blocked");
            assert_eq!(round.record.adapter_turn_ids, vec![first_turn.clone()]);
            assert!(round.record.outcome.is_none(), "blocked is not settled");
            round.record.round_id.clone()
        };

        // The real pump broke its loop for the interaction, same as
        // `stop_agent_for_interaction` does against a real adapter. A fresh
        // fake stands in for whatever `ensure_started_in_mode` would really
        // start on approval, sharing the turn-id counter so the ids stay
        // distinct across the "restart".
        *live.agent.lock().await = Some(Arc::new(FakeSession::sharing(
            events.clone(),
            turn_ids.clone(),
        )));
        let pump = tokio::spawn(pump_events(
            live.clone(),
            events.subscribe().1,
            sessions.processes(),
            sessions.diagnostics.clone(),
        ));
        *live.pump.lock().await = Some(pump);

        sessions
            .respond_permission(
                "s1",
                &request.id,
                PermissionOutcome::Selected {
                    option_id: "yes".into(),
                },
                &providers,
            )
            .await
            .expect("an allow option resumes");

        let second_turn = {
            let round = live.active_round.lock().await;
            let round = round.as_ref().unwrap();
            assert_eq!(
                round.record.round_id, round_id_before,
                "an approval must not cut a new round"
            );
            assert_eq!(
                round.record.adapter_turn_ids.len(),
                2,
                "the resumed turn must fold into the same round"
            );
            assert!(round.blocked_since_ms.is_none(), "resumed, so unblocked");
            round.record.adapter_turn_ids[1].clone()
        };
        assert_ne!(second_turn, first_turn);

        events
            .send(SessionEvent::TurnStarted {
                turn_id: second_turn.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        events
            .send(SessionEvent::TurnCompleted {
                turn_id: second_turn,
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();
        eventually("settled the resumed round", async || {
            live.active_round
                .lock()
                .await
                .as_ref()
                .is_some_and(|round| round.record.outcome.is_some())
        })
        .await;

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(round.record.round_id, round_id_before);
        assert_eq!(round.record.outcome, Some(RoundOutcome::Completed));
        assert!(
            round.record.blocked_ms >= 0,
            "the wait for the approval was tracked"
        );

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(
            rounds.len(),
            1,
            "two adapter turns stitched into one round must ledger as one record, not two"
        );
        assert_eq!(rounds[0].round_id, round_id_before);
        assert_eq!(rounds[0].adapter_turn_ids.len(), 2);
        assert_eq!(rounds[0].outcome, Some(RoundOutcome::Completed));
    }

    #[tokio::test]
    async fn denying_a_permission_settles_the_round_without_a_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let turn_id = sessions
            .send(
                "s1",
                "do the thing".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id,
                started_at_ms: 1,
            })
            .unwrap();
        let request = interaction(PermissionRequestKind::Permission);
        events
            .send(SessionEvent::PermissionRequested {
                request: request.clone(),
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("recorded the permission request", async || {
            live.has_pending_permission().await
        })
        .await;

        let mut renamed = sessions.store.load_meta("w1", "s1").unwrap();
        renamed.title = Some("Confirmed while waiting".into());
        renamed.title_locked = true;
        sessions.store.save_meta(&renamed).unwrap();

        let respond = || {
            sessions.respond_permission(
                "s1",
                &request.id,
                PermissionOutcome::Selected {
                    option_id: "no".into(),
                },
                &providers,
            )
        };
        let meta_path = sessions
            .store
            .session_dir("w1", "s1")
            .unwrap()
            .join("meta.json");
        crate::config::fail_next_private_save(&meta_path);
        assert!(respond().await.is_err());
        assert_eq!(live.execution_facts.lock().await.pending[0].id, request.id);
        let previous = sessions.store.load_meta("w1", "s1").unwrap();
        assert_eq!(previous.title, renamed.title);
        assert_eq!(previous.pending_permission.unwrap().id, request.id);

        respond().await.expect("a reject resolves without resuming");

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(
            round.record.outcome,
            Some(RoundOutcome::Canceled),
            "no continuation means the round is done, not dangling"
        );

        let settled = sessions.store.load_meta("w1", "s1").unwrap();
        assert_eq!(settled.title, renamed.title);
        assert!(settled.title_locked);
        assert!(settled.pending_permission.is_none());
        assert!(!live.has_pending_permission().await);

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0].outcome, Some(RoundOutcome::Canceled));
    }

    /// The one case the daemon truly cannot decide on its own: the user
    /// pressed stop, then said something else. `continuesRound` is the
    /// client's explicit word for "same request".
    #[tokio::test]
    async fn an_interrupted_round_is_continued_when_the_next_send_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, turn_ids) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let first_turn = sessions
            .send(
                "s1",
                "count to 500".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: first_turn.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        events
            .send(SessionEvent::TurnCanceled {
                turn_id: first_turn.clone(),
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("released the interrupted turn", async || {
            live.status().await == genehub_proto::SessionStatus::Idle
        })
        .await;

        assert_eq!(
            live.status().await,
            genehub_proto::SessionStatus::Idle,
            "interrupted, so usable again"
        );
        let dangling_round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .expect("the round from the interrupted turn is left dangling")
            .record
            .round_id
            .clone();

        // Cancellation retires the process. Install the next fake instance,
        // just as the production registry starts a fresh resumable adapter.
        *live.agent.lock().await = Some(Arc::new(FakeSession::sharing(events.clone(), turn_ids)));
        let second_turn = sessions
            .send(
                "s1",
                "continue".into(),
                vec![],
                &providers,
                Some(dangling_round_id.clone()),
                None,
                None,
            )
            .await
            .expect("accepted");

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_eq!(
            round.record.round_id, dangling_round_id,
            "the same round continues"
        );
        assert_eq!(round.record.adapter_turn_ids, vec![first_turn, second_turn]);

        let recorded = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(
            recorded.len(),
            1,
            "a continued round stays one record, not one per adapter turn"
        );
        assert_eq!(recorded[0].round_id, dangling_round_id);
        assert_eq!(
            recorded[0].outcome, None,
            "the round is on disk from the moment it opens, and still open"
        );
    }

    /// Without that signal, the daemon must not guess: the dangling round is
    /// cut loose and a new one starts, even though nothing else about this
    /// message looks any different from a real continuation.
    #[tokio::test]
    async fn an_interrupted_round_is_superseded_by_a_plain_new_message() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, turn_ids) = wired(dir.path()).await;
        let providers = ProviderMap::new();

        let first_turn = sessions
            .send(
                "s1",
                "count to 500".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");
        events
            .send(SessionEvent::TurnStarted {
                turn_id: first_turn.clone(),
                started_at_ms: 1,
            })
            .unwrap();
        events
            .send(SessionEvent::TurnCanceled {
                turn_id: first_turn,
            })
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        eventually("released the interrupted turn", async || {
            live.status().await == genehub_proto::SessionStatus::Idle
        })
        .await;

        let dangling_round_id = live
            .active_round
            .lock()
            .await
            .as_ref()
            .unwrap()
            .record
            .round_id
            .clone();

        // Cancellation retires the process. Install the next fake instance,
        // just as the production registry starts a fresh resumable adapter.
        *live.agent.lock().await = Some(Arc::new(FakeSession::sharing(events.clone(), turn_ids)));
        let second_turn = sessions
            .send(
                "s1",
                "what's the weather".into(),
                vec![],
                &providers,
                None,
                None,
                None,
            )
            .await
            .expect("accepted");

        let round = live.active_round.lock().await.as_ref().unwrap().clone();
        assert_ne!(
            round.record.round_id, dangling_round_id,
            "no continuesRound means a fresh round, not a guess"
        );
        assert_eq!(round.record.adapter_turn_ids, vec![second_turn]);

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(
            rounds.len(),
            2,
            "the superseded round and the one that replaced it are both on disk"
        );
        assert_eq!(rounds[0].round_id, dangling_round_id);
        assert_eq!(
            rounds[0].outcome,
            Some(RoundOutcome::Superseded),
            "the superseded round must be recorded even though it never got a terminal adapter event"
        );
        assert_eq!(rounds[1].round_id, round.record.round_id);
        assert_eq!(rounds[1].outcome, None, "the replacement is still running");
    }

    /// The fallback `TurnCompleted`/`TurnFailed`/`TurnCanceled` do not cover:
    /// the adapter's process disappears without saying anything at all. This
    /// is also, on purpose, a round that produced exactly one item before
    /// the crash — the "space round"-adjacent case §3.2 calls out as the one
    /// most likely to be silently dropped.
    #[tokio::test]
    async fn a_channel_that_closes_mid_turn_settles_the_dangling_round_and_flushes_what_it_produced(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let providers = ProviderMap::new();
        let live = sessions.live("s1").await.unwrap();

        let turn_id = sessions
            .send("s1", "hello".into(), vec![], &providers, None, None, None)
            .await
            .expect("accepted");
        events
            .send(SessionEvent::Item {
                turn_id,
                item: item("a", "partial answer"),
            })
            .unwrap();

        // The adapter's sender vanishes without a terminal event: a crashed
        // process, not a graceful stop. Both clones have to go — the test's
        // and the fake session's — for the channel to actually close.
        live.agent.lock().await.take();
        drop(events);
        eventually("noticed the adapter was gone", async || {
            live.active_round
                .lock()
                .await
                .as_ref()
                .is_some_and(|round| round.record.outcome.is_some())
        })
        .await;

        let round = live
            .active_round
            .lock()
            .await
            .clone()
            .expect("the round from `send` is still there");
        assert_eq!(round.record.outcome, Some(RoundOutcome::Failed));
        assert_eq!(
            live.status().await,
            genehub_proto::SessionStatus::Failed,
            "a session must not stay stuck on Running with no process left"
        );

        let on_disk = sessions.store.load_chat("w1", "s1").unwrap().items;
        assert!(
            on_disk.iter().any(|stored| stored.id() == "a"),
            "the item produced before the crash must still reach disk"
        );

        let rounds = sessions.store.load_chat("w1", "s1").unwrap().rounds;
        assert_eq!(
            rounds.len(),
            1,
            "the empty-looking round must still be ledgered"
        );
        assert_eq!(rounds[0].outcome, Some(RoundOutcome::Failed));
        assert!(
            rounds[0].user_item_id.is_some(),
            "the round must still name the request it was answering"
        );
    }

    #[tokio::test]
    async fn an_overloaded_adapter_reader_retires_its_agent_before_settling() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, events, _) = wired(dir.path()).await;
        let turn_id = sessions
            .send(
                "s1",
                "keep the execution fenced".into(),
                vec![],
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let live = sessions.live("s1").await.unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        *live.agent.lock().await = Some(Arc::new(StoppingSession {
            events: events.clone(),
            interrupted: Arc::new(AtomicBool::new(false)),
            closed: closed.clone(),
        }));

        let fence = live.execution.lock().await;
        let detached = (0..2048).any(|_| {
            events
                .send(SessionEvent::TurnProgress {
                    turn_id: turn_id.clone(),
                    usage: Usage::default(),
                })
                .is_none()
        });
        assert!(detached, "the adapter reader must enforce its bound");
        assert!(!closed.load(Ordering::SeqCst));
        drop(fence);

        eventually("retired an overloaded producer", async || {
            live.status().await == SessionStatus::Failed
        })
        .await;
        assert!(closed.load(Ordering::SeqCst));
        assert!(live.agent.lock().await.is_none());
        assert!(live.execution.lock().await.is_none());
    }

    /// Sessions belong to the code they are about, so they are written inside
    /// the workspace rather than in the daemon's data directory — and the
    /// directory they land in keeps itself out of the project's own history.
    #[tokio::test]
    async fn a_session_is_written_inside_its_workspace_without_showing_up_in_it() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());

        sessions.store.save_meta(&meta()).unwrap();
        sessions
            .store
            .append_chat_items(None, "w1", "s1", &[item("a", "hi")])
            .unwrap();

        let home = workspace.path().join(".genethub");
        let session = home.join("sessions").join("s1");
        assert!(
            session.join("chat.jsonl").exists(),
            "the conversation is kept with the project it is about"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".gitignore")).unwrap(),
            "*\n",
            "a user's own `git status` must not fill up with session files"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Every level, not just the outermost: this lives in the user's own
            // folder, whose permissions are theirs to loosen.
            for directory in [&home, &home.join("sessions"), &session] {
                assert_eq!(
                    directory.metadata().unwrap().permissions().mode() & 0o777,
                    0o700,
                    "{} is readable by other local accounts",
                    directory.display()
                );
            }
        }
    }

    #[tokio::test]
    async fn another_build_of_genehub_finds_the_sessions_in_a_shared_project() {
        let workspace = tempfile::tempdir().unwrap();
        let beta = manager(workspace.path());
        beta.store.save_meta(&meta()).unwrap();
        beta.store
            .append_chat_items(None, "w1", "s1", &[item("a", "hi")])
            .unwrap();

        let written = std::fs::read_to_string(
            workspace
                .path()
                .join(".genethub/sessions/s1")
                .join("meta.json"),
        )
        .unwrap();
        assert!(
            !written.contains("workspaceId"),
            "an id minted by this installation means nothing to the next one: {written}"
        );
        assert!(
            written.contains(&format!("\"format\": {SESSION_FORMAT}")),
            "nothing says what shape this was written in: {written}"
        );

        // The other build knows the same folder under an id of its own: the id
        // is minted per installation, the folder is the durable fact.
        let release = SessionManager::new(
            {
                let homes = crate::session::WorkspaceHomes::default();
                homes.attach("w_other", workspace.path());
                Store::new(homes)
            },
            Arc::new(Registry::builtin_only()),
        );

        let listed = listed_sessions(&release, Some("w_other")).await;
        assert_eq!(
            listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["s1"],
            "a conversation stored in the project was invisible to the other build"
        );
        assert_eq!(
            release
                .history_snapshot("s1", None, None)
                .await
                .unwrap()
                .items
                .len(),
            1,
            "the other build listed the conversation but could not read it"
        );
    }

    #[tokio::test]
    async fn a_session_from_a_newer_build_is_listed_but_refused() {
        let workspace = tempfile::tempdir().unwrap();
        let sessions = manager(workspace.path());
        sessions.store.save_meta(&meta()).unwrap();

        let meta_path = workspace
            .path()
            .join(".genethub/sessions/s1")
            .join("meta.json");
        let written = SESSION_FORMAT + 1;
        std::fs::write(
            &meta_path,
            format!(r#"{{"format":{written},"title":"来自未来","whatIsThis":[1,2]}}"#),
        )
        .unwrap();

        let listed = listed_sessions(&sessions, None).await;
        let [session] = listed.as_slice() else {
            panic!("a conversation in the user's own folder vanished from the list: {listed:?}");
        };
        assert_eq!(session.title.as_deref(), Some("来自未来"));
        assert_eq!(
            session.unsupported,
            Some(genehub_proto::UnsupportedFormat {
                written,
                supported: SESSION_FORMAT,
            }),
            "the row gives the user no way to tell why it will not open"
        );

        let refused = sessions
            .history_snapshot("s1", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains(&written.to_string()),
            "reading a layout this build predates would show the wrong thing: {refused}"
        );
    }

    #[tokio::test]
    async fn builds_share_a_project_but_only_one_writes_each_session() {
        let workspace = tempfile::tempdir().unwrap();
        let holder = manager(workspace.path());
        holder.store.save_meta(&meta()).unwrap();

        let other = manager(workspace.path());
        let mut independent = meta();
        independent.id = "s2".into();
        independent.title = Some("independent".into());
        other.store.save_meta(&independent).unwrap();
        assert!(
            workspace
                .path()
                .join(".genethub/sessions/s2/meta.json")
                .is_file(),
            "another channel could not create or write an independent session"
        );

        let refused = other.store.save_meta(&meta()).unwrap_err().to_string();
        assert!(
            refused.contains(crate::channel::PRODUCT),
            "the second build must name who is writing the session: {refused}"
        );
        assert!(
            refused.contains("Fork from a completed turn"),
            "the refusal gives no continuation path: {refused}"
        );
        assert_eq!(
            listed_sessions(&other, None).await.len(),
            2,
            "losing the write lock must not hide the conversations"
        );

        drop(holder);
        // Claiming is retried on every write, so writing resumes on its own
        // rather than at the next restart. Given a moment, because a child
        // process spawned anywhere in this test binary briefly inherits the
        // descriptor the departing build was holding.
        let mut resumed = other.store.save_meta(&meta());
        for _ in 0..40 {
            if resumed.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            resumed = other.store.save_meta(&meta());
        }
        resumed.expect("the second build had to be restarted to write the session again");
    }

    #[tokio::test]
    async fn current_builds_do_not_double_write_with_a_legacy_workspace_owner() {
        let workspace = tempfile::tempdir().unwrap();
        let home = workspace.path().join(".genethub");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("owner"), "GeneHub Legacy\n").unwrap();
        let legacy = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join("owner.lock"))
            .unwrap();
        crate::fs_lock::try_lock_exclusive(&legacy, &home.join("owner.lock")).unwrap();

        let current = manager(workspace.path());
        let refused = current.store.save_meta(&meta()).unwrap_err().to_string();
        assert!(refused.contains("GeneHub Legacy"), "{refused}");
        assert!(refused.contains("upgrade"), "{refused}");

        drop(legacy);
        let mut resumed = current.store.save_meta(&meta());
        for _ in 0..40 {
            if resumed.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            resumed = current.store.save_meta(&meta());
        }
        resumed.expect("the current build had to restart after the legacy owner exited");
    }

    #[test]
    fn stale_runtime_choices_are_reconciled_before_agent_start() {
        let mut session = meta();
        session.model_id = Some("grok-4.6[effort=high,fast=false]".into());
        session.mode_id = Some("withdrawn-mode".into());
        session.effort_id = Some("withdrawn-effort".into());
        session.runtime_values.insert("fast".into(), "max".into());
        session
            .runtime_values
            .insert("withdrawn-axis".into(), "on".into());

        let mut catalog = Catalog {
            models: vec![genehub_proto::ModelInfo {
                id: "grok-4.6".into(),
                label: "Grok 4.6".into(),
                context_window: None,
                reasoning: true,
                efforts: vec!["medium".into(), "high".into()],
                input_modalities: None,
                supports_fast: true,
            }],
            modes: vec![genehub_proto::ModeInfo {
                id: "agent".into(),
                label: "Agent".into(),
                description: None,
            }],
            commands: Vec::new(),
            runtime_axes: Some(vec![genehub_proto::RuntimeAxisInfo {
                id: "fast".into(),
                label: "Fast".into(),
                description: None,
                values: vec![
                    genehub_proto::RuntimeAxisValue {
                        id: "standard".into(),
                        label: "标准".into(),
                        description: None,
                    },
                    genehub_proto::RuntimeAxisValue {
                        id: "fast".into(),
                        label: "快速".into(),
                        description: None,
                    },
                    genehub_proto::RuntimeAxisValue {
                        id: "max".into(),
                        label: "极速".into(),
                        description: None,
                    },
                ],
                default_value: Some("standard".into()),
            }]),
            default_model: Some("grok-4.6".into()),
            default_mode: Some("agent".into()),
            default_effort: Some("medium".into()),
        };

        assert!(normalize_runtime_selection(&mut session, &catalog));
        assert_eq!(session.model_id.as_deref(), Some("grok-4.6"));
        assert_eq!(session.mode_id.as_deref(), Some("agent"));
        assert_eq!(session.effort_id.as_deref(), Some("medium"));
        assert_eq!(
            session.runtime_values.get("fast").map(String::as_str),
            Some("max")
        );
        assert!(!session.runtime_values.contains_key("withdrawn-axis"));
        assert!(!normalize_runtime_selection(&mut session, &catalog));
        catalog.default_mode = Some("missing-default".into());
        session.mode_id = Some("withdrawn-other-mode".into());
        assert!(normalize_runtime_selection(&mut session, &catalog));
        assert_eq!(session.mode_id.as_deref(), Some("agent"));
    }

    #[test]
    fn a_catalog_probe_failure_does_not_erase_opaque_runtime_choices() {
        let mut session = meta();
        session.model_id = Some("agent-owned-model".into());
        session.effort_id = Some("agent-owned-effort".into());
        session.runtime_values.insert("fast".into(), "max".into());
        let before = session.clone();

        assert!(!normalize_runtime_selection(
            &mut session,
            &Catalog::default()
        ));
        assert_eq!(session.model_id, before.model_id);
        assert_eq!(session.effort_id, before.effort_id);
        assert_eq!(session.runtime_values, before.runtime_values);
    }

    #[tokio::test]
    async fn set_fast_validates_adapter_and_model_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(
            test_store(dir.path()),
            Arc::new(Registry::of(vec![Arc::new(Amnesiac)])),
        );
        let summary = sessions
            .create_durable(
                "w1",
                dir.path().to_path_buf(),
                test_target("amnesiac", None),
                None,
                None,
                CreationContext::default(),
            )
            .await
            .unwrap();

        // Amnesiac does not have set_fast capability
        let err = sessions
            .configure_runtime(
                &summary.id,
                SessionRuntimeChange::Fast { fast: true },
                &ProviderMap::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not support fast mode"));
    }

    #[tokio::test]
    async fn event_pump_records_agent_failure_without_the_runtime_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let live = Arc::new(Live::new(meta(), store.clone()));
        live.begin_round(None, "t", "u0").await.unwrap();
        let mut execution = claim_test_execution(&live).await;
        execution.turn_id = Some("t".into());
        execution.phase = ExecutionPhase::Running;
        execution.ready.send_replace(true);
        *live.execution.lock().await = Some(execution);
        let agent_events = LiveFeed::new(64);
        let (_, mut seen) = live.events.subscribe();
        let diagnostics = Arc::new(Diagnostics::new());
        let pump = tokio::spawn(pump_events(
            live,
            agent_events.subscribe().1,
            crate::processes::Processes::new(),
            diagnostics.clone(),
        ));

        agent_events
            .send(SessionEvent::TurnStarted {
                turn_id: "t".into(),
                started_at_ms: now_ms(),
            })
            .unwrap();
        agent_events
            .send(SessionEvent::TurnFailed {
                turn_id: "t".into(),
                error: genehub_proto::TurnError {
                    code: TurnErrorCode::RateLimited,
                    message: "secret prompt and provider response".into(),
                },
            })
            .unwrap();
        loop {
            if matches!(
                seen.recv().await.unwrap().event,
                SessionEvent::TurnFailed { .. }
            ) {
                break;
            }
        }

        let snapshot = diagnostics.snapshot(
            "test",
            &genehub_proto::HubStatus::Unpaired,
            &genehub_proto::RemoteAccess {
                relay_url: None,
                rendezvous_url: None,
                channels: None,
                online: false,
            },
        );
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(snapshot.events.iter().any(|event| {
            event.component == "agent"
                && event.operation == "turn"
                && event.outcome == "error"
                && event.code.as_deref() == Some("rateLimited")
        }));
        assert!(!encoded.contains("secret prompt"));
        pump.abort();
    }

    #[tokio::test]
    async fn turn_summary_records_starting_runtime_across_in_flight_model_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path());
        let mut session_meta = meta();
        session_meta.agent_id = "codex".into();
        session_meta.model_id = Some("model-a".into());
        let live = Arc::new(Live::new(session_meta, store.clone()));
        live.begin_round(None, "t1", "u0").await.unwrap();
        let mut execution = claim_test_execution(&live).await;
        execution.turn_id = Some("t1".into());
        execution.phase = ExecutionPhase::Running;
        execution.ready.send_replace(true);
        *live.execution.lock().await = Some(execution);

        let agent_events = LiveFeed::new(64);
        let (_, mut seen) = live.events.subscribe();
        let diagnostics = Arc::new(Diagnostics::new());

        let pump = tokio::spawn(pump_events(
            live.clone(),
            agent_events.subscribe().1,
            crate::processes::Processes::new(),
            diagnostics.clone(),
        ));

        // Start turn with model-a
        agent_events
            .send(SessionEvent::TurnStarted {
                turn_id: "t1".into(),
                started_at_ms: now_ms(),
            })
            .unwrap();

        loop {
            let update = seen.recv().await.unwrap();
            if matches!(update.event, SessionEvent::TurnStarted { .. }) {
                assert_eq!(
                    update
                        .turn_model_id
                        .as_ref()
                        .and_then(|model| model.as_deref()),
                    Some("model-a")
                );
                break;
            }
        }

        // While turn is running, model changes to model-b in live meta
        {
            let mut meta = live.meta.lock().await;
            meta.model_id = Some("model-b".into());
        }

        // Turn completes
        agent_events
            .send(SessionEvent::TurnCompleted {
                turn_id: "t1".into(),
                usage: Usage::default(),
                fork_checkpoint: None,
            })
            .unwrap();

        let turn_summary_stats;
        loop {
            let event = seen.recv().await.unwrap().event.clone();
            if let SessionEvent::Item {
                item: TimelineItem::TurnSummary { stats, .. },
                ..
            } = event
            {
                turn_summary_stats = stats;
                break;
            }
        }

        let stats = turn_summary_stats;
        assert_eq!(stats.turn_id, "t1");
        assert_eq!(stats.agent_id.as_deref(), Some("codex"));
        // Must be model-a from when the turn started, NOT model-b
        assert_eq!(stats.model_id.as_deref(), Some("model-a"));

        pump.abort();
    }
    #[tokio::test]
    async fn cross_agent_migration_keeps_session_and_replays_history_once() {
        let workspace = tempfile::tempdir().unwrap();
        let source_prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let source_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target_prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(workspace.path()),
            Arc::new(Registry::of(vec![
                Arc::new(ForkHarness {
                    id: "source",
                    native_fork: false,
                    prompts: source_prompts.clone(),
                    starts: source_starts.clone(),
                }),
                Arc::new(ForkHarness {
                    id: "target",
                    native_fork: false,
                    prompts: target_prompts.clone(),
                    starts: target_starts.clone(),
                }),
            ])),
        );
        let created = sessions
            .create_durable(
                "w1",
                workspace.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                Some((vec!["Flash".into()], Vec::new())),
                CreationContext::default(),
            )
            .await
            .unwrap();
        sessions
            .live(&created.id)
            .await
            .unwrap()
            .items
            .replace_all(timeline_rows(completed_turn(None)));
        {
            let live = sessions.live(&created.id).await.unwrap();
            let mut meta = live.meta.lock().await;
            meta.inbox.has_delivered = true;
            sessions.store.save_meta(&meta).unwrap();
        }

        let migrated = sessions
            .switch_agent_routed(
                &created.id,
                SessionAgentTarget {
                    agent_id: "target".into(),
                    model_id: Some("model".into()),
                    mode_id: None,
                    effort_id: None,
                    fast: None,
                    runtime_values: Default::default(),
                },
                &ProviderMap::new(),
                vec!["Pro".into()],
                Vec::new(),
            )
            .await
            .unwrap();

        assert_eq!(migrated.id, created.id);
        assert_eq!(migrated.agent_id, "target");
        let staged = sessions
            .store
            .load_seed("w1", &created.id)
            .unwrap()
            .expect("migration stages reconstructed history");
        assert_eq!(staged.state, ContextSeedState::Pending);
        assert_eq!(staged.target_agent_id.as_deref(), Some("target"));
        assert_eq!(staged.target_model_id.as_deref(), Some("model"));

        sessions
            .send(
                &created.id,
                "Continue the investigation".into(),
                Vec::new(),
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert!(source_starts.lock().unwrap().is_empty());
        assert!(source_prompts.lock().unwrap().is_empty());
        assert_eq!(target_starts.lock().unwrap().len(), 1);
        let target = target_prompts.lock().unwrap();
        assert_eq!(target.len(), 1);
        assert!(target[0].text.contains("Investigate the failing deploy"));
        assert!(target[0].text.contains("The health check path is stale"));
        assert!(target[0].text.contains("Continue the investigation"));
        drop(target);
        assert_eq!(
            sessions
                .store
                .load_seed("w1", &created.id)
                .unwrap()
                .expect("applied migration seed remains auditable")
                .state,
            ContextSeedState::Applied
        );
    }

    #[tokio::test]
    async fn same_agent_model_switch_replays_accepted_history_once() {
        let workspace = tempfile::tempdir().unwrap();
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sessions = SessionManager::new(
            test_store(workspace.path()),
            Arc::new(Registry::of(vec![Arc::new(ForkHarness {
                id: "source",
                native_fork: false,
                prompts: prompts.clone(),
                starts: starts.clone(),
            })])),
        );
        let created = sessions
            .create_durable(
                "w1",
                workspace.path().to_path_buf(),
                test_target("source", Some("model".into())),
                None,
                Some((vec!["Flash".into()], Vec::new())),
                CreationContext::default(),
            )
            .await
            .unwrap();
        let live = sessions.live(&created.id).await.unwrap();
        live.items.replace_all(timeline_rows(completed_turn(None)));
        {
            let mut meta = live.meta.lock().await;
            meta.inbox.has_delivered = true;
            sessions.store.save_meta(&meta).unwrap();
        }

        let migrated = sessions
            .switch_agent_routed(
                &created.id,
                SessionAgentTarget {
                    agent_id: "source".into(),
                    model_id: Some("model-alt".into()),
                    mode_id: None,
                    effort_id: None,
                    fast: None,
                    runtime_values: Default::default(),
                },
                &ProviderMap::new(),
                vec!["Pro".into()],
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(migrated.model_id.as_deref(), Some("model-alt"));

        sessions
            .send(
                &created.id,
                "Continue on the new model".into(),
                Vec::new(),
                &ProviderMap::new(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(starts.lock().unwrap().len(), 1);
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].text.contains("Investigate the failing deploy"));
        assert!(prompts[0].text.contains("Continue on the new model"));
        assert_eq!(
            sessions
                .store
                .load_seed("w1", &created.id)
                .unwrap()
                .unwrap()
                .state,
            ContextSeedState::Applied
        );
    }
}
