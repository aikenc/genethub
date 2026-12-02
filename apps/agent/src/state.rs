//! Shared session state and the read-only payloads the daemon polls for.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::ModelConfig;
use crate::protocol::{Message, Usage};
use crate::rpc::Emitter;
use crate::session::Session;
use crate::skills::Skill;

/// A level-triggered cancellation signal. Unlike polling an atomic flag, a
/// waiter subscribed through `cancelled` wakes even when its underlying I/O is
/// otherwise completely idle.
pub struct Abort {
    changed: tokio::sync::watch::Sender<bool>,
}

impl Abort {
    pub fn new() -> Self {
        let (changed, _) = tokio::sync::watch::channel(false);
        Self { changed }
    }

    pub fn reset(&self) {
        self.changed.send_replace(false);
    }

    pub fn request(&self) -> bool {
        self.changed.send_replace(true)
    }

    pub fn requested(&self) -> bool {
        *self.changed.borrow()
    }

    pub async fn cancelled(&self) {
        let mut changed = self.changed.subscribe();
        let _ = changed.wait_for(|requested| *requested).await;
    }
}

/// pi `settings.retry`.
#[derive(Debug, Clone)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: crate::recovery::DEFAULT_MAX_RETRIES,
            base_delay_ms: crate::recovery::DEFAULT_RETRY_BASE_DELAY_MS,
        }
    }
}

/// pi `steeringQueue` / `followUpQueue`, both in one-at-a-time mode.
/// Steering is taken after a turn's tool results, before the next model
/// request; a follow-up only when the run would otherwise stop.
#[derive(Debug, Default)]
pub struct Queued {
    pub steering: std::collections::VecDeque<Message>,
    pub follow_up: std::collections::VecDeque<Message>,
}

impl Queued {
    pub fn len(&self) -> usize {
        self.steering.len() + self.follow_up.len()
    }

    /// The next message to inject. `stopping` admits follow-ups.
    pub fn next(&mut self, stopping: bool) -> Option<Message> {
        self.steering.pop_front().or_else(|| {
            if stopping {
                self.follow_up.pop_front()
            } else {
                None
            }
        })
    }

    /// Everything still waiting, steering first.
    pub fn drain(&mut self) -> Vec<Message> {
        self.steering
            .drain(..)
            .chain(self.follow_up.drain(..))
            .collect()
    }
}

pub struct State {
    pub emitter: Emitter,
    pub session: Session,
    pub models: Vec<ModelConfig>,
    pub current_model: Option<ModelConfig>,
    pub thinking_level: String,
    pub auto_compaction: bool,
    pub genehub_session_id: Option<String>,
    pub skills: Vec<Skill>,
    pub additional_system_prompts: Vec<String>,
    pub cwd: PathBuf,
    pub stats: Usage,
    pub streaming: bool,
    pub compacting: bool,
    pub tools_enabled: bool,
    pub abort: Arc<Abort>,
    /// The prompt currently being served, so shutdown can wait for it.
    pub running: Option<tokio::task::JoinHandle<()>>,
    pub retry: RetrySettings,
    /// Messages accepted while streaming (`steer`, `follow_up`).
    pub queued: Queued,
}

impl State {
    pub fn model_value(&self) -> Value {
        match &self.current_model {
            Some(model) => serde_json::to_value(model.to_ref()).unwrap_or(Value::Null),
            None => Value::Null,
        }
    }

    /// `PiSessionState`.
    pub fn state_value(&self) -> Value {
        let mut value = json!({
            "model": self.model_value(),
            "thinkingLevel": self.thinking_level,
            "isStreaming": self.streaming,
            "isCompacting": self.compacting,
            "autoCompactionEnabled": self.auto_compaction,
            "autoArchiveEnabled": self.auto_compaction,
            "autoRetryEnabled": self.retry.enabled,
            "sessionId": self.session.id,
            "messageCount": self.session.messages.len(),
            "pendingMessageCount": self.queued.len(),
        });
        if let Some(file) = &self.session.file {
            value["sessionFile"] = json!(file.to_string_lossy());
        }
        if let Some(name) = self.session.name() {
            value["sessionName"] = json!(name);
        }
        if let Some(usage) = self.context_usage() {
            value["contextUsage"] = usage;
        }
        value
    }

    /// `get_session_stats` payload.
    pub fn stats_value(&self) -> Value {
        let mut user_messages = 0;
        let mut assistant_messages = 0;
        let mut tool_calls = 0;
        let mut tool_results = 0;

        for message in &self.session.messages {
            match message {
                Message::User { .. } => user_messages += 1,
                Message::Assistant { content, .. } => {
                    assistant_messages += 1;
                    tool_calls += content
                        .iter()
                        .filter(|block| matches!(block, crate::protocol::Content::ToolCall { .. }))
                        .count();
                }
                Message::ToolResult { .. } => tool_results += 1,
            }
        }

        let mut value = json!({
            "sessionId": self.session.id,
            "userMessages": user_messages,
            "assistantMessages": assistant_messages,
            "toolCalls": tool_calls,
            "toolResults": tool_results,
            "totalMessages": self.session.messages.len(),
            "tokens": {
                "input": self.stats.input,
                "output": self.stats.output,
                "cacheRead": self.stats.cache_read,
                "cacheWrite": self.stats.cache_write,
                "total": self.stats.total_tokens,
            },
            "cost": self.stats.cost.total,
        });
        if let Some(file) = &self.session.file {
            value["sessionFile"] = json!(file.to_string_lossy());
        }
        if let Some(usage) = self.context_usage() {
            value["contextUsage"] = usage;
        }
        value
    }

    /// What the next request carries, not what the session has spent so far.
    /// Omitted entirely when no model or context window is known, which is what
    /// the daemon expects rather than nulls.
    fn context_usage(&self) -> Option<Value> {
        let window = self.current_model.as_ref()?.context_window?;
        if window == 0 {
            return None;
        }
        let tokens =
            crate::recovery::context_tokens(&self.session.messages, self.session.usage_floor, 0);
        Some(json!({
            "tokens": tokens,
            "contextWindow": window,
            "percent": ((tokens as f64 / window as f64) * 100.0).round(),
        }))
    }

    /// Skills double as `/skill:<name>` slash commands.
    pub fn commands_value(&self) -> Value {
        let commands: Vec<Value> = self
            .skills
            .iter()
            .map(|skill| {
                json!({
                    "name": format!("skill:{}", skill.name),
                    "description": skill.description,
                    "source": "skill",
                    "sourceInfo": { "path": skill.file_path.to_string_lossy() },
                })
            })
            .collect();
        json!({ "commands": commands })
    }

    pub fn models_value(&self) -> Value {
        let models: Vec<Value> = self
            .models
            .iter()
            .map(|model| serde_json::to_value(model.to_ref()).unwrap_or(Value::Null))
            .collect();
        json!({ "models": models })
    }

    pub fn messages_value(&self) -> Value {
        json!({ "messages": self.session.messages })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Content;
    use crate::rpc::start_writer;

    fn state() -> State {
        let cwd = PathBuf::from("/tmp");
        State {
            emitter: start_writer(None),
            session: Session::in_memory(cwd.clone()),
            models: Vec::new(),
            current_model: Some(ModelConfig {
                thinking_mode: None,
                thinking_efforts: Vec::new(),
                compat: crate::config::Compat::default(),
                provider: "fake".into(),
                id: "echo".into(),
                name: None,
                api: Some("fake".into()),
                base_url: None,
                api_key: None,
                api_key_env: None,
                context_window: Some(1000),
                max_tokens: None,
                reasoning: None,
                input_modalities: Vec::new(),
            }),
            thinking_level: "medium".into(),
            auto_compaction: true,
            genehub_session_id: None,
            additional_system_prompts: Vec::new(),
            skills: Vec::new(),
            cwd,
            stats: Usage::default(),
            streaming: false,
            compacting: false,
            tools_enabled: true,
            abort: Arc::new(Abort::new()),
            running: None,
            retry: RetrySettings::default(),
            queued: Queued::default(),
        }
    }

    #[tokio::test]
    async fn state_payload_has_the_fields_the_daemon_reads() {
        let state = state();
        let value = state.state_value();
        assert_eq!(value["thinkingLevel"], "medium");
        assert_eq!(value["isStreaming"], false);
        assert_eq!(value["messageCount"], 0);
        assert_eq!(value["model"]["provider"], "fake");
        // In-memory sessions have no file, and the field must be absent.
        assert!(value.get("sessionFile").is_none());
    }

    #[tokio::test]
    async fn stats_count_messages_by_role() {
        let mut state = state();
        state.session.append_message(Message::user("hi"));
        state.session.append_message(Message::Assistant {
            content: vec![Content::ToolCall {
                id: "a".into(),
                name: "ls".into(),
                arguments: json!({}),
            }],
            api: "fake".into(),
            provider: "fake".into(),
            model: "echo".into(),
            usage: Usage::default(),
            stop_reason: crate::protocol::StopReason::ToolUse,
            error_message: None,
            timestamp: 0,
        });
        state.session.append_message(Message::ToolResult {
            tool_call_id: "a".into(),
            tool_name: "ls".into(),
            content: vec![Content::text("out")],
            details: None,
            is_error: false,
            timestamp: 0,
        });

        let value = state.stats_value();
        assert_eq!(value["userMessages"], 1);
        assert_eq!(value["assistantMessages"], 1);
        assert_eq!(value["toolCalls"], 1);
        assert_eq!(value["toolResults"], 1);
        assert_eq!(value["totalMessages"], 3);
        assert_eq!(value["cost"], 0.0);
    }

    #[tokio::test]
    async fn abort_wakes_a_waiter_and_reset_clears_the_level() {
        let abort = Arc::new(Abort::new());
        let waiting = {
            let abort = abort.clone();
            tokio::spawn(async move { abort.cancelled().await })
        };
        tokio::task::yield_now().await;
        assert!(!abort.request());
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("the cancellation wakes an idle waiter")
            .unwrap();
        assert!(abort.requested());
        abort.reset();
        assert!(!abort.requested());
    }

    #[tokio::test]
    async fn context_usage_reports_the_live_context_not_cumulative_spend() {
        let mut state = state();
        // Spend across many requests must not read as a full window.
        state.stats.input = 50_000;
        state.session.append_message(Message::user("hi"));
        state.session.append_message(Message::Assistant {
            content: vec![Content::text("hello")],
            api: "fake".into(),
            provider: "fake".into(),
            model: "echo".into(),
            usage: Usage {
                token_usage_reported: true,
                input: 300,
                output: 20,
                total_tokens: 320,
                ..Usage::default()
            },
            stop_reason: crate::protocol::StopReason::Stop,
            error_message: None,
            timestamp: 0,
        });
        let value = state.state_value();
        assert_eq!(value["contextUsage"]["tokens"], 320);
        assert_eq!(value["contextUsage"]["percent"], 32.0);
        assert_eq!(value["autoArchiveEnabled"], true);
    }

    #[tokio::test]
    async fn context_usage_is_omitted_without_a_context_window() {
        let mut state = state();
        state.current_model.as_mut().unwrap().context_window = None;
        assert!(state.state_value().get("contextUsage").is_none());
    }

    #[tokio::test]
    async fn skills_are_exposed_as_slash_commands() {
        let mut state = state();
        state.skills.push(Skill {
            name: "demo".into(),
            description: "Demo skill".into(),
            file_path: PathBuf::from("/skills/demo/SKILL.md"),
            base_dir: PathBuf::from("/skills/demo"),
            disable_model_invocation: false,
            paths: Vec::new(),
        });
        let value = state.commands_value();
        assert_eq!(value["commands"][0]["name"], "skill:demo");
        assert_eq!(value["commands"][0]["source"], "skill");
    }
}
