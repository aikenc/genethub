//! One script Agent's `serve` process, kept alive.
//!
//! Everything that is not specific to any Agent lives here and nowhere else:
//!
//! - one process per Agent, started lazily and restarted when it exits;
//! - one restart path for crashes, missed deadlines, reloads and resets —
//!   wait for no turn in flight (bounded), stop, start, `session.start` every
//!   live session again with its last `resume` value;
//! - a user override that keeps crashing is set aside for the built-in;
//! - an in-memory snapshot of what the script last said (state, job,
//!   requests) that every screen and the router read without waiting.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::adapter::registry::RegistryProjection;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::dataplane::live::LiveFeed;
use anyhow::{anyhow, Result};
use genehub_proto::{
    AgentActionInfo, AgentInfo, AgentJobInfo, AgentLiveEvent, AgentRequestOutcome,
    AgentRequestSummary, AgentSource, AgentUserRequest, Capabilities, Catalog, ProbeState,
    SessionEvent, SyncBatch, SyncOp, TurnError, TurnErrorCode, LIVE_METHOD,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::layout::{self, Layout, Manifest, Resolved};
use super::runtime::Runtime;
use super::{ScriptSession, SessionBinding};
use crate::adapter::stdio::{CallError, LogRing, Peer};
use crate::adapter::SessionConfig;
use crate::dataplane::file_table::FileTableAdapter;
use crate::os_process::Command;

const SHORT: Duration = Duration::from_secs(10);
// The session caller waits eight seconds; the host must own expiry and restart
// before that caller can abandon its wait. Reuse this bound for every close.
pub(super) const CLOSE: Duration = Duration::from_secs(5);
/// Bounded well inside the time the host gives this daemon to exit.
const SHUTDOWN: Duration = Duration::from_secs(3);
/// How long a reload waits for a running turn before restarting anyway.
const IDLE_WAIT: Duration = Duration::from_secs(30);
const CRASH_WINDOW: Duration = Duration::from_secs(5 * 60);
const CRASHES_BEFORE_FALLBACK: usize = 3;
/// Consecutive failed starts retried without anyone asking.
const AUTOMATIC_RESTARTS: u32 = 5;
const JOB_LOG_LINES: usize = 20;
const TEST_BUDGET: Duration = Duration::from_secs(25);
const TEST_OUTPUT_LIMIT: usize = 64 * 1024;
/// What a script may put on screen, per field. Longer text is cut; a request
/// over these bounds is refused. A script must not be able to make the
/// workbench draw (or a QR encoder try to fit) something unbounded.
const TEXT_LIMIT: usize = 2048;
const LABEL_LIMIT: usize = 200;
const QR_LIMIT: usize = 1024;
const REQUEST_ITEMS_LIMIT: usize = 8;
const OPEN_REQUESTS_LIMIT: usize = 8;
const ACTIONS_LIMIT: usize = 12;
const EVENT_CAPACITY: usize = 1024;

/// What the daemon passes every script, whatever the Agent.
#[derive(Clone)]
pub struct HostEnv {
    pub channel: String,
    pub front_door_cli: Option<std::path::PathBuf>,
    pub state: Arc<OnceLock<Weak<crate::state::AppState>>>,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PendingAction {
    request: AgentUserRequest,
    job: String,
    action: String,
    step: String,
    /// Preparation is committed before the script unwinds. Only a confirmed
    /// stop may become a Human card. Older post-stop records default to true.
    #[serde(default = "already_stopped")]
    stopped: bool,
    /// Bound to the loaded adapter and SDK, never supplied by the script.
    #[serde(default)]
    revision: Option<String>,
    /// Saved before dispatch. On recovery an uncertain operation must be
    /// inspected, never automatically replayed (in particular secret answers
    /// cannot be recovered from this record).
    #[serde(default)]
    claimed: bool,
    /// Ordinary answers survive an uncertain dispatch. Secret fields are
    /// removed before writing; they must be entered again for a new action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision: Option<AgentRequestOutcome>,
}

type PendingActions = BTreeMap<String, PendingAction>;
#[derive(Clone)]
pub(crate) enum RequestRow {
    Live(AgentUserRequest),
    Durable(PendingAction),
}

impl RequestRow {
    pub(crate) fn visible(&self) -> Option<&AgentUserRequest> {
        match self {
            Self::Live(request) => Some(request),
            Self::Durable(saved) if saved.stopped && !saved.claimed => Some(&saved.request),
            Self::Durable(_) => None,
        }
    }
}

fn already_stopped() -> bool {
    true
}

// The daemon owns lifecycle and jobs; the last child report fills the
// presentation fields of the same agent row.
struct HostState {
    agent: AgentInfo,
    reported: bool,
    report_version: Option<String>,
    running_revision: Option<String>,
    /// Why the script is not running, in the daemon's words.
    problem: Option<String>,
    starting: bool,
    pending_load_failed: bool,
    crashes: VecDeque<Instant>,
    /// Consecutive failed starts. Automatic retries stop after a few; the
    /// next explicit use (a list refresh, a send, a reload) tries again.
    failures: u32,
    /// No implicit start before this moment (crash backoff).
    retry_after: Option<Instant>,
    override_disabled: bool,
    /// A `reload` that found an invalid directory. Shown, but the process
    /// that was already running keeps serving and stays ready.
    reload_error: Option<String>,
    /// The last start failed before the script ran (no Python). Not the
    /// script's fault, so it never sets a local override aside.
    runtime_failed: bool,
    /// The job a person (or a CLI caller) started with `agent.action`.
    foreground_job: Option<String>,
}

pub struct AgentHost {
    pub id: String,
    layout: Layout,
    runtime: Arc<Runtime>,
    env: HostEnv,
    projection: Arc<RegistryProjection>,
    state: std::sync::Mutex<HostState>,
    peer: std::sync::Mutex<Option<(u64, Arc<Peer>)>>,
    control: Mutex<()>,
    actions: Mutex<()>,
    generation: AtomicU64,
    /// Set while the daemon itself is stopping the process, so that exit is
    /// not counted as a crash.
    stopping: AtomicBool,
    /// Set once the daemon is going away: nothing starts again.
    closed: AtomicBool,
    sessions: std::sync::Mutex<HashMap<String, Weak<ScriptSession>>>,
    logs: Arc<LogRing>,
    me: Weak<AgentHost>,
}

impl AgentHost {
    pub(crate) fn new(
        id: String,
        layout: Layout,
        runtime: Arc<Runtime>,
        env: HostEnv,
        projection: Arc<RegistryProjection>,
    ) -> Arc<Self> {
        let host = Arc::new_cyclic(|me| AgentHost {
            state: std::sync::Mutex::new(HostState::new(&id)),
            id,
            layout,
            runtime,
            env,
            projection,
            peer: std::sync::Mutex::new(None),
            control: Mutex::new(()),
            actions: Mutex::new(()),
            generation: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            sessions: std::sync::Mutex::new(HashMap::new()),
            logs: Arc::new(LogRing::default()),
            me: me.clone(),
        });
        host.rescan();
        host.restore_pending(&mut host.state.lock().expect("never poisoned"));
        host
    }

    fn arc(&self) -> Option<Arc<AgentHost>> {
        self.me.upgrade()
    }

    fn pending_path(&self) -> std::path::PathBuf {
        self.layout
            .root()
            .join("pending")
            .join(format!("{}.json", self.id))
    }

    fn restore_pending(&self, snapshot: &mut HostState) {
        let loaded = FileTableAdapter(&self.pending_path())
            .read_bounded::<PendingActions>(2 * 1024 * 1024)
            .and_then(|actions| {
                let actions = actions.unwrap_or_default();
                anyhow::ensure!(
                    actions.len() <= 64
                        && actions.iter().all(|(id, saved)| {
                            id == &saved.request.id
                                && saved.request.agent_id == self.id
                                && request_within_bounds(&saved.request).is_ok()
                                && saved.request.display.is_empty()
                                && [&saved.job, &saved.action, &saved.step].iter().all(|s| {
                                    !s.trim().is_empty() && s.chars().count() <= LABEL_LIMIT
                                })
                                && (saved.claimed || saved.decision.is_none())
                        }),
                    "invalid saved continuation"
                );
                Ok(actions)
            });
        match loaded {
            Ok(actions) => {
                snapshot.pending_load_failed = false;
                if let Some(saved) = actions.values().next_back() {
                    snapshot.foreground_job = Some(saved.job.clone());
                    snapshot.agent.job = Some(AgentJobInfo {
                        id: saved.job.clone(),
                        action: Some(saved.action.clone()),
                        phase: Some(
                            if saved.claimed || !saved.stopped {
                                "unknown"
                            } else {
                                "waiting"
                            }
                            .into(),
                        ),
                        message: Some(
                            if !saved.stopped {
                                "停止阶段被中断，请先核查进程；待答记录已保留"
                            } else if saved.claimed {
                                "执行结果未知，请核查 Agent 状态后重新发起动作"
                            } else {
                                "已停止执行，等待用户答复"
                            }
                            .into(),
                        ),
                        percent: None,
                        log_tail: vec![],
                        done: saved.claimed || !saved.stopped,
                        error: (saved.claimed || !saved.stopped)
                            .then(|| "重启前的操作结果未知，不会自动重放".into()),
                    });
                }
                self.install_pending(&self.pending_actions(), actions);
            }
            Err(_) => {
                snapshot.pending_load_failed = true;
                snapshot.problem =
                    Some("无法读取待答事项；请检查 agents/pending，原记录已保留".into());
            }
        }
    }

    /// Reads which directory wins and its manifest, without starting
    /// anything. A broken manifest becomes the problem shown on screen.
    fn rescan(&self) -> Option<(Resolved, Manifest)> {
        let mut snapshot = self.state.lock().expect("never poisoned");
        let resolved = self.layout.resolve(&self.id, snapshot.override_disabled);
        snapshot.agent.source = resolved.as_ref().map(|resolved| resolved.source);
        snapshot.agent.dir = resolved.as_ref().map(|resolved| {
            crate::guest_paths::host_path(&resolved.dir)
                .to_string_lossy()
                .into_owned()
        });
        let Some(resolved) = resolved else {
            snapshot.problem = Some("这个 Agent 的目录不存在".into());
            return None;
        };
        snapshot.agent.override_stale = (resolved.source == AgentSource::Override
            && self.layout.override_stale(&self.id))
        .then_some(true);
        match layout::read_manifest(&resolved.dir) {
            Ok(manifest) => {
                snapshot.agent.label = manifest.label.clone();
                snapshot.agent.icon = layout::icon_data_url(&resolved.dir, &manifest);
                snapshot.agent.description = manifest.description.clone();
                Some((resolved, manifest))
            }
            Err(error) => {
                snapshot.problem = Some(format!("{error:#}"));
                None
            }
        }
    }

    // -- what screens read ---------------------------------------------------

    pub fn label(&self) -> String {
        self.state
            .lock()
            .expect("never poisoned")
            .agent
            .label
            .clone()
    }

    pub fn capabilities(&self) -> Capabilities {
        self.state
            .lock()
            .expect("never poisoned")
            .agent
            .capabilities
            .clone()
    }

    pub fn ready(&self) -> bool {
        let state = self.state.lock().expect("never poisoned");
        state.problem.is_none() && matches!(state.agent.probe, ProbeState::Ready)
    }

    pub fn catalog(&self) -> Catalog {
        self.state
            .lock()
            .expect("never poisoned")
            .agent
            .catalog
            .clone()
    }

    pub fn info(&self, requests: Vec<AgentRequestSummary>) -> AgentInfo {
        let state = self.state.lock().expect("never poisoned");
        let mut agent = state.agent.clone();
        let reported_ready = matches!(agent.probe, ProbeState::Ready);
        agent.message = state
            .pending_load_failed
            .then(|| "无法读取待答事项；原记录已保留，修复后重新加载".into())
            .or_else(|| state.problem.clone())
            .or_else(|| state.reload_error.clone())
            .or_else(|| {
                (state.override_disabled && reported_ready)
                    .then(|| "本地修改版本连续启动失败，正在使用内置版本".into())
            })
            .or(agent.message)
            .or_else(|| (state.starting || !state.reported).then(|| "正在启动".into()));
        if !reported_ready || state.pending_load_failed || state.problem.is_some() {
            agent.probe = ProbeState::Unavailable {
                reason: agent.message.clone().unwrap_or_default(),
            };
        }
        agent.pending_requests = Some(requests);
        agent
    }

    fn request_key(&self, id: &str) -> (String, String) {
        (self.id.clone(), id.to_owned())
    }

    fn requests<T>(&self, read: impl FnOnce(&mut dyn Iterator<Item = &RequestRow>) -> T) -> T {
        self.projection.requests.read(|rows| {
            read(&mut rows.ordered().filter(|row| match row {
                RequestRow::Live(request) => request.agent_id == self.id,
                RequestRow::Durable(saved) => saved.request.agent_id == self.id,
            }))
        })
    }

    fn pending_actions(&self) -> PendingActions {
        self.requests(|rows| {
            rows.filter_map(|row| match row {
                RequestRow::Durable(saved) => Some((saved.request.id.clone(), saved.clone())),
                RequestRow::Live(_) => None,
            })
            .collect()
        })
    }

    // The caller serializes changes under HostState and publishes one confirmed view.
    fn install_pending(&self, before: &PendingActions, after: PendingActions) {
        for id in before.keys().filter(|id| !after.contains_key(*id)) {
            self.projection.requests.remove(self.request_key(id));
        }
        for (id, saved) in after {
            if before.get(&id) != Some(&saved) {
                self.projection
                    .requests
                    .append(self.request_key(&id), RequestRow::Durable(saved));
            }
        }
    }

    fn confirm_pending(&self, before: &PendingActions, after: PendingActions) -> Result<()> {
        FileTableAdapter(&self.pending_path()).replace(&after, false)?;
        self.install_pending(before, after);
        Ok(())
    }

    fn remove_live(&self, id: &str) -> Option<AgentUserRequest> {
        let key = self.request_key(id);
        if !matches!(
            self.projection.requests.get(&key),
            Some(RequestRow::Live(_))
        ) {
            return None;
        }
        match self.projection.requests.remove(key) {
            Some(RequestRow::Live(request)) => Some(request),
            _ => None,
        }
    }

    pub fn logs(&self, count: usize) -> Vec<String> {
        self.logs.tail(count)
    }

    // -- process lifecycle ---------------------------------------------------

    /// Whether the script process is up right now.
    pub fn running(&self) -> bool {
        self.current_peer().is_some()
    }

    fn current_peer(&self) -> Option<Arc<Peer>> {
        self.peer
            .lock()
            .expect("never poisoned")
            .as_ref()
            .map(|(_, peer)| peer.clone())
    }

    /// Waits until the host's snapshot says something, so a caller that reads it never sees an empty one.
    ///
    /// A script Agent finishes its `initialize` handshake before it sends the first `state` frame, and
    /// between those two moments every non-blocking read reports it as "正在启动" — which is how a route
    /// lookup right after a daemon restart ends up as `agentTagRouteUnavailable`. Settled hosts return
    /// without touching the runtime at all.
    pub async fn ensure_settled(&self, budget: Duration) {
        if self.settled() {
            return;
        }
        let mut changes = self.projection.view.subscribe();
        if self.ensure_running().await.is_ok() {
            let _ = tokio::time::timeout(budget, async {
                while !self.settled() && changes.changed().await.is_ok() {}
            })
            .await;
        }
    }

    fn settled(&self) -> bool {
        let snapshot = self.state.lock().expect("never poisoned");
        snapshot.reported || snapshot.problem.is_some()
    }

    /// Starts the process if it is not running. Concurrent callers wait for
    /// the same start.
    async fn ensure_running(&self) -> Result<Arc<Peer>> {
        if let Some(peer) = self.current_peer() {
            return Ok(peer);
        }
        let _guard = self.control.lock().await;
        if let Some(peer) = self.current_peer() {
            return Ok(peer);
        }
        {
            // Inside the backoff window every caller gets the last failure
            // instead of another start: a broken script must not be started
            // once per list refresh, send and warm-up.
            let snapshot = self.state.lock().expect("never poisoned");
            if snapshot.retry_after.is_some_and(|at| Instant::now() < at) {
                anyhow::bail!(snapshot
                    .problem
                    .clone()
                    .unwrap_or_else(|| "Agent 脚本正在重试启动".into()));
            }
        }
        self.start_locked().await
    }

    async fn start_locked(&self) -> Result<Arc<Peer>> {
        let Some(host) = self.arc() else {
            anyhow::bail!("the registry is shutting down");
        };
        if self.closed.load(Ordering::SeqCst) {
            anyhow::bail!("GeneHub 正在退出");
        }
        // A start is the daemon wanting the process again; an earlier stop
        // that never got as far as a new process must not mute the crash
        // handling of this one.
        self.stopping.store(false, Ordering::SeqCst);
        self.state.lock().expect("never poisoned").starting = true;
        self.projection.view.invalidate();
        let result = self.spawn_and_initialize(&host).await;
        {
            let mut snapshot = self.state.lock().expect("never poisoned");
            snapshot.starting = false;
            match &result {
                Ok(_) => {
                    snapshot.problem = None;
                    snapshot.reload_error = None;
                    snapshot.failures = 0;
                    snapshot.retry_after = None;
                }
                Err(error) => snapshot.problem = Some(format!("{error:#}")),
            }
        }
        self.projection.view.invalidate();
        if result.is_err() {
            self.record_crash();
        }
        result
    }

    async fn spawn_and_initialize(&self, host: &Arc<AgentHost>) -> Result<Arc<Peer>> {
        let (resolved, _manifest) = self
            .rescan()
            .ok_or_else(|| anyhow!(self.problem_or("Agent 目录无效")))?;

        let python = match self.runtime.python() {
            Ok(python) => python,
            Err(error) => {
                self.logs.push(format!("[daemon] {error:#}"));
                self.state.lock().expect("never poisoned").runtime_failed = true;
                return Err(error);
            }
        };

        let state_dir = self.layout.state_dir(&self.id);
        std::fs::create_dir_all(&state_dir)?;
        let _ = crate::config::restrict_to_owner(&state_dir);
        let revision = layout::script_revision(&resolved.dir, &self.layout.sdk_dir()).ok();
        {
            let mut state = self.state.lock().expect("never poisoned");
            state.running_revision = revision;
        }
        let mut command = self.agent_command(&python, &resolved.dir, &state_dir, "serve");
        crate::adapter::apply_process_identity(&mut command);
        if let Some(cli) = &self.env.front_door_cli {
            command.env("GENEHUB_CLI", cli);
        }
        let initialize = json!({
            "protocol": layout::PROTOCOL,
            "syncState": true,
            "agentId": self.id,
            "channel": self.env.channel,
            "os": host_os(),
            // The guest only knows it is wasm32; the script asks its own
            // interpreter when this is null.
            "arch": (!cfg!(target_family = "wasm")).then_some(std::env::consts::ARCH),
            "agentDir": crate::guest_paths::host_path(&resolved.dir),
            "sdkDir": crate::guest_paths::host_path(&self.layout.sdk_dir()),
            "stateDir": crate::guest_paths::host_path(&state_dir),
            "frontDoorCli": self.env.front_door_cli,
        });
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.lock().expect("never poisoned").report_version = None;
        let observer = Arc::downgrade(host);
        let peer = Peer::launch(
            command,
            format!("agent:{}", self.id),
            self.logs.clone(),
            initialize,
            |reply| {
                let protocol = reply.get("protocol").and_then(Value::as_u64);
                anyhow::ensure!(
                    protocol == Some(layout::PROTOCOL as u64),
                    "Agent 脚本说的是协议 {:?}，这个 GeneHub 只支持 {}",
                    protocol,
                    layout::PROTOCOL
                );
                Ok(())
            },
            {
                let observer = observer.clone();
                move |method, params, origin| {
                    if let Some(host) = observer.upgrade() {
                        if host.generation.load(Ordering::SeqCst) == generation {
                            host.on_notification(method, params, origin);
                        }
                    }
                }
            },
        )
        .await?;
        let published = {
            let mut current = self.peer.lock().expect("never poisoned");
            let publish = !self.closed.load(Ordering::SeqCst);
            if publish {
                *current = Some((generation, peer.clone()));
            }
            publish
        };
        if !published {
            peer.kill().await;
            anyhow::bail!("GeneHub 正在退出");
        }
        // The watch retains EOF while the coordinator installs the generation.
        let exited = peer.exited();
        tokio::spawn(async move {
            exited.await;
            if let Some(host) = observer.upgrade() {
                host.on_exit(generation).await;
            }
        });
        if resolved.source == AgentSource::Override {
            self.layout.note_override_base(&self.id);
        }

        for link in self.live_sessions() {
            if !link.update(|binding| binding.started.is_some()) {
                continue;
            }
            let peer = peer.clone();
            let host = host.clone();
            tokio::spawn(async move {
                if let Err(error) = host.start_session(&link, &peer).await {
                    host.logs.push(format!("[daemon] 重启后接回会话 {} 失败：{error}", link.id));
                }
            });
        }
        Ok(peer)
    }

    fn problem_or(&self, fallback: &str) -> String {
        self.state
            .lock()
            .expect("never poisoned")
            .problem
            .clone()
            .unwrap_or_else(|| fallback.to_string())
    }

    fn record_crash(&self) {
        let fall_back = {
            let mut snapshot = self.state.lock().expect("never poisoned");
            let now = Instant::now();
            if !std::mem::take(&mut snapshot.runtime_failed) {
                snapshot.crashes.push_back(now);
            }
            snapshot.failures = snapshot.failures.saturating_add(1);
            while snapshot
                .crashes
                .front()
                .is_some_and(|at| now.duration_since(*at) > CRASH_WINDOW)
            {
                snapshot.crashes.pop_front();
            }
            let overriding = snapshot.agent.source == Some(AgentSource::Override);
            if overriding
                && !snapshot.override_disabled
                && snapshot.crashes.len() >= CRASHES_BEFORE_FALLBACK
            {
                snapshot.override_disabled = true;
                snapshot.crashes.clear();
                true
            } else {
                false
            }
        };
        if fall_back {
            self.logs.push(
                "[daemon] 本地修改版本连续启动失败，已临时退回内置版本；修好后执行 genet agent reload".into(),
            );
        }
        self.schedule_restart();
    }

    fn schedule_restart(&self) {
        let Some(host) = self.arc() else { return };
        let (delay, give_up) = {
            let mut snapshot = self.state.lock().expect("never poisoned");
            let attempts = snapshot.failures.min(6);
            let delay = Duration::from_secs(1u64 << attempts).min(Duration::from_secs(60));
            snapshot.retry_after = Some(Instant::now() + delay);
            (delay, snapshot.failures >= AUTOMATIC_RESTARTS)
        };
        if give_up {
            // Keep the reason on screen; the next explicit use after the
            // backoff tries again. An unwatched daemon must not keep running
            // an install script against the network forever.
            return;
        }
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if host.stopping.load(Ordering::SeqCst)
                || host.closed.load(Ordering::SeqCst)
                || host.current_peer().is_some()
            {
                return;
            }
            let _ = host.ensure_running().await;
        });
    }

    /// The process that became live as `generation` is gone.
    async fn on_exit(&self, generation: u64) {
        // Startup publishes under this same control lock. EOF after initialize
        // therefore cannot be lost between the handshake and installation.
        let _guard = self.control.lock().await;
        let peer = {
            let mut current = self.peer.lock().expect("never poisoned");
            if !current
                .as_ref()
                .is_some_and(|(live, _)| *live == generation)
            {
                return;
            }
            current.take().expect("current Agent process").1
        };
        let ending = peer.reap().await;
        // A stop the platform asked for ends in its own SIGTERM; that is
        // recorded in `stopping` before it is sent, and is not "external".
        let ours = self.stopping.load(Ordering::SeqCst);
        let mut why = match ending {
            Some(ending) if ending.by_signal() && !ours => ending.describe("Agent 脚本"),
            Some(crate::adapter::Ending::Code(code)) if code != 0 => {
                format!("Agent 脚本退出了（退出码 {code}）")
            }
            _ => "Agent 脚本退出了".into(),
        };
        self.logs.append_tail(&mut why, 5);
        self.process_gone(&why);
        if self.stopping.load(Ordering::SeqCst) {
            self.projection.view.invalidate();
            return;
        }
        self.state.lock().expect("never poisoned").problem = Some(why);
        self.projection.view.invalidate();
        self.record_crash();
    }

    /// Everything that lived in a process that no longer exists: its turns
    /// fail, its requests close, a job it was running ends.
    fn process_gone(&self, why: &str) {
        for link in self.live_sessions() {
            if let Some(turn_id) = link.update(|binding| binding.turn.take()) {
                let _ = link.events.send(SessionEvent::TurnFailed {
                    turn_id,
                    error: TurnError {
                        code: TurnErrorCode::AgentCrashed,
                        message: why.to_string(),
                    },
                });
            }
        }
        let mut snapshot = self.state.lock().expect("never poisoned");
        self.projection.view.confirm_observation(|| {
            let (unconfirmed_stop, live) = self.requests(|rows| {
                let mut unconfirmed_stop = false;
                let mut live = Vec::new();
                for row in rows {
                    match row {
                        RequestRow::Live(request) => live.push(request.id.clone()),
                        RequestRow::Durable(saved) => {
                            unconfirmed_stop |= !saved.stopped && !saved.claimed
                        }
                    }
                }
                (unconfirmed_stop, live)
            });
            if let Some(job) = snapshot
                .agent
                .job
                .as_mut()
                .filter(|job| !job.done && job.phase.as_deref() != Some("waiting"))
            {
                job.done = true;
                job.error.get_or_insert_with(|| why.to_string());
                if unconfirmed_stop {
                    job.phase = Some("unknown".into());
                    job.message = Some("停止阶段被中断，待答记录已保留；请先核查进程".into());
                }
            }
            for id in &live {
                self.projection.requests.remove(self.request_key(id));
            }
            !live.is_empty()
        });
    }

    /// The one restart path for reload and reset.
    async fn restart(&self) -> Result<()> {
        let _guard = self.control.lock().await;
        let deadline = Instant::now() + IDLE_WAIT;
        while self
            .live_sessions()
            .iter()
            .any(|link| link.update(|binding| binding.turn.is_some()))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        self.stop_locked().await;
        {
            let mut snapshot = self.state.lock().expect("never poisoned");
            snapshot.crashes.clear();
            snapshot.failures = 0;
            snapshot.retry_after = None;
            snapshot.override_disabled = false;
            snapshot.problem = None;
            snapshot.reload_error = None;
            snapshot.announce(None);
        }
        self.start_locked().await.map(|_| ())
    }

    async fn stop_locked(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let peer = self.peer.lock().expect("never poisoned").take();
        if let Some((_, peer)) = peer {
            let _ = peer.call("shutdown", json!({}), SHUTDOWN).await;
            peer.kill().await;
            // Known gone now; its exit notification may arrive after a new
            // process is already serving.
            self.process_gone("Agent 脚本已重启");
        }
    }

    /// Stops for good, e.g. when the daemon reloads.
    pub async fn shutdown(&self) {
        // Never waits for the control lock: a start in progress (a Python
        // install, a hung `initialize`) must not keep the daemon from
        // exiting; a start that finishes afterwards sees `closed` and kills
        // what it started.
        self.closed.store(true, Ordering::SeqCst);
        self.stop_locked().await;
    }

    /// Re-reads the directory. An invalid manifest is reported and the
    /// running process is left alone.
    pub async fn reload(&self) -> Result<()> {
        let Some(resolved) = self.layout.resolve(&self.id, false) else {
            // Deleting `user/<id>` of an Agent that only exists there is how it
            // is disabled: stop it and say why.
            let _guard = self.control.lock().await;
            self.stop_locked().await;
            {
                let mut snapshot = self.state.lock().expect("never poisoned");
                snapshot.problem = Some("这个 Agent 的目录已删除，已停用".into());
                snapshot.announce(None);
                snapshot.agent.source = None;
                snapshot.agent.dir = None;
            }
            self.projection.view.invalidate();
            return Ok(());
        };
        if let Err(error) = layout::read_manifest(&resolved.dir) {
            let message = format!("修改没有生效：{error:#}");
            self.state.lock().expect("never poisoned").reload_error = Some(message.clone());
            self.projection.view.invalidate();
            anyhow::bail!(message);
        }
        {
            let mut snapshot = self.state.lock().expect("never poisoned");
            if snapshot.pending_load_failed {
                self.projection.view.confirm_observation(|| {
                    self.restore_pending(&mut snapshot);
                    true
                });
            }
        }
        self.restart().await
    }

    pub async fn reset(&self) -> Result<()> {
        if !self.layout.has_builtin(&self.id) {
            anyhow::bail!("{} 没有内置版本，不能恢复内置", self.id);
        }
        self.layout.reset(&self.id)?;
        self.restart().await
    }

    // -- calls -----------------------------------------------------------------

    /// One request with a deadline. A missed deadline restarts the process:
    /// the script stopped answering, and every other session of this Agent
    /// shares that process.
    pub async fn call(&self, method: &str, params: Value, deadline: Duration) -> Result<Value> {
        // The deadline and the restart it triggers belong to the host, not to
        // whoever asked: a caller with a shorter budget of its own (the
        // session layer gives interrupt three seconds) drops this future, and
        // a deaf script must still be restarted when its own deadline passes.
        let host = self
            .arc()
            .ok_or_else(|| anyhow!("the registry is shutting down"))?;
        let method = method.to_string();
        tokio::spawn(async move { host.call_owned(&method, params, deadline).await })
            .await
            .map_err(|error| anyhow!("Agent 调用意外中止：{error}"))?
    }

    async fn call_owned(&self, method: &str, params: Value, mut deadline: Duration) -> Result<Value> {
        if method == "session.close" {
            return match self.current_peer() {
                Some(peer) => self
                    .call_on(peer, method, params, deadline, || Ok(()))
                    .await,
                None => Ok(json!({})),
            };
        }
        let peer = self.ensure_running().await?;
        if method.starts_with("session.") {
            let link = params["sessionId"]
                .as_str()
                .and_then(|id| self.session(id))
                .ok_or_else(|| anyhow!("Agent 会话已关闭"))?;
            if !link.started_on(&peer) {
                let until = tokio::time::Instant::now() + deadline;
                let process = peer.clone();
                let host = link.host.clone();
                // The attachment stays owned when this request runs out of time.
                let startup = tokio::spawn(async move { host.start_session(&link, &process).await });
                let result = tokio::time::timeout_at(until, startup)
                    .await
                    .map_err(|_| anyhow!("Agent 会话尚未恢复"))?;
                result??;
                deadline = until.saturating_duration_since(tokio::time::Instant::now());
                anyhow::ensure!(!deadline.is_zero(), "Agent 会话尚未恢复");
            }
        }
        if method == "action.resume" {
            // Starting may fall back to another adapter. Bind the dispatch to
            // the process we will actually call, as well as the on-disk code.
            let expected = params
                .get("revision")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("恢复执行缺少适配器修订"))?;
            {
                let snapshot = self.state.lock().expect("never poisoned");
                let resolved = self
                    .layout
                    .resolve(&self.id, snapshot.override_disabled)
                    .ok_or_else(|| anyhow!("恢复执行的适配器目录已改变"))?;
                anyhow::ensure!(
                    snapshot.running_revision.as_deref() == Some(expected)
                        && layout::script_revision(&resolved.dir, &self.layout.sdk_dir())?
                            == expected,
                    "恢复执行的适配器或 SDK 修订已改变；不会派发答案"
                );
            }
            anyhow::ensure!(
                self.current_peer()
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, &peer)),
                "恢复执行的进程已改变；不会派发答案"
            );
        }
        self.call_on(peer, method, params, deadline, || Ok(())).await
    }

    async fn call_on(
        &self,
        peer: Arc<Peer>,
        method: &str,
        params: Value,
        deadline: Duration,
        admit: impl FnOnce() -> Result<(), CallError>,
    ) -> Result<Value> {
        match peer.call_if(method, params, deadline, admit).await {
            Ok(value) => Ok(value),
            Err(CallError::Timeout) => {
                self.logs.push(format!(
                    "[daemon] {method} 在 {} 秒内没有回应，重启 Agent 脚本",
                    deadline.as_secs()
                ));
                if let Some(host) = self.arc() {
                    tokio::spawn(async move {
                        let _guard = host.control.lock().await;
                        let still_current = host
                            .peer
                            .lock()
                            .expect("never poisoned")
                            .as_ref()
                            .is_some_and(|(_, live)| Arc::ptr_eq(live, &peer));
                        if still_current {
                            // The exit that follows is handled like any crash:
                            // turns failed, restart with backoff.
                            peer.kill().await;
                        }
                    });
                }
                Err(anyhow!("Agent 脚本{}", CallError::Timeout))
            }
            Err(error) => Err(anyhow!("{error}")),
        }
    }

    /// Asks the script to look again. Never waits for the answer: the new
    /// state arrives as a notification.
    pub fn refresh(&self) {
        let Some(host) = self.arc() else { return };
        tokio::spawn(async move {
            let _ = host.call("refresh", json!({}), SHORT).await;
        });
    }

    /// Starts the process in the background, for the list to fill in.
    pub fn warm(&self) {
        let Some(host) = self.arc() else { return };
        tokio::spawn(async move {
            let _ = host.ensure_running().await;
        });
    }

    pub async fn run_action(&self, action: &str) -> Result<String> {
        let _one_action = self.actions.lock().await;
        {
            let snapshot = self.state.lock().expect("never poisoned");
            anyhow::ensure!(
                !snapshot.pending_load_failed,
                "无法读取原待答记录；修复前不会覆盖它"
            );
            if let Some(saved) = self.pending_actions().into_values().find(|p| !p.claimed) {
                anyhow::ensure!(
                    saved.stopped,
                    "停止阶段未确认；请先核查进程和 agents/pending 记录，不会重复执行"
                );
                if saved.action == action {
                    return Ok(saved.job.clone());
                }
                anyhow::bail!("请先回答或取消现有的待答事项");
            }
            if let Some(job) =
                snapshot.agent.job.as_ref().filter(|j| {
                    !j.done && snapshot.foreground_job.as_deref() == Some(j.id.as_str())
                })
            {
                if job.action.as_deref() == Some(action) {
                    return Ok(job.id.clone());
                }
                anyhow::bail!("已有动作正在执行");
            }
        }
        let declared = {
            let snapshot = self.state.lock().expect("never poisoned");
            snapshot
                .agent
                .actions
                .as_ref()
                .is_some_and(|actions| actions.iter().any(|known| known.id == action))
        };
        if !declared {
            anyhow::bail!("{} 现在没有名为 {action} 的动作", self.id);
        }
        let reply = self
            .call("action.run", json!({ "action": action }), SHORT)
            .await?;
        let job = reply
            .get("job")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.state.lock().expect("never poisoned").foreground_job = Some(job.clone());
        if !job.is_empty() {
            // On screen from the moment it is accepted, not from its first
            // progress line: an install waiting for its confirmation is
            // still a job the person started.
            self.on_job(&json!({ "job": job, "action": action }));
        }
        Ok(job)
    }

    pub async fn answer(&self, request_id: &str, outcome: AgentRequestOutcome) -> Result<()> {
        // A durable request belongs to the daemon, not to an in-memory
        // Future in whichever script generation happened to open it.
        enum AnswerTarget {
            Canceled,
            Resume(PendingAction),
            Live(AgentUserRequest),
        }
        let target = {
            let mut snapshot = self.state.lock().expect("never poisoned");
            self.projection.view.confirm_change(|| {
                let previous = self.pending_actions();
                let Some(saved) = previous.get(request_id) else {
                    let request = self.remove_live(request_id)
                        .ok_or_else(|| anyhow!("这个请求已经结束了"))?;
                    return Ok((AnswerTarget::Live(request), true));
                };
                anyhow::ensure!(saved.stopped, "停止阶段尚未确认，不能派发答案");
                anyhow::ensure!(!saved.claimed, "这个请求已经结束了");
                validate_answer(&saved.request, &outcome)?;
                let current = self.layout.resolve(&self.id, snapshot.override_disabled).and_then(|resolved| {
                    layout::script_revision(&resolved.dir, &self.layout.sdk_dir()).ok()
                });
                let mut actions = previous.clone();
                let (target, job) = if saved.revision.is_none()
                    || saved.revision != current
                    || (self.running() && snapshot.running_revision != saved.revision)
                {
                    if !matches!(outcome, AgentRequestOutcome::Canceled) {
                        anyhow::bail!("适配器或 SDK 修订已改变；原问题仍保留，请取消后按新版本重新确认，不会派发旧答案");
                    }
                    let job = saved.job.clone();
                    actions.remove(request_id);
                    (AnswerTarget::Canceled, json!({ "job": job, "done": true, "phase": "canceled",
                        "message": "已取消旧版本待答事项；未恢复执行，已有外部结果不会撤回" }))
                } else {
                    let saved = actions.get_mut(request_id).expect("present");
                    saved.claimed = true;
                    let mut decision = outcome.clone();
                    if let AgentRequestOutcome::Answered { answers, .. } = &mut decision {
                        answers.retain(|answer| {
                            !saved.request.questions.iter().any(|q| {
                                q.id == answer.question_id
                                    && q.input == Some(genehub_proto::AgentRequestInput::Secret)
                            })
                        });
                    }
                    saved.decision = Some(decision);
                    let job = json!({ "job": saved.job, "phase": "resume", "message": "已受理，正在恢复执行" });
                    (AnswerTarget::Resume(saved.clone()), job)
                };
                // Secret answers are never stored. A claimed operation is
                // never replayed after an uncertain dispatch.
                self.confirm_pending(&previous, actions)?;
                self.install_job(&job, &mut snapshot);
                Ok((target, true))
            })?
        };
        match target {
            AnswerTarget::Canceled => Ok(()),
            AnswerTarget::Resume(saved) => {
                let delivered = self.call("action.resume", json!({
                    "job": saved.job, "action": saved.action, "step": saved.step,
                    "revision": saved.revision,
                    "secretIds": saved.request.questions.iter().filter(|q| q.input == Some(genehub_proto::AgentRequestInput::Secret)).map(|q| q.id.clone()).collect::<Vec<_>>(),
                    "outcome": outcome,
                }), SHORT).await;
                if delivered.is_err() {
                    self.on_job(&json!({ "job": saved.job, "done": true, "phase": "unknown",
                        "error": "执行结果未知，请核查 Agent 状态；不会自动重放答案" }));
                }
                delivered.map(|_| ())
            }
            AnswerTarget::Live(request) => {
                let delivered = self
                    .call(
                        "request.answer",
                        json!({ "id": request_id, "outcome": outcome }),
                        SHORT,
                    )
                    .await;
                if delivered.is_err() && self.current_peer().is_some() {
                    let _snapshot = self.state.lock().expect("never poisoned");
                    self.projection.view.confirm_observation(|| {
                        let key = self.request_key(request_id);
                        if self.projection.requests.get(&key).is_some() {
                            return false;
                        }
                        self.projection
                            .requests
                            .append(key, RequestRow::Live(request));
                        true
                    });
                }
                delivered.map(|_| ())
            }
        }
    }

    fn agent_command(&self, python: &Path, agent: &Path, state: &Path, verb: &str) -> Command {
        let mut command = Command::new(python);
        command
            .args(["-I", "-X", "utf8"])
            .arg(crate::guest_paths::host_path(
                &self.layout.sdk_dir().join("boot.py"),
            ))
            .arg(crate::guest_paths::host_path(agent))
            .arg(verb)
            .current_dir(state)
            .env("GENEHUB_AGENT_ID", &self.id)
            .env("GENEHUB_AGENT_STATE", crate::guest_paths::host_path(state))
            .env_remove("GENEHUB_SESSION_ID")
            .env_remove("GENEHUB_CONTROLLER_TOKEN")
            .env_remove("GENEHUB_CLI");
        command
    }

    /// Runs `agent.py test` as a separate short process.
    pub async fn test(&self, live: bool) -> Result<(bool, String)> {
        // What a repair edits is `user/<id>`, so that is what gets tested even
        // while crashes have the running copy fall back to the built-in one.
        // Read-only: the snapshot keeps describing the running process.
        let resolved = self
            .layout
            .resolve(&self.id, false)
            .ok_or_else(|| anyhow!("这个 Agent 的目录不存在"))?;
        layout::read_manifest(&resolved.dir)?;
        let python = self.runtime.python()?;
        let state_dir = self.layout.state_dir(&self.id);
        std::fs::create_dir_all(&state_dir)?;
        let mut command = self.agent_command(&python, &resolved.dir, &state_dir, "test");
        if live {
            command.arg("--live");
        }
        command.stdin(Stdio::null()).kill_on_drop(true);
        crate::adapter::owned_child(&mut command);
        // The tests themselves stay inside the budget a CLI call gets, so
        // whoever asked sees the answer rather than a dropped request.
        let output = tokio::time::timeout(TEST_BUDGET, command.output())
            .await
            .map_err(|_| anyhow!("agent.py test 超过 {} 秒没有结束", TEST_BUDGET.as_secs()))??;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            text.push_str("\n--- stderr ---\n");
            text.push_str(&stderr);
        }
        if !output.status.success() {
            // A script that dies before printing must still say how it ended.
            text.push_str(&format!(
                "\n--- agent.py test 结束：{} ---\n",
                output.status
            ));
        }
        Ok((output.status.success(), bounded(&text, TEST_OUTPUT_LIMIT)))
    }

    // -- sessions ----------------------------------------------------------------

    fn live_sessions(&self) -> Vec<Arc<ScriptSession>> {
        let mut sessions = self.sessions.lock().expect("never poisoned");
        sessions.retain(|_, link| link.strong_count() > 0);
        sessions.values().filter_map(Weak::upgrade).collect()
    }

    fn session(&self, id: &str) -> Option<Arc<ScriptSession>> {
        self.sessions
            .lock()
            .expect("never poisoned")
            .get(id)
            .and_then(Weak::upgrade)
    }

    async fn start_session(&self, link: &ScriptSession, peer: &Arc<Peer>) -> Result<()> {
        let _opening = link.opening.lock().await;
        if link.started_on(peer) {
            return Ok(());
        }
        let mut config = link.update(|binding| binding.config.clone());
        config
            .as_object_mut()
            .expect("session configuration")
            .entry("resume")
            .or_insert(Value::Null);
        self.call_on(
            peer.clone(),
            "session.start",
            json!({ "sessionId": link.id, "config": config }),
            super::SESSION_START,
            || {
                self.session(&link.id)
                    .as_deref()
                    .filter(|current| std::ptr::eq(*current, link))
                    .map(|_| ())
                    .ok_or_else(|| CallError::Remote("Agent 会话已关闭".into()))
            },
        )
        .await?;
        link.update(|binding| binding.started = Some(Arc::downgrade(peer)));
        Ok(())
    }

    pub(super) async fn open_session(
        self: &Arc<Self>,
        config: &SessionConfig,
    ) -> Result<Arc<ScriptSession>> {
        let wire = json!({
            "cwd": crate::guest_paths::host_path(&config.cwd),
            "scratchDir": crate::guest_paths::host_path(&config.scratch_dir),
            "modelId": config.model_id,
            "modeId": config.mode_id,
            "effortId": config.effort_id,
            "fast": config.fast,
            "runtimeValues": config.runtime_values,
            "additionalSystemPrompt": config.additional_system_prompt,
            "skillsDir": config.skills_dir.as_deref().map(crate::guest_paths::host_path),
            "frontDoorCli": config.front_door_cli,
            "python": config.python.as_deref().map(crate::guest_paths::host_path),
            "controllerToken": config.controller_token,
            "resume": config.resume.as_ref().map(|handle| handle.value.clone()),
        });
        let mut resume = wire;
        if config.resume.is_none() {
            resume
                .as_object_mut()
                .expect("session configuration")
                .remove("resume");
        }
        let link = Arc::new(ScriptSession {
            id: config.session_id.clone(),
            host: self.clone(),
            events: LiveFeed::adapter(EVENT_CAPACITY),
            binding: std::sync::Mutex::new(SessionBinding {
                config: resume,
                pid: None,
                turn: None,
                started: None,
            }),
            opening: Mutex::new(()),
        });
        self.sessions
            .lock()
            .expect("never poisoned")
            .insert(link.id.clone(), Arc::downgrade(&link));
        let host = self.clone();
        // Running before the start is sent, so a `session.close` for a start
        // the caller gave up on can never overtake it on the pipe.
        let peer = match self.ensure_running().await {
            Ok(peer) => peer,
            Err(error) => {
                self.forget_session(&link);
                return Err(error);
            }
        };
        let opened = link.clone();
        let (answer, answered) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let start = host.start_session(&opened, &peer);
            tokio::pin!(start);
            let mut answer = answer;
            let result = tokio::select! {
                biased;
                result = &mut start => result,
                _ = answer.closed() => {
                    // Whoever asked gave up (the user pressed stop while the
                    // CLI was starting). Tell the script now, so it can end
                    // what it already started, instead of after the start
                    // deadline.
                    host.abandon_session(&opened, &peer);
                    let _ = start.await;
                    return;
                }
            };
            if let Err(result) = answer.send(result) {
                if result.is_ok() {
                    host.abandon_session(&opened, &peer);
                }
            }
        });
        match answered.await {
            Ok(Ok(_)) => Ok(link),
            Ok(Err(error)) => {
                self.forget_session(&link);
                Err(error)
            }
            Err(_) => Err(anyhow!("Agent 会话启动意外中止")),
        }
    }

    /// Closes a session nobody is waiting for any more. The SDK ends every
    /// process it started for that session on `session.close`; if the script
    /// stopped reading, the close misses its deadline and the restart that
    /// follows ends the script, whose SIGTERM handler ends them instead.
    fn abandon_session(&self, session: &ScriptSession, peer: &Arc<Peer>) {
        if !self.forget_session(session) {
            return;
        }
        let Some(host) = self.arc() else { return };
        let id = session.id.clone();
        let peer = peer.clone();
        tokio::spawn(async move {
            let _ = host
                .call_on(peer, "session.close", json!({ "sessionId": id }), CLOSE, || Ok(()))
                .await;
        });
    }

    pub(super) fn forget_session(&self, session: &ScriptSession) -> bool {
        let mut sessions = self.sessions.lock().expect("never poisoned");
        if sessions
            .get(&session.id)
            .is_some_and(|link| std::ptr::eq(link.as_ptr(), session))
        {
            sessions.remove(&session.id);
            return true;
        }
        false
    }

    // -- notifications -------------------------------------------------------------

    /// A script asks for the providers a person configured. The answer goes
    /// back on the same private pipe; neither the question nor the answer
    /// (which may carry a key) is logged.
    fn on_provider_request(&self, params: Value, origin: &Weak<Peer>) {
        let Some(host) = self.arc() else {
            return;
        };
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect::<String>();
        if id.is_empty() {
            return;
        }
        let op = params
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(peer) = origin.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            let answer = match host.env.state.get().and_then(Weak::upgrade) {
                Some(state) => provider_answer(&op, provider.as_deref(), &state.providers().await),
                None => Err("模型 provider 暂时不可用，请稍后再试".into()),
            };
            let reply = match answer {
                Ok(result) => json!({ "id": id, "result": result }),
                Err(error) => json!({ "id": id, "error": error }),
            };
            let _ = peer.call("provider.reply", reply, SHORT).await;
        });
    }

    fn on_notification(&self, method: &str, params: Value, origin: &Weak<Peer>) {
        match method {
            "state" => {
                self.state
                    .lock()
                    .expect("never poisoned")
                    .announce(Some(params));
                self.projection.view.invalidate();
            }
            "sync" => {
                let Ok(batch) = serde_json::from_value::<SyncBatch>(params) else {
                    return;
                };
                let mut state = self.state.lock().expect("never poisoned");
                if state.confirm_report(batch) {
                    self.projection.view.invalidate();
                }
            }
            "job.progress" => self.on_job(&params),
            "provider.request" => self.on_provider_request(params, origin),
            "request.open" => self.on_request_open(params),
            "request.prepare" => {
                let id = params
                    .get("request")
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let result = self.on_request_suspend(params, false);
                if let Some(host) = self.arc() {
                    tokio::spawn(async move {
                        let _ = host
                            .call(
                                "request.prepared",
                                json!({ "id": id,
                            "error": result.err().map(|e| e.to_string()) }),
                                SHORT,
                            )
                            .await;
                    });
                }
            }
            "request.suspend" => {
                let job = params
                    .get("job")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Err(error) = self.on_request_suspend(params, true) {
                    self.logs.push(format!("[daemon] 停止确认被拒绝：{error}"));
                    self.on_job(&json!({ "job": job, "done": true, "phase": "unknown",
                        "error": "停止确认未通过；原记录已保留，请先核查进程和适配器修订" }));
                }
            }
            "request.close" => {
                let Some(id) = params.get("id").and_then(Value::as_str) else {
                    return;
                };
                // Check for a durable obligation in the same cut as removing the row.
                let _snapshot = self.state.lock().expect("never poisoned");
                self.projection
                    .view
                    .confirm_observation(|| self.remove_live(id).is_some());
            }
            LIVE_METHOD | "session.event" => self.on_session_event(params),
            "session.persist" => {
                let Some(link) = session_of(self, &params) else {
                    return;
                };
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                link.update(|binding| binding.config["resume"] = value);
            }
            "session.pid" => {
                let Some(link) = session_of(self, &params) else {
                    return;
                };
                link.update(|binding| {
                    binding.pid = params
                        .get("pid")
                        .and_then(Value::as_u64)
                        .map(|pid| pid as u32);
                });
            }
            other => {
                self.logs.push(format!("[daemon] 未知通知 {other}，已忽略"));
            }
        }
    }

    fn on_job(&self, params: &Value) {
        let mut snapshot = self.state.lock().expect("never poisoned");
        self.projection
            .view
            .confirm_observation(|| self.install_job(params, &mut snapshot));
    }

    fn install_job(&self, params: &Value, snapshot: &mut HostState) -> bool {
        let Some(id) = params.get("job").and_then(Value::as_str) else {
            return false;
        };
        let fresh = snapshot.agent.job.as_ref().map(|job| job.id.as_str()) != Some(id);
        let asked_for = snapshot.foreground_job.as_deref() == Some(id);
        if fresh && !asked_for && snapshot.agent.job.as_ref().is_some_and(|job| !job.done) {
            // One job on screen at a time: background work must not
            // overwrite what a person is watching; the action a person
            // started always takes the slot. Its lines still reach the log.
            if let Some(line) = params.get("log").and_then(Value::as_str) {
                self.logs.push(format!("[job {id}] {line}"));
            }
            return false;
        }
        if fresh {
            snapshot.agent.job = Some(AgentJobInfo {
                id: id.to_string(),
                action: params
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                phase: None,
                percent: None,
                message: None,
                log_tail: Vec::new(),
                done: false,
                error: None,
            });
        }
        let job = snapshot.agent.job.as_mut().expect("just set");
        if let Some(phase) = params.get("phase").and_then(Value::as_str) {
            job.phase = Some(bounded(phase, LABEL_LIMIT));
        }
        if let Some(percent) = params.get("percent").and_then(Value::as_f64) {
            job.percent = Some(percent.clamp(0.0, 100.0));
        }
        if let Some(message) = params.get("message").and_then(Value::as_str) {
            job.message = Some(bounded(message, TEXT_LIMIT));
        }
        if let Some(line) = params.get("log").and_then(Value::as_str) {
            job.log_tail.push(line.chars().take(400).collect());
            let excess = job.log_tail.len().saturating_sub(JOB_LOG_LINES);
            job.log_tail.drain(..excess);
            self.logs.push(format!("[job {id}] {line}"));
        }
        if params.get("done").and_then(Value::as_bool) == Some(true) {
            job.done = true;
        }
        if let Some(error) = params.get("error").and_then(Value::as_str) {
            job.error = Some(bounded(error, TEXT_LIMIT));
        }
        if params.get("done").and_then(Value::as_bool) == Some(true)
            && params.get("error").is_none()
        {
            let previous = self.pending_actions();
            let mut actions = previous.clone();
            actions.retain(|_, saved| saved.job != id || !saved.claimed);
            if actions.len() != previous.len() {
                let _ = self.confirm_pending(&previous, actions);
            }
        }
        true
    }

    fn on_request_open(&self, params: Value) {
        let mut value = params;
        value["agentId"] = json!(self.id);
        let request: AgentUserRequest = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(error) => {
                self.logs
                    .push(format!("[daemon] 无效的用户请求，已忽略：{error}"));
                return;
            }
        };
        if let Err(why) = request_within_bounds(&request) {
            self.logs
                .push(format!("[daemon] 用户请求不合规，已忽略：{why}"));
            return;
        }
        let _snapshot = self.state.lock().expect("never poisoned");
        let key = self.request_key(&request.id);
        if matches!(
            self.projection.requests.get(&key),
            Some(RequestRow::Durable(_))
        ) {
            return;
        }
        let full = self.requests(|rows| {
            let mut count = 0;
            for row in rows.filter_map(RequestRow::visible) {
                if row.id == request.id {
                    return false;
                }
                count += 1;
            }
            count >= OPEN_REQUESTS_LIMIT
        });
        if full {
            self.logs
                .push("[daemon] 未答复的用户请求过多，已忽略新的请求".into());
            return;
        }
        self.projection.view.confirm_observation(|| {
            self.projection
                .requests
                .append(key, RequestRow::Live(request));
            true
        });
    }

    fn on_request_suspend(&self, mut params: Value, stopped: bool) -> Result<()> {
        params["request"]["agentId"] = json!(self.id);
        params["claimed"] = json!(false);
        params["decision"] = Value::Null;
        params["stopped"] = json!(stopped);
        let mut saved = serde_json::from_value::<PendingAction>(params)
            .map_err(|_| anyhow!("无效的持久待答请求"))?;
        let safe_id = |s: &str| {
            !s.is_empty()
                && s.len() <= LABEL_LIMIT
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        anyhow::ensure!(
            request_within_bounds(&saved.request).is_ok()
                && saved.request.display.is_empty()
                && safe_id(&saved.job)
                && safe_id(&saved.action)
                && safe_id(&saved.step),
            "持久请求不合规；不可保存临时授权展示材料"
        );
        let mut snapshot = self.state.lock().expect("never poisoned");
        anyhow::ensure!(!snapshot.pending_load_failed, "原待答记录不可读，未覆盖");
        let resolved = self
            .layout
            .resolve(&self.id, snapshot.override_disabled)
            .ok_or_else(|| anyhow!("适配器目录已改变"))?;
        let current = layout::script_revision(&resolved.dir, &self.layout.sdk_dir())?;
        anyhow::ensure!(
            snapshot.running_revision.as_deref() == Some(current.as_str()),
            "适配器或 SDK 文件已改变，需重新加载并确认"
        );
        saved.revision = Some(current);
        let previous = self.pending_actions();
        if stopped {
            let original = previous
                .get(&saved.request.id)
                .ok_or_else(|| anyhow!("没有已确认落盘的准备记录"))?;
            anyhow::ensure!(
                !original.claimed
                    && !original.stopped
                    && original.request == saved.request
                    && original.job == saved.job
                    && original.action == saved.action
                    && original.step == saved.step
                    && original.revision == saved.revision,
                "停止确认与准备记录不一致"
            );
        } else {
            anyhow::ensure!(
                previous.values().filter(|p| !p.claimed).count() < OPEN_REQUESTS_LIMIT
                    && !previous.contains_key(&saved.request.id),
                "待答事项已存在或过多"
            );
        }
        let mut actions = previous.clone();
        actions.retain(|id, p| id == &saved.request.id || p.job != saved.job || !p.claimed);
        while actions.len() >= 64 && !actions.contains_key(&saved.request.id) {
            let old = actions
                .iter()
                .find(|(_, p)| p.claimed)
                .map(|(id, _)| id.clone());
            if let Some(old) = old {
                actions.remove(&old);
            } else {
                break;
            }
        }
        actions.insert(saved.request.id.clone(), saved.clone());
        self.projection.view.confirm_change(|| {
            self.confirm_pending(&previous, actions)
                .map_err(|_| anyhow!("无法保存待答事项，未展示请求"))?;
            snapshot.foreground_job = Some(saved.job.clone());
            self.install_job(&json!({ "job": saved.job, "action": saved.action,
                "phase": if stopped { "waiting" } else { "stopping" },
                "message": if stopped { "已停止执行，等待用户答复" } else { "待答记录已保存，正在停止执行" } }), &mut snapshot);
            Ok(((), true))
        })
    }

    fn on_session_event(&self, params: Value) {
        let live: AgentLiveEvent = match serde_json::from_value(params) {
            Ok(live) => live,
            Err(error) => {
                self.logs
                    .push(format!("[daemon] 收到不合规的会话事件，已丢弃：{error}"));
                return;
            }
        };
        let Some(link) = self.session(&live.session_id) else {
            return;
        };
        if let Some(turn_id) = live.terminal_turn() {
            link.end_turn(turn_id);
        }
        let _ = link.events.send(live.event);
    }
}

/// Answers `op` (`list` or `get`) over `all`, which is already resolved:
/// addresses filled in, models known, a provider without a usable address
/// carrying none.
fn provider_answer(
    op: &str,
    provider: Option<&str>,
    all: &crate::adapter::ProviderMap,
) -> Result<Value, String> {
    match op {
        "list" => Ok(json!({
            "providers": all.iter().map(|(id, config)| describe(id, config, false)).collect::<Vec<_>>()
        })),
        "get" => {
            let id = provider
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "没有指定 provider".to_string())?;
            let config = all
                .get(id)
                .ok_or_else(|| format!("没有名为 {id} 的 provider"))?;
            let label = config.label.clone().unwrap_or_else(|| id.to_string());
            if config.api_key.as_deref().unwrap_or("").is_empty() {
                return Err(format!("{label} 还没有保存 API Key"));
            }
            if config.base_url.as_deref().unwrap_or("").is_empty() {
                return Err(match config.problem.as_deref() {
                    Some(problem) if !problem.is_empty() => {
                        format!("{label} 的地址不可用：{problem}")
                    }
                    _ => format!("{label} 没有可用的接口地址"),
                });
            }
            Ok(json!({ "provider": describe(id, config, true) }))
        }
        other => Err(format!("不认识的 provider 操作：{other}")),
    }
}

fn describe(id: &str, config: &crate::config::ProviderConfig, with_key: bool) -> Value {
    let has_key = !config.api_key.as_deref().unwrap_or("").is_empty();
    let has_address = !config.base_url.as_deref().unwrap_or("").is_empty();
    let mut value = json!({
        "id": id,
        "label": config.label.clone().unwrap_or_else(|| id.to_string()),
        "dialect": config.dialect.clone().unwrap_or_else(|| "openai".into()),
        "baseUrl": config.base_url,
        "models": config.models,
        "hasApiKey": has_key,
        "usable": has_key && has_address,
        "problem": config.problem,
    });
    if with_key {
        value["apiKey"] = json!(config.api_key);
    }
    value
}

fn session_of(host: &AgentHost, params: &Value) -> Option<Arc<ScriptSession>> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(|id| host.session(id))
}

impl HostState {
    fn new(id: &str) -> Self {
        Self {
            agent: AgentInfo {
                id: id.to_owned(),
                label: id.to_owned(),
                probe: ProbeState::NotInstalled,
                capabilities: Capabilities::default(),
                catalog: Catalog::default(),
                builtin: false,
                routes: None,
                source: None,
                version: None,
                description: None,
                message: None,
                status_label: None,
                actions: Some(Vec::new()),
                job: None,
                pending_requests: None,
                icon: None,
                dir: None,
                override_stale: None,
            },
            reported: false,
            report_version: None,
            running_revision: None,
            problem: None,
            starting: false,
            pending_load_failed: false,
            crashes: VecDeque::new(),
            failures: 0,
            retry_after: None,
            override_disabled: false,
            reload_error: None,
            runtime_failed: false,
            foreground_job: None,
        }
    }

    fn confirm_report(&mut self, batch: SyncBatch) -> bool {
        let Ok([SyncOp::Put { key, value }]) = <[SyncOp; 1]>::try_from(batch.ops) else {
            return false;
        };
        let prior = self.report_version.as_deref();
        if !batch.complete
            || batch.reset != prior.is_none()
            || batch.base_version.as_deref() != prior
            || batch.version.is_empty()
            || batch.version.len() > 32
            || prior == Some(&batch.version)
            || key != "agent"
        {
            return false;
        }
        self.announce(Some(value));
        self.report_version = Some(batch.version);
        true
    }

    fn announce(&mut self, reported: Option<Value>) {
        self.reported = reported.is_some();
        let mut params = reported.unwrap_or_default();
        fn merged<T: serde::de::DeserializeOwned + serde::Serialize + Default>(
            raw: Option<&Value>,
        ) -> T {
            let mut base = serde_json::to_value(T::default()).unwrap_or_default();
            if let (Some(Value::Object(overlay)), Value::Object(target)) = (raw, &mut base) {
                target.extend(overlay.clone());
            }
            serde_json::from_value(base).unwrap_or_default()
        }
        let text = |key, limit| params[key].as_str().map(|s| bounded(s, limit));
        let agent = &mut self.agent;
        agent.probe = if params["ready"] == true {
            ProbeState::Ready
        } else {
            ProbeState::Unavailable {
                reason: String::new(),
            }
        };
        agent.message = text("message", TEXT_LIMIT);
        agent.status_label = text("statusLabel", LABEL_LIMIT).filter(|label| !label.is_empty());
        agent.version = text("version", LABEL_LIMIT);
        agent.capabilities = merged(params.get("capabilities"));
        agent.catalog = merged(params.get("catalog"));
        let actions = params
            .get_mut("actions")
            .map(Value::take)
            .unwrap_or_default();
        agent.actions = Some(
            serde_json::from_value::<Vec<AgentActionInfo>>(actions)
                .unwrap_or_default()
                .into_iter()
                .take(ACTIONS_LIMIT)
                .map(|mut action| {
                    action.label = bounded(&action.label, LABEL_LIMIT);
                    for field in [&mut action.group, &mut action.confirm] {
                        *field = field
                            .as_deref()
                            .map(|s| bounded(s, LABEL_LIMIT))
                            .filter(|s| !s.is_empty());
                    }
                    action
                })
                .collect(),
        );
    }
}

fn host_os() -> &'static str {
    if crate::guest_paths::windows_host() {
        "windows"
    } else if cfg!(target_family = "wasm") {
        // The guest cannot tell macOS from Linux; the script can (`sys.platform`).
        "unix"
    } else {
        std::env::consts::OS
    }
}

/// `text` cut to at most `limit` bytes on a character boundary.
fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn validate_answer(request: &AgentUserRequest, outcome: &AgentRequestOutcome) -> Result<()> {
    if let AgentRequestOutcome::Answered { option_id, answers } = outcome {
        anyhow::ensure!(
            request.options.iter().any(|o| o.id == *option_id),
            "未知的请求选项"
        );
        anyhow::ensure!(answers.len() <= REQUEST_ITEMS_LIMIT, "回答过多");
        let mut seen = std::collections::BTreeSet::new();
        for answer in answers {
            let question = request
                .questions
                .iter()
                .find(|q| q.id == answer.question_id)
                .ok_or_else(|| anyhow!("未知的问题"))?;
            anyhow::ensure!(seen.insert(&answer.question_id), "问题回答重复");
            anyhow::ensure!(
                answer
                    .freeform_text
                    .as_ref()
                    .is_none_or(|s| s.len() <= 16 * 1024),
                "回答过长"
            );
            anyhow::ensure!(
                question.allow_multiple || answer.selected_option_ids.len() <= 1,
                "该问题只支持单选"
            );
            anyhow::ensure!(
                answer
                    .selected_option_ids
                    .iter()
                    .all(|id| question.options.iter().any(|o| o.id == *id)),
                "未知的问题选项"
            );
        }
    }
    Ok(())
}

fn request_within_bounds(request: &AgentUserRequest) -> std::result::Result<(), &'static str> {
    let label = |text: &str| text.len() <= LABEL_LIMIT;
    if request.options.is_empty() {
        return Err("至少需要一个选项");
    }
    if request.id.is_empty() || !label(&request.id) || !label(&request.title) {
        return Err("id 或标题过长");
    }
    if request
        .detail
        .as_deref()
        .is_some_and(|detail| detail.len() > TEXT_LIMIT)
    {
        return Err("说明过长");
    }
    if request.display.len() > REQUEST_ITEMS_LIMIT
        || request.questions.len() > REQUEST_ITEMS_LIMIT
        || request.options.len() > REQUEST_ITEMS_LIMIT
    {
        return Err("展示项、问题或选项过多");
    }
    for item in &request.display {
        let limit = if item.render.as_deref() == Some("qr") {
            QR_LIMIT
        } else {
            TEXT_LIMIT
        };
        if item.value.len() > limit || item.label.as_deref().is_some_and(|text| !label(text)) {
            return Err("展示内容过长");
        }
    }
    for question in &request.questions {
        if !label(&question.id)
            || question.prompt.len() > TEXT_LIMIT
            || question.options.len() > REQUEST_ITEMS_LIMIT
            || question
                .options
                .iter()
                .any(|option| !label(&option.id) || !label(&option.label))
        {
            return Err("问题过长或选项过多");
        }
    }
    if request
        .options
        .iter()
        .any(|option| !label(&option.id) || !label(&option.label))
    {
        return Err("选项过长");
    }
    Ok(())
}

#[cfg(test)]
mod state_tests {
    use super::*;

    fn announced(value: Value) -> AgentInfo {
        let mut state = HostState::new("test");
        state.announce(Some(value));
        state.agent
    }

    #[test]
    fn an_action_names_its_own_group_and_an_agent_names_its_ready_state() {
        let state = announced(json!({
            "ready": true,
            "statusLabel": "可用（Key 未核对）",
            "actions": [
                {"id": "login", "label": "登录", "primary": true, "group": "account"},
                {"id": "x", "label": "别的"},
                {"id": "blank", "label": "空组", "group": ""},
            ],
        }));
        assert_eq!(state.status_label.as_deref(), Some("可用（Key 未核对）"));
        let groups: Vec<_> = state
            .actions
            .as_ref()
            .unwrap()
            .iter()
            .map(|action| action.group.as_deref())
            .collect();
        assert_eq!(groups, vec![Some("account"), None, None]);
    }

    #[test]
    fn an_action_says_for_itself_that_it_needs_confirming() {
        let state = announced(json!({
            "ready": true,
            "actions": [
                {"id": "logout", "label": "退出登录", "confirm": "确认退出登录？"},
                {"id": "login", "label": "登录"},
                {"id": "blank", "label": "空", "confirm": ""},
            ],
        }));
        let asked: Vec<_> = state
            .actions
            .as_ref()
            .unwrap()
            .iter()
            .map(|action| action.confirm.as_deref())
            .collect();
        assert_eq!(asked, vec![Some("确认退出登录？"), None, None]);
        let flood = announced(json!({
            "ready": true,
            "actions": [{"id": "a", "label": "a", "confirm": "长".repeat(10_000)}],
        }));
        assert!(
            flood.actions.as_ref().unwrap()[0]
                .confirm
                .as_ref()
                .unwrap()
                .chars()
                .count()
                <= LABEL_LIMIT + 1
        );
    }

    #[test]
    fn a_label_or_group_cannot_be_used_to_flood_a_screen() {
        let long = "长".repeat(10_000);
        let state = announced(json!({
            "ready": true,
            "statusLabel": long,
            "actions": [{"id": "a", "label": "a", "group": long}],
        }));
        assert!(state.status_label.unwrap().chars().count() <= LABEL_LIMIT + 1);
        assert!(
            state.actions.as_ref().unwrap()[0]
                .group
                .as_ref()
                .unwrap()
                .chars()
                .count()
                <= LABEL_LIMIT + 1
        );
    }

    #[test]
    fn no_label_means_the_plain_ready_state() {
        assert_eq!(announced(json!({"ready": true})).status_label, None);
        assert_eq!(
            announced(json!({"ready": true, "statusLabel": ""})).status_label,
            None
        );
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use crate::adapter::ProviderMap;
    use crate::config::ProviderConfig;

    fn config(key: Option<&str>, url: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            api_key: key.map(str::to_string),
            base_url: url.map(str::to_string),
            label: Some("DeepSeek".into()),
            dialect: Some("openai".into()),
            models: vec!["deepseek-chat".into()],
            ..ProviderConfig::default()
        }
    }

    fn all() -> ProviderMap {
        let mut all = ProviderMap::new();
        all.insert(
            "deepseek".into(),
            config(Some("sk-secret"), Some("https://api.deepseek.com/v1")),
        );
        all.insert("nokey".into(), config(None, Some("https://example.com/v1")));
        all.insert("noaddress".into(), config(Some("sk-x"), None));
        all
    }

    #[test]
    fn a_listing_never_carries_a_key() {
        let listed = provider_answer("list", None, &all()).expect("list works");
        assert!(!listed.to_string().contains("sk-secret"));
        let first = &listed["providers"][0];
        assert_eq!(first["id"], "deepseek");
        assert_eq!(first["usable"], true);
        assert_eq!(
            listed["providers"][1]["usable"], false,
            "no key, not usable"
        );
        assert_eq!(
            listed["providers"][2]["usable"], false,
            "no address, not usable"
        );
    }

    #[test]
    fn getting_one_returns_its_whole_configuration() {
        let got = provider_answer("get", Some("deepseek"), &all()).expect("get works");
        assert_eq!(got["provider"]["apiKey"], "sk-secret");
        assert_eq!(got["provider"]["baseUrl"], "https://api.deepseek.com/v1");
        assert_eq!(got["provider"]["models"][0], "deepseek-chat");
        assert_eq!(got["provider"]["dialect"], "openai");
    }

    #[test]
    fn what_cannot_be_used_is_refused_with_a_reason() {
        let providers = all();
        assert!(provider_answer("get", Some("missing"), &providers)
            .unwrap_err()
            .contains("没有名为 missing"));
        assert!(provider_answer("get", Some("nokey"), &providers)
            .unwrap_err()
            .contains("API Key"));
        assert!(provider_answer("get", Some("noaddress"), &providers)
            .unwrap_err()
            .contains("地址"));
        assert!(provider_answer("get", None, &providers).is_err());
        assert!(provider_answer("rotate", None, &providers).is_err());
    }

    #[test]
    fn an_address_the_daemon_refused_says_why() {
        let mut providers = all();
        providers.get_mut("noaddress").unwrap().problem = Some("只能通过 https 发送密钥".into());
        let error = provider_answer("get", Some("noaddress"), &providers).unwrap_err();
        assert!(error.contains("只能通过 https"), "{error}");
    }
}
