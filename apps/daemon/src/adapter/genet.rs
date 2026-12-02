//! Built-in Agent launch, session ownership and crash diagnostics.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::dataplane::live::{LiveFeed, LiveReader};
use crate::os_process::Command;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use genehub_proto::{
    AgentLiveEvent, Attachment, Capabilities, Catalog, CommandInfo, ModelInfo, PermissionOutcome,
    ProbeState, SessionEvent, TurnError, TurnErrorCode, LIVE_METHOD,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::stdio::{CallError, LogRing, Peer, INITIALIZE_BUDGET};
use super::{find_executable, AgentAdapter, AgentSession, PromptInput, ProviderMap, SessionConfig};
use crate::config::ProviderConfig;

const BINARY: &str = crate::channel::AGENT_BINARY;

/// The file name to look for beside the daemon.
///
/// On Windows that name ends in `.exe`, and the suffix is not decoration: the
/// installer ships `genet-agent.exe`, so a sibling lookup for `genet-agent`
/// matches nothing, `PATH` does not contain the install directory either, and
/// the agent this product is named after reports itself as not installed on
/// every Windows machine. Which is exactly what shipped.
///
/// The platform is a parameter so the Windows answer can be checked from a test
/// running anywhere — the bug only existed on the platform the tests did not run
/// on.
fn agent_file_name(windows: bool) -> String {
    if windows {
        format!("{BINARY}.exe")
    } else {
        BINARY.to_string()
    }
}
const EVENT_CAPACITY: usize = 1024;

/// Environment the agent would otherwise read credentials from.
const PROVIDER_ENV: [&str; 7] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_MODEL",
    "GENET_AGENT_FAKE_PROVIDER",
];

/// Thinking levels the agent accepts, exposed as this adapter's "modes".
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub struct GenetAdapter {
    binary: Option<PathBuf>,
}

impl GenetAdapter {
    pub fn discover() -> Self {
        // The daemon is a WASI guest, where `current_exe()` is unsupported.
        // The native host already supplies the exact front-door CLI path, so
        // use its install directory for the legacy sibling-agent lookup too.
        // If no front door was bound, PATH discovery below remains available;
        // never invent a channel-specific executable name here.
        let beside = std::env::var_os(crate::channel::ENV_CLI)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .and_then(|cli| cli.parent().map(std::path::Path::to_path_buf));
        Self::discover_beside(beside)
    }

    /// `beside` is where the daemon itself lives, taken as an argument so a test
    /// can point it at a directory it controls.
    fn discover_beside(beside: Option<PathBuf>) -> Self {
        let binary = std::env::var(crate::channel::ENV_AGENT_COMMAND)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                // The component contains its own Agent. Old installers left
                // native binaries beside the CLI or on PATH; discovering one
                // must not silently pin an upgraded component to that runtime.
                // An explicit command remains an intentional legacy override.
                if cfg!(target_family = "wasm") {
                    return None;
                }
                beside
                    .map(|dir| dir.join(agent_file_name(cfg!(windows))))
                    .filter(|path| path.is_file())
                    .or_else(|| find_executable(BINARY))
            });
        GenetAdapter { binary }
    }
}

#[async_trait]
impl AgentAdapter for GenetAdapter {
    fn id(&self) -> &str {
        "genet"
    }

    fn label(&self) -> &str {
        crate::channel::AGENT_LABEL
    }

    fn builtin(&self) -> bool {
        true
    }

    fn needs_model_catalog(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            interrupt: true,
            set_model: true,
            // Thinking level, which is this agent's only such dial. It used to be
            // declared as a *mode*, which put it on the same axis as Claude's
            // tool-approval policy — one chip meaning two unrelated things
            // depending on which agent you were talking to.
            set_effort: true,
            set_fast: false,
            // No permission modes: it has no approval flow to have policy about.
            set_mode: false,
            // Structured user questions are durable stopped interactions. A
            // daemon-authored plan challenge may be rendered as PlanApproval,
            // but never elevates this Agent's permission mode.
            permissions: true,
            resume: true,
            fork: false,
            attachments: true,
        }
    }

    fn host_form_payloads(&self) -> bool {
        // The v2 agent is the component's own agent-serve entry, spawned as a
        // wasm child that shares this daemon's preopen namespace — guest paths
        // are the only spelling it understands. Only the legacy branch, a
        // native binary beside the daemon, needs host-form payloads.
        self.binary.is_some()
    }

    async fn probe(&self) -> ProbeState {
        match &self.binary {
            Some(_) => ProbeState::Ready,
            // v2: no agent binary is needed when the front door can serve the
            // component's agent entry (`$GENEHUB_CLI agent-serve`).
            None => match std::env::var("GENEHUB_CLI") {
                Ok(value) if !value.is_empty() => ProbeState::Ready,
                _ => ProbeState::NotInstalled,
            },
        }
    }

    async fn catalog(&self, providers: &ProviderMap) -> Catalog {
        let models: Vec<ModelInfo> = configured_models(providers)
            .into_iter()
            .map(|model| ModelInfo {
                id: format!("{}/{}", model.provider, model.id),
                label: model.label,
                context_window: model.context_window,
                reasoning: model.reasoning,
                // Every model, because the level is applied by the agent rather
                // than asked of the provider.
                efforts: THINKING_LEVELS.iter().map(|l| (*l).to_string()).collect(),
                input_modalities: Some(model.input_modalities),
                supports_fast: false,
            })
            .collect();
        Catalog {
            runtime_axes: None,
            commands: vec![
                CommandInfo {
                    name: "skill:genehub-introspect".into(),
                    description: Some(
                        "Load the read-only GeneHub introspection SOP (session history analysis)".into(),
                    ),
                    argument_hint: Some("[analysis goal]".into()),
                },
                CommandInfo {
                    name: "skill:genehub-preview".into(),
                    description: Some(
                        "Load the GeneHub Asset Preview contract (static HTML / H5 and live service previews)".into(),
                    ),
                    argument_hint: Some("[preview goal]".into()),
                },
                CommandInfo {
                    name: "compact".into(),
                    description: Some(
                        "Compact this session in a private, non-recorded analysis run".into(),
                    ),
                    argument_hint: None,
                },
            ],
            default_model: models.first().map(|m| m.id.clone()),
            models,
            modes: Vec::new(),
            default_mode: None,
            default_effort: Some("medium".to_string()),
        }
    }

    async fn start(&self, config: SessionConfig) -> Result<Box<dyn AgentSession>> {
        let home = config.scratch_dir.join("genet");
        // Uploaded chat videos live at a workspace-relative artifact path even
        // when the session's working directory is a nested project folder.
        let workspace_root = config
            .scratch_dir
            .ancestors()
            .nth(4)
            .ok_or_else(|| anyhow!("invalid GeneHub session scratch directory"))?;
        std::fs::create_dir_all(&home).context("creating the agent scratch directory")?;
        write_models_file(&home, &config.providers)?;

        let session_file = home.join("session.jsonl");
        // §6.2: a process the platform did not stop left word of how it went,
        // for the one that resumes the conversation. Read once, then gone.
        let exit_note_file = home.join(EXIT_NOTE_FILE);
        let exit_note = std::fs::read_to_string(&exit_note_file)
            .ok()
            .filter(|note| !note.trim().is_empty());
        let _ = std::fs::remove_file(&exit_note_file);
        let legacy_native = self.binary.is_some();
        let (mut command, describe) = match self.binary.clone() {
            Some(binary) => (Command::new(&binary), binary.display().to_string()),
            // v2: the agent is the `agent-run` entry of the same component the
            // daemon runs from, reached through the front door — the shell
            // injected GENEHUB_CLI, and `agent-serve` there becomes the agent.
            None => {
                let cli = std::env::var("GENEHUB_CLI")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "the built-in agent is not available: no agent binary beside the daemon and GENEHUB_CLI is unset"
                        )
                    })?;
                let mut command = Command::new(&cli);
                command.arg("agent-serve");
                (command, format!("{cli} agent-serve"))
            }
        };
        // The host's spawn import translates only argv[0]; a native agent
        // binary receives --session verbatim, so on a Windows host it needs
        // the host spelling. The wasm child shares our preopens and takes the
        // guest path as-is.
        let session_arg = if legacy_native {
            crate::guest_paths::host_path(&session_file)
        } else {
            session_file.clone()
        };
        // argv is what `ps aux | grep` matches against, and a system prompt
        // there makes the agent match almost any pattern its own commands
        // grep for (proposal §6.1). The session path, the session id and the
        // added prompts go in the first stdin line instead; argv keeps only
        // the mode, the model and the thinking level.
        command
            .arg("--mode")
            .arg("rpc")
            .arg("--configure-from-stdin")
            .current_dir(&config.cwd)
            .env(crate::channel::ENV_AGENT_HOME, &home)
            .env("GENET_WORKSPACE_ROOT", workspace_root);
        super::apply_session_environment(&mut command, &config);
        command.env_remove("GENEHUB_EVIDENCE_SCOPE");

        if let Some(dir) = &config.skills_dir {
            command.env("GENEHUB_SKILLS_DIR", dir);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::owned_child(&mut command);

        // Under the daemon, `models.json` is the only source of models. The
        // agent also picks up provider keys straight from its environment when
        // it runs standalone, and inheriting those here would mean a key left
        // in someone's shell quietly overrides what the user configured.
        for key in PROVIDER_ENV {
            command.env_remove(key);
        }

        if let Some(model) = config.model_id.as_ref() {
            command.arg("--model").arg(model);
        }
        // `mode_id` as the fallback: sessions from before thinking moved onto its
        // own axis recorded the level there, and reopening one should not quietly
        // drop back to the default.
        if let Some(level) = config.effort_id.as_ref().or(config.mode_id.as_ref()) {
            command.arg("--thinking").arg(level);
        }
        let configure = configure_command(&session_arg, &config);

        let child = command
            .spawn()
            .with_context(|| format!("spawning {describe}"))?;
        let events = LiveFeed::adapter(EVENT_CAPACITY);
        let turn = Arc::new(std::sync::Mutex::new(ActiveTurn::default()));
        let peer = Peer::attach(child, "genet-agent".into(), Arc::new(LogRing::default()), {
            let events = events.clone();
            let turn = turn.clone();
            let session_id = config.session_id.clone();
            move |method, params, _| {
                if method != LIVE_METHOD {
                    return;
                }
                match serde_json::from_value::<AgentLiveEvent>(params) {
                    Ok(live) if live.session_id == session_id => {
                        turn.lock().expect("built-in turn").publish(live, &events);
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "invalid built-in Agent event"),
                }
            }
        });
        match peer.call("initialize", configure, INITIALIZE_BUDGET).await {
            Ok(reply) if reply["ready"] == true => {}
            reply => {
                peer.kill().await;
                let why = peer
                    .diagnose(crate::channel::AGENT_LABEL, peer.ending().await)
                    .await;
                let error = reply.err().map_or_else(
                    || "invalid readiness reply".into(),
                    |error| error.to_string(),
                );
                anyhow::bail!("configuring {describe}: {error}; {why}");
            }
        }
        let closing = Arc::new(AtomicBool::new(false));
        let session = GenetSession {
            tasks: super::SessionTasks::default(),
            peer: peer.clone(),
            events: events.clone(),
            turn: turn.clone(),
            session_file,
            closing: closing.clone(),
            exit_note: Mutex::new(exit_note),
        };

        session
            .tasks
            .spawn(finish_process(events, turn, peer, closing, exit_note_file));

        Ok(Box::new(session))
    }
}

#[derive(Default)]
struct ActiveTurn {
    id: Option<String>,
    canceled: bool,
}

impl ActiveTurn {
    fn publish(&mut self, mut live: AgentLiveEvent, events: &LiveFeed) {
        let Some(active) = self.id.as_deref() else {
            return;
        };
        if let Some(turn_id) = live.terminal_turn() {
            if active != turn_id {
                return;
            }
            if self.canceled && matches!(live.event, SessionEvent::TurnCompleted { .. }) {
                live.event = SessionEvent::TurnCanceled {
                    turn_id: turn_id.into(),
                };
            }
            self.id = None;
        } else {
            match &live.event {
                SessionEvent::TurnStarted { turn_id, .. }
                | SessionEvent::TurnProgress { turn_id, .. }
                | SessionEvent::Item { turn_id, .. }
                | SessionEvent::ItemDelta { turn_id, .. }
                    if active == turn_id => {}
                SessionEvent::PermissionRequested { .. } => {}
                _ => return,
            }
        }
        let _ = events.send(live.event);
    }
}

/// The launch settings the agent reads before anything else under
/// `--configure-from-stdin`.
fn configure_command(session: &Path, config: &SessionConfig) -> Value {
    let prompts: Vec<&str> = config
        .additional_system_prompt
        .as_deref()
        .filter(|prompt| !prompt.trim().is_empty())
        .into_iter()
        .collect();
    json!({
        "session": session.to_string_lossy(),
        "genehubSessionId": config.session_id,
        "systemPrompts": prompts,
    })
}

struct GenetSession {
    tasks: super::SessionTasks,
    peer: Arc<Peer>,
    events: LiveFeed,
    turn: Arc<std::sync::Mutex<ActiveTurn>>,
    session_file: PathBuf,
    /// Set before the platform itself stops the process, so the exit that
    /// follows is read as the stop it is and not as a crash.
    closing: Arc<AtomicBool>,
    /// Left by the process before this one, for the next prompt to carry.
    exit_note: Mutex<Option<String>>,
}

/// How long a steer waits for the agent to say whether it took the message.
/// The agent answers from its command loop, never from inside a model call.
const STEER_REPLY_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Beside `session.jsonl`, so it follows the conversation across processes.
const EXIT_NOTE_FILE: &str = "exit-note.txt";

/// The note the next process reads first, after one was killed by a signal it
/// was not sent by us. Plain facts and the rule that would have prevented
/// fb_IXUzjtBuA4wt; the user's own text follows it unchanged.
fn exit_note(why: &str) -> String {
    format!(
        "<genehub_notice>上一个 Agent 进程没有正常结束：{why}。这不是平台发起的停止。\
如果当时在执行 kill/pkill/killall，很可能误杀了 Agent 自己：结束进程前先排除 $GENEHUB_AGENT_PID、$GENEHUB_HOST_PID 及其祖先进程，按 PID 文件或端口定位目标，不要用宽泛的 grep | kill。\
继续之前，先确认上一轮未完成的操作做到了哪一步。</genehub_notice>\n\n"
    )
}

#[async_trait]
impl AgentSession for GenetSession {
    fn events(&self) -> LiveReader {
        self.events.subscribe().1
    }

    async fn send(&self, input: PromptInput) -> Result<String> {
        let turn_id = format!("turn_{}", uuid::Uuid::new_v4().simple());
        {
            let mut turn = self.turn.lock().expect("built-in turn");
            *turn = ActiveTurn {
                id: Some(turn_id.clone()),
                ..ActiveTurn::default()
            };
        }
        // A pipe that is already closed fails with "Broken pipe", which says
        // nothing about why the agent is gone. What it said on the way out does.
        let (method, params) = if input.text.trim() == "/compact" && input.attachments.is_empty() {
            ("compact", json!({ "turnId": turn_id }))
        } else {
            // A slash command has to stay first to be one; the note waits for
            // a message it can sit in front of.
            let note = if input.text.trim_start().starts_with('/') {
                None
            } else {
                self.exit_note.lock().await.take()
            };
            (
                "prompt",
                json!({
                    "turnId": turn_id,
                    "message": format!("{}{}", note.unwrap_or_default(), input.text),
                    "attachments": input.attachments,
                }),
            )
        };
        if let Err(broken) = self.peer.notify(method, params).await {
            let why = self
                .peer
                .diagnose(crate::channel::AGENT_LABEL, self.peer.ending().await)
                .await;
            tracing::warn!("{why} (writing the prompt failed: {broken})");
            self.turn.lock().expect("built-in turn").id = None;
            anyhow::bail!(why);
        }
        Ok(turn_id)
    }

    async fn interrupt(&self) -> Result<()> {
        {
            let mut turn = self.turn.lock().expect("built-in turn");
            turn.canceled = true;
        }
        self.peer.notify("abort", Value::Null).await
    }

    async fn steer(&self, text: &str, attachments: &[Attachment]) -> Result<bool> {
        {
            let turn = self.turn.lock().expect("built-in turn");
            if turn.id.is_none() || turn.canceled {
                return Ok(false);
            }
        }
        let params = json!({ "message": text, "attachments": attachments });
        match self.peer.call("steer", params, STEER_REPLY_BUDGET).await {
            Ok(_) => Ok(true),
            // A refusal is the ordinary race with the turn's own end.
            Err(CallError::Remote(_)) => Ok(false),
            Err(CallError::Timeout) => Err(anyhow!(
                "{} did not answer the steer within {}s",
                crate::channel::AGENT_LABEL,
                STEER_REPLY_BUDGET.as_secs()
            )),
            Err(error) => Err(error.into()),
        }
    }

    async fn close(&self) -> Result<()> {
        // Tools own separate process groups. Killing only the Agent's group
        // first can orphan them; its abort protocol drops those tool futures
        // before the terminal Live event. Keep ownership if that acknowledgement is missing.
        let (_, mut events) = self.events.subscribe();
        if self.turn.lock().expect("built-in turn").id.is_some() {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                self.interrupt().await?;
                while self.turn.lock().expect("built-in turn").id.is_some() {
                    if events.recv().await.is_none() {
                        return Err(anyhow!("agent stopped before confirming tool cancellation"));
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("agent tool cancellation is unconfirmed; cleanup can be retried")??;
        }
        // Recorded before any signal goes out: the exit it causes is ours.
        self.closing.store(true, Ordering::SeqCst);
        self.peer.close().await?;
        self.tasks.stop().await;
        Ok(())
    }

    async fn pid(&self) -> Option<u32> {
        self.peer.active_pid().await
    }

    async fn set_model(&self, model_id: &str) -> Result<()> {
        let (provider, id) = model_id
            .split_once('/')
            .ok_or_else(|| anyhow!("model id must be 'provider/id', got '{model_id}'"))?;
        self.peer
            .notify("set_model", json!({ "provider": provider, "modelId": id }))
            .await?;
        Ok(())
    }

    async fn set_mode(&self, mode_id: &str) -> Result<()> {
        // Kept accepting the old name so a client that still sends it — and a
        // session that stored its level under `mode` — keeps working.
        self.set_effort(mode_id).await
    }

    async fn set_effort(&self, effort_id: &str) -> Result<()> {
        if !THINKING_LEVELS.contains(&effort_id) {
            return Err(anyhow!("unknown thinking level '{effort_id}'"));
        }
        self.peer
            .notify("set_thinking_level", json!({ "level": effort_id }))
            .await?;
        Ok(())
    }

    async fn respond_permission(&self, _request: &str, _outcome: PermissionOutcome) -> Result<()> {
        Err(anyhow!(
            "built-in Agent interactions resume as a new turn and have no live approval channel"
        ))
    }

    fn persistence(&self) -> Option<super::PersistHandle> {
        Some(super::PersistHandle {
            agent_id: "genet".into(),
            value: json!({ "sessionFile": self.session_file }),
        })
    }
}

async fn finish_process(
    events: LiveFeed,
    turn: Arc<std::sync::Mutex<ActiveTurn>>,
    peer: Arc<Peer>,
    closing: Arc<AtomicBool>,
    note_file: PathBuf,
) {
    peer.exited().await;
    // The process died. If a turn was in flight the client is still waiting for
    // it, so fail it explicitly rather than leaving a spinner forever — and say
    // what the process said, which is the part that can be acted on.
    let ending = peer.ending().await;
    if closing.load(Ordering::SeqCst) {
        // The platform stopped it; there is nothing to explain.
        tracing::info!(?ending, "agent stopped by the platform");
        if let Some(turn_id) = turn.lock().expect("built-in turn").id.take() {
            let _ = events.send(SessionEvent::TurnFailed {
                turn_id,
                error: TurnError {
                    code: TurnErrorCode::Canceled,
                    message: format!("{} 已由平台停止", crate::channel::AGENT_LABEL),
                },
            });
        }
        events.close();
        return;
    }
    let why = peer.diagnose(crate::channel::AGENT_LABEL, ending).await;
    tracing::warn!("{why}");
    if ending.is_some_and(|ending| ending.by_signal()) {
        // The next process resumes this conversation without knowing how
        // the last one ended; the user, who saw it, should not have to say.
        let reason = ending
            .map(|e| e.describe(crate::channel::AGENT_LABEL))
            .unwrap_or_default();
        if let Err(error) = std::fs::write(&note_file, exit_note(&reason)) {
            tracing::warn!(%error, "could not leave the exit note");
        }
    }
    let mut state = turn.lock().expect("built-in turn");
    if let Some(turn_id) = state.id.take() {
        let _ = events.send(SessionEvent::TurnFailed {
            turn_id,
            error: TurnError {
                code: TurnErrorCode::AgentCrashed,
                message: why,
            },
        });
    }
    events.close();
}

struct ConfiguredModel {
    provider: String,
    id: String,
    label: String,
    api: String,
    base_url: Option<String>,
    api_key: Option<String>,
    context_window: Option<u64>,
    max_tokens: Option<u64>,
    reasoning: bool,
    input_modalities: Vec<String>,
    thinking_mode: Option<String>,
    efforts: Vec<String>,
    compat: genehub_proto::ModelCompat,
    /// Which layer each value came from (`crate::capabilities`), so a wrong
    /// guess in models.json can be traced without the settings page.
    sources: std::collections::BTreeMap<String, String>,
}

/// Turns configured providers into the models the picker offers.
///
/// Nothing is invented here any more. The provider list arrives already resolved
/// (`AppState::providers`): an address, and the models that address reported or
/// the user wrote down. A provider with a key but no models contributes nothing
/// and the settings page is where it says why — an agent picker is the wrong
/// place to explain a rejected key.
fn configured_models(providers: &ProviderMap) -> Vec<ConfiguredModel> {
    let mut models = Vec::new();
    for (provider, config) in providers {
        if config.api_key.as_deref().unwrap_or_default().is_empty() {
            continue;
        }
        // No address means no request we could honestly make. It used to mean
        // "send it to OpenAI and see".
        let Some(base_url) = config.base_url.clone().filter(|url| !url.is_empty()) else {
            continue;
        };
        let label = config.label.clone().unwrap_or_else(|| provider.clone());
        for id in &config.models {
            let resolved = crate::capabilities::resolve(provider, config, id);
            let caps = resolved.caps;
            models.push(ConfiguredModel {
                provider: provider.clone(),
                id: id.clone(),
                // `DeepSeek:deepseek-v4-flash`. The provider is in the name
                // because with several keys configured the model id alone does
                // not say whose bill this is going on, and prettified names
                // ("DeepSeek V4 Flash") do not say what to type anywhere else.
                label: format!("{label}:{id}"),
                api: config
                    .dialect
                    .clone()
                    .unwrap_or_else(|| "openai".to_string()),
                base_url: Some(base_url.clone()),
                api_key: config.api_key.clone(),
                // Discovery, endpoint rules and the user, merged; unknown
                // stays unknown rather than being claimed.
                context_window: caps.context_window,
                max_tokens: caps.max_tokens,
                reasoning: caps.reasoning.unwrap_or(false),
                input_modalities: caps.inputs.unwrap_or_default(),
                thinking_mode: caps.thinking,
                efforts: caps.efforts.unwrap_or_default(),
                compat: caps.compat.unwrap_or_default(),
                sources: resolved.sources,
            });
        }
    }
    models
}

/// Why there are no models to offer, when a key has been given.
///
/// The agent is what tells the user a turn cannot run, and left to itself it
/// says "add an API key in settings" — to someone who just did, and whose key
/// was rejected. Blaming the user for our state is the same mistake as sending
/// their DeepSeek key to OpenAI, so the provider's own refusal travels with the
/// models file.
fn why_none(providers: &ProviderMap) -> Option<String> {
    providers
        .values()
        .filter(|config| !config.api_key.as_deref().unwrap_or_default().is_empty())
        .find_map(|config| config.problem.clone())
}

/// Writes the agent's `models.json`.
///
/// This is the single seam that swaps a real provider for the test mock: only
/// `baseUrl` changes, so both modes exercise the same provider code path
/// (`docs/testing.md` §2.1).
fn write_models_file(home: &std::path::Path, providers: &ProviderMap) -> Result<()> {
    let models: Vec<Value> = configured_models(providers)
        .into_iter()
        .map(|model| {
            json!({
                "provider": model.provider,
                "id": model.id,
                "name": model.label,
                "api": model.api,
                "baseUrl": model.base_url,
                "apiKey": model.api_key,
                "contextWindow": model.context_window,
                "maxTokens": model.max_tokens,
                "reasoning": model.reasoning,
                "inputModalities": model.input_modalities,
                "thinkingMode": model.thinking_mode,
                "thinkingEfforts": model.efforts,
                "compat": model.compat,
                "capabilitySources": model.sources,
            })
        })
        .collect();
    let path = home.join("models.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&json!({ "models": models, "problem": why_none(providers) }))?,
    )
    .with_context(|| format!("writing {}", path.display()))?;
    crate::config::restrict_to_owner(&path)?;
    Ok(())
}

/// Convenience for callers that hold a single provider entry.
pub fn provider_map(entries: Vec<(&str, ProviderConfig)>) -> ProviderMap {
    entries
        .into_iter()
        .map(|(name, config)| (name.to_string(), config))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bug this pins shipped: the built-in agent reported "not installed" on
    /// every Windows machine, because we looked beside the daemon for a name the
    /// installer never writes. The platform where it broke is the one the test
    /// suite does not run on, so the platform is a parameter.
    #[test]
    fn on_windows_the_agent_is_looked_for_by_its_real_file_name() {
        assert_eq!(agent_file_name(true), format!("{}.exe", BINARY));
        assert_eq!(agent_file_name(false), BINARY);
    }

    /// And the bundle has to stage what the runtime looks for, which lives
    /// in a script this test reads rather than trusts. The script takes
    /// the names from `scripts/channel.env` — written by `scripts/channel.mjs`
    /// from the same table as `BINARY` above — so the pin here is that the
    /// staging loop consumes them. v2: the agent is an entry of the guest
    /// component, so what the bundle must stage next to the CLI is the wasm
    /// shell and the component, not a native agent binary.
    #[test]
    fn the_installer_stages_the_shell_and_the_component() {
        let script = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../desktop/scripts/bundle.mjs"),
        )
        .expect("the bundling script");
        assert!(
            script.contains("[CLI_BINARY, HOST_BINARY]"),
            "the installer no longer stages the wasm shell under its stamped name"
        );
        assert!(
            script.contains("join(binDir, COMPONENT_FILE)"),
            "the installer no longer stages the guest component"
        );
        assert!(
            script.contains("scripts/channel.env"),
            "the bundling script names the binaries itself again instead of \
             reading the channel's names"
        );
        assert!(
            script.contains("binary + exe"),
            "the installer dropped the platform suffix, so the lookup will miss"
        );
    }

    /// Found beside the daemon, which is where an installed copy is — and the
    /// only place it is, since the install directory is not on PATH.
    #[test]
    fn an_agent_next_to_the_daemon_is_found() {
        let dir = tempfile::tempdir().expect("temp dir");
        let planted = dir.path().join(agent_file_name(cfg!(windows)));
        std::fs::write(&planted, "").expect("plant the agent");

        let adapter = GenetAdapter::discover_beside(Some(dir.path().to_path_buf()));
        assert_eq!(adapter.binary.as_deref(), Some(planted.as_path()));
    }

    /// An empty directory is not a failure to report at startup: it means this
    /// copy was built without the agent, and the picker simply will not offer it.
    #[test]
    fn nothing_beside_the_daemon_and_nothing_on_path_means_not_installed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let adapter = GenetAdapter::discover_beside(Some(dir.path().to_path_buf()));
        // PATH may legitimately have one on a developer machine; the assertion is
        // only that an empty sibling directory contributes nothing.
        if let Some(found) = adapter.binary {
            assert!(!found.starts_with(dir.path()), "invented {found:?}");
        }
    }

    /// The shared peer matches a steer reply by id. A refusal means the
    /// turn did not accept the message.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_steer_waits_for_the_agents_answer() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let agent = dir.path().join("fake-agent");
        std::fs::write(
            &agent,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"ready":true}}\n' "$id" ;;
    *'"method":"steer"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      case "$line" in
        *refuse*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"not running"}}\n' "$id" ;;
        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"queued":1}}\n' "$id" ;;
      esac ;;
    *'"method":"prompt"'*)
      turn=$(printf '%s' "$line" | sed -n 's/.*"turnId":"\(turn_[0-9a-f]*\)".*/\1/p') ;;
    *'"method":"abort"'*)
      printf '{"jsonrpc":"2.0","method":"live","params":{"sessionId":"s_steer","event":{"type":"turnCanceled","turnId":"%s"}}}\n' "$turn" ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scratch = dir.path().join("w/.genehub/sessions/s_steer/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let session = GenetAdapter {
            binary: Some(agent),
        }
        .start(SessionConfig {
            session_id: "s_steer".into(),
            cwd: dir.path().to_path_buf(),
            model_id: None,
            mode_id: None,
            effort_id: None,
            fast: None,
            runtime_values: Default::default(),
            additional_system_prompt: None,
            skills_dir: None,
            front_door_cli: None,
            controller_token: None,
            scratch_dir: scratch,
            providers: Default::default(),
            python: None,
            resume: None,
        })
        .await
        .expect("the agent starts");

        assert!(
            !session.steer("nothing is running", &[]).await.unwrap(),
            "no turn, nothing to steer into"
        );
        session
            .send(PromptInput {
                text: "start".into(),
                attachments: Vec::new(),
            })
            .await
            .unwrap();
        assert!(session.steer("also the docs", &[]).await.unwrap());
        assert!(!session.steer("refuse this one", &[]).await.unwrap());
        session.close().await.unwrap();
    }

    /// §6.1: the system prompt made the agent's own command line match the
    /// patterns its commands grep for, so `ps aux | grep … | kill` found the
    /// agent. What argv used to carry now arrives as the first stdin line.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_prompt_and_the_session_path_stay_off_the_command_line() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let seen = dir.path().join("seen");
        let agent = dir.path().join("fake-agent");
        std::fs::write(
            &agent,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.args'\nIFS= read -r line\nprintf '%s' \"$line\" > '{0}.tmp'\nmv '{0}.tmp' '{0}.stdin'\nid=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\nprintf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"ready\":true}}}}\\n' \"$id\"\ncat >/dev/null\n",
                seen.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scratch = dir.path().join("w/.genehub/sessions/s_cfg/scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let adapter = GenetAdapter {
            binary: Some(agent),
        };
        let session = adapter
            .start(SessionConfig {
                session_id: "s_cfg".into(),
                cwd: dir.path().to_path_buf(),
                model_id: Some("anthropic/claude".into()),
                mode_id: None,
                effort_id: Some("high".into()),
                fast: None,
                runtime_values: Default::default(),
                additional_system_prompt: Some("kill the dev server\nGeneHub rules".into()),
                skills_dir: None,
                front_door_cli: None,
                controller_token: None,
                scratch_dir: scratch.clone(),
                providers: Default::default(),
                python: None,
                resume: None,
            })
            .await
            .expect("the agent starts");

        let stdin_file = dir.path().join("seen.stdin");
        for _ in 0..200 {
            if stdin_file.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let args = std::fs::read_to_string(dir.path().join("seen.args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(
            args,
            [
                "--mode",
                "rpc",
                "--configure-from-stdin",
                "--model",
                "anthropic/claude",
                "--thinking",
                "high"
            ]
        );
        let configure: Value =
            serde_json::from_str(&std::fs::read_to_string(&stdin_file).unwrap()).unwrap();
        assert_eq!(configure["jsonrpc"], "2.0");
        assert_eq!(configure["method"], "initialize");
        let configure = &configure["params"];
        assert_eq!(configure["genehubSessionId"], "s_cfg");
        assert_eq!(
            configure["systemPrompts"],
            json!(["kill the dev server\nGeneHub rules"])
        );
        let session_path = configure["session"].as_str().unwrap();
        assert!(session_path.ends_with("session.jsonl"), "{session_path}");
        session.close().await.unwrap();
    }

    #[test]
    fn live_terminal_events_are_bound_to_the_active_turn() {
        let events = LiveFeed::new(4);
        let (_, mut listener) = events.subscribe();
        let mut turn = ActiveTurn {
            id: Some("active".into()),
            canceled: true,
        };
        let completion = |id: &str| AgentLiveEvent {
            session_id: "session".into(),
            event: SessionEvent::TurnCompleted {
                turn_id: id.into(),
                usage: Default::default(),
                fork_checkpoint: None,
            },
        };
        turn.publish(completion("prior"), &events);
        assert!(listener.try_recv().is_none());
        assert_eq!(turn.id.as_deref(), Some("active"));
        turn.publish(completion("active"), &events);
        assert!(
            matches!(listener.try_recv().as_deref(), Some(SessionEvent::TurnCanceled { turn_id }) if turn_id == "active")
        );
        assert!(turn.id.is_none());
        turn.publish(completion("active"), &events);
        assert!(listener.try_recv().is_none());
    }

    #[test]
    fn a_provider_needs_both_a_key_and_an_address_to_offer_anything() {
        let providers = provider_map(vec![
            (
                "deepseek",
                ProviderConfig {
                    api_key: Some("sk-test".into()),
                    base_url: Some("https://api.deepseek.com/v1".into()),
                    label: Some("DeepSeek".into()),
                    models: vec!["deepseek-chat".into()],
                    ..Default::default()
                },
            ),
            (
                "anthropic",
                ProviderConfig {
                    models: vec!["claude-sonnet-4-20250514".into()],
                    ..Default::default()
                },
            ),
            (
                "kimi",
                ProviderConfig {
                    api_key: Some("sk-test".into()),
                    models: vec!["kimi-k2".into()],
                    ..Default::default()
                },
            ),
        ]);
        let models = configured_models(&providers);
        assert!(
            models.iter().all(|m| m.provider == "deepseek"),
            "offered a model we cannot reach: {:?}",
            models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].api, "openai");
    }

    /// What the picker shows. With two providers configured, `deepseek-chat`
    /// alone does not say whose key is about to be spent.
    #[test]
    fn a_model_is_named_after_the_provider_and_its_own_id() {
        let providers = provider_map(vec![(
            "deepseek",
            ProviderConfig {
                api_key: Some("sk-test".into()),
                base_url: Some("https://api.deepseek.com/v1".into()),
                label: Some("DeepSeek".into()),
                models: vec!["deepseek-v4-flash".into()],
                ..Default::default()
            },
        )]);
        let models = configured_models(&providers);
        assert_eq!(models[0].label, "DeepSeek:deepseek-v4-flash");
        assert!(models[0].reasoning, "v4-flash reasons");
    }

    #[test]
    fn the_models_file_carries_the_base_url_the_test_harness_injected() {
        let dir = tempfile::tempdir().unwrap();
        let providers = provider_map(vec![(
            "deepseek",
            ProviderConfig {
                api_key: Some("sk-test".into()),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                models: vec!["deepseek-v4-flash".into()],
                ..Default::default()
            },
        )]);
        write_models_file(dir.path(), &providers).unwrap();
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("models.json")).unwrap())
                .unwrap();
        assert_eq!(written["models"][0]["baseUrl"], "http://127.0.0.1:9/v1");
        assert_eq!(written["models"][0]["apiKey"], "sk-test");
        // DeepSeek's endpoint rule reaches the agent as compat.
        assert_eq!(written["models"][0]["compat"]["thinkingFormat"], "deepseek");
        assert_eq!(
            written["models"][0]["compat"]["requiresReasoningContent"],
            true
        );
    }

    /// §3.5: an aliased gateway model the user marked adaptive, and an official
    /// one whose capabilities came from discovery, both reach models.json in
    /// the shape the agent reads (`apps/agent/src/config.rs` `ModelConfig`).
    #[test]
    fn merged_capabilities_reach_the_models_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = ProviderConfig {
            api_key: Some("sk-test".into()),
            base_url: Some("https://gateway.example".into()),
            dialect: Some("anthropic".into()),
            models: vec!["vendor--opus".into()],
            ..Default::default()
        };
        gateway.model_capabilities.insert(
            "vendor--opus".into(),
            genehub_proto::ModelCapabilities {
                reasoning: Some(true),
                thinking: Some("adaptive".into()),
                ..Default::default()
            },
        );
        let mut official = ProviderConfig {
            api_key: Some("sk-test".into()),
            base_url: Some("https://api.anthropic.com".into()),
            dialect: Some("anthropic".into()),
            models: vec!["claude-opus-5".into()],
            ..Default::default()
        };
        official.discovered.insert(
            "claude-opus-5".into(),
            genehub_proto::ModelCapabilities {
                context_window: Some(1_000_000),
                max_tokens: Some(128_000),
                thinking: Some("adaptive".into()),
                efforts: Some(vec!["low".into(), "high".into(), "max".into()]),
                ..Default::default()
            },
        );
        let providers = provider_map(vec![("aiclick", gateway), ("anthropic", official)]);
        write_models_file(dir.path(), &providers).unwrap();
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("models.json")).unwrap())
                .unwrap();
        let find = |id: &str| {
            written["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap()
                .clone()
        };
        let alias = find("vendor--opus");
        assert_eq!(alias["thinkingMode"], "adaptive");
        assert_eq!(alias["reasoning"], true);
        assert_eq!(alias["capabilitySources"]["thinking"], "user");
        let opus = find("claude-opus-5");
        assert_eq!(opus["contextWindow"], 1_000_000);
        assert_eq!(opus["maxTokens"], 128_000);
        assert_eq!(opus["thinkingEfforts"][2], "max");
        assert_eq!(opus["capabilitySources"]["contextWindow"], "discovered");
        // The id rule says it reasons; discovery said nothing about that.
        assert_eq!(opus["reasoning"], true);
        assert_eq!(opus["capabilitySources"]["reasoning"], "rule");
    }
}
