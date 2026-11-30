//! Talking to an agent from the command line.
//!
//! This is the mutating half of the session surface, kept out of `query.rs` so
//! that module's read-only guarantee stays a guarantee. What it drives is the
//! ordinary session machinery — create, subscribe, send, resume — so a
//! conversation started here is a real session: it persists, it appears in the
//! workbench, another device can take it over, and a dropped connection can
//! read its persisted rounds. There is deliberately no one-shot stateless chat path, because a
//! second kind of session is a second set of rules for everything that reads
//! one (`genet-remote-execution.md` §6.2).

use std::time::Duration;

use genehub_proto::{
    PermissionAnswerArgs, PermissionOptionKind, PermissionOutcome, PermissionRequest,
    PermissionRequestKind, SessionEvent, SessionMetaPatch, SessionMetaUpdateArgs,
    SessionRuntimeArgs, SessionRuntimeChange, SessionSnapshot, SessionSummary, TurnError,
};
use serde_json::{json, Value};

use crate::agent_routing::missing_tags;

use super::generic::{command_arguments, required_session_id};
use super::output::{self, CliFailure};
use super::query;
use super::rpc::{JsonFrames, Rpc};
use super::target::Selection;
use super::{EXIT_FAILED, EXIT_OK, EXIT_UNREACHABLE};

/// How a wait ended. Only `Completed` is a success; everything else leaves
/// something for the caller to do, and the exit code has to say so.
#[derive(Debug)]
enum Outcome {
    Completed {
        turn_id: String,
    },
    Failed {
        turn_id: String,
        error: TurnError,
    },
    Canceled {
        turn_id: String,
    },
    /// The turn stopped at a question the CLI must not answer on the user's
    /// behalf (`genet-remote-execution.md` §6.4).
    Waiting(Box<PermissionRequest>),
    /// A second Ctrl-C. The session keeps running in the daemon.
    Detached,
    TimedOut,
    Disconnected,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Run {
    system: bool,
    message_id: Option<String>,
    creation_id: Option<String>,
    prepare_only: bool,
    task_run_id: Option<String>,
    agent_id: Option<String>,
    #[serde(deserialize_with = "prompt_words")]
    prompt: String,
    session_id: Option<String>,
    workspace_id: Option<String>,
    cwd: Option<String>,
    model_id: Option<String>,
    mode_id: Option<String>,
    effort_id: Option<String>,
    title: Option<String>,
    labels: Vec<String>,
    description: Option<String>,
    /// `--tag`: resolve the Agent and model from machine routing at creation
    /// instead of naming them. Empty means a concrete `--agent`.
    tags: Vec<String>,
    /// `--media`: the daemon's own media tags (`图片理解`, `视频理解`).
    #[serde(rename = "media")]
    media_tags: Vec<String>,
    wait: Option<bool>,
    resume_hint: Option<u64>,
    auto_approve: bool,
    open_workspace: bool,
    timeout: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Run(Box<Run>),
    Respond(RespondArgs),
    Model(ModelArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RespondArgs {
    session_id: String,
    request_id: String,
    option_id: Option<String>,
    text: Option<String>,
    question_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelArgs {
    session_id: String,
    model_id: Option<String>,
    effort_id: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    media: Vec<String>,
}

/// Execute an explicit conversation command or the bare Agent shortcut.
pub async fn dispatch(head: &str, args: &[String], selection: &Selection) -> i32 {
    let command = match head {
        "agent" => parse_agent(args, selection),
        "session" => parse_session(args, selection),
        agent_id => parse_sugar(agent_id, args, selection),
    };
    match command {
        Ok(command) => execute(command, selection).await,
        Err(error) => output::fail(error),
    }
}

fn parse_sugar(
    agent_id: &str,
    args: &[String],
    selection: &Selection,
) -> Result<Command, CliFailure> {
    let mut run = Run::parse(args, selection)?.validate(None, true)?;
    if !run.tags.is_empty() {
        return Err(CliFailure::invalid_args(
            "--tag lets routing choose the Agent: use genet agent run --tag, not genet <agentId>",
        ));
    }
    run.agent_id = Some(agent_id.to_string());
    Ok(Command::Run(Box::new(run)))
}

fn parse_agent(args: &[String], selection: &Selection) -> Result<Command, CliFailure> {
    match args.first().map(String::as_str) {
        Some("run") => {
            let options = Run::parse(&args[1..], selection)?;
            let agent_id = options.agent_id.clone();
            let run = options.validate(agent_id, true)?;
            if run.agent_id.is_none() && run.session_id.is_none() && run.tags.is_empty() {
                return Err(CliFailure::invalid_args(
                    "genet agent run needs --agent <id>, --tag <tier> to let routing choose, or --session <id> to continue one",
                ));
            }
            Ok(Command::Run(Box::new(run)))
        }
        _ => Err(CliFailure::invalid_args(
            "usage: genet agent list [--routes [--tag <tier>]... [--media image|video]] | show <id> | action <id> <action> | reload <id> | reset <id> | test <id> [--live] | logs <id> [--lines N] | run --agent <id> \"<prompt>\"",
        )),
    }
}

/// The one place a `--media` word becomes the daemon's media tag, so
/// `agent list`, `agent run` and `session model` cannot disagree on it.
fn media_tag(word: &str) -> Result<String, CliFailure> {
    match word {
        "image" => Ok(crate::agent_routing::TAG_IMAGE.to_string()),
        "video" => Ok(crate::agent_routing::TAG_VIDEO.to_string()),
        other => Err(CliFailure::invalid_args(format!(
            "--media takes image or video, got {other}"
        ))),
    }
}

/// `--media` may name both media, but not the same one twice.
fn media_tags(words: &[String]) -> Result<Vec<String>, CliFailure> {
    let mut tags = Vec::new();
    for word in words {
        let tag = media_tag(word)?;
        if tags.contains(&tag) {
            return Err(CliFailure::invalid_args(format!(
                "--media {word} was given twice"
            )));
        }
        tags.push(tag);
    }
    Ok(tags)
}

/// Tiers are checked here with the daemon's own rules, before anything is
/// created, so a bad tier cannot leave a session behind.
fn tiers(tags: &[String]) -> Result<Vec<String>, CliFailure> {
    crate::agent_routing::validate_selected_tags(tags.to_vec())
        .map_err(|error| CliFailure::invalid_args(error.to_string()))
}

/// An explicit route request with no tag represents every available route.
pub(super) fn inventory_tags(args: Value) -> Result<Option<Vec<String>>, CliFailure> {
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Filters {
        routes: bool,
        tags: Vec<String>,
        media: Vec<String>,
    }
    let Filters {
        routes,
        tags,
        media,
    } = serde_json::from_value(args)
        .map_err(|error| CliFailure::invalid_args(error.to_string()))?;
    if !routes && tags.is_empty() && media.is_empty() {
        return Ok(None);
    }
    let mut tags = if tags.is_empty() { tags } else { tiers(&tags)? };
    tags.extend(media_tags(&media)?);
    Ok(Some(tags))
}

fn parse_session(args: &[String], selection: &Selection) -> Result<Command, CliFailure> {
    let verb = args.first().map(String::as_str).unwrap_or_default();
    let session_id = required_session_id(args.get(1), verb)?;
    match verb {
        "send" => {
            let mut run = Run::parse(&args[2..], selection)?.validate(None, false)?;
            run.session_id = Some(session_id.to_owned());
            Ok(Command::Run(Box::new(run)))
        }
        "respond" => {
            let respond: RespondArgs = command_arguments("session.respond", &args[1..])?;
            if respond.option_id.is_some() == respond.text.is_some() {
                return Err(CliFailure::invalid_args(
                    "give either --choose <optionId> or --text",
                ));
            }
            Ok(Command::Respond(respond))
        }
        "model" => {
            let mut model: ModelArgs = command_arguments("session.model", &args[1..])?;
            let routed = !model.tags.is_empty();
            if routed == (model.model_id.is_some() || model.effort_id.is_some())
                || (!routed && !model.media.is_empty())
            {
                return Err(CliFailure::invalid_args(super::generic::command_synopsis(
                    "session.model",
                )));
            }
            if routed {
                model.tags = tiers(&model.tags)?;
            }
            model.media = media_tags(&model.media)?;
            Ok(Command::Model(model))
        }
        _ => Err(CliFailure::invalid_args(format!(
            "unknown session command: {verb}"
        ))),
    }
}

fn prompt_words<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let words = <Vec<String> as serde::Deserialize>::deserialize(decoder)?;
    Ok(words.join(" ").trim().to_owned())
}

impl Run {
    fn parse(args: &[String], selection: &Selection) -> Result<Self, CliFailure> {
        let mut run: Self = command_arguments("agent.run", args)?;
        run.cwd = selection.cwd.clone();
        Ok(run)
    }

    fn validate(
        mut self,
        agent_id: Option<String>,
        creates_session: bool,
    ) -> Result<Self, CliFailure> {
        if self.workspace_id.is_some() && self.cwd.is_some() {
            return Err(CliFailure::invalid_args(
                "--workspace and --cwd are two answers to the same question; give one",
            ));
        }
        if self.prompt.is_empty() {
            return Err(CliFailure::invalid_args(
                "nothing to say; pass the prompt as an argument or with --message",
            ));
        }
        if self.prepare_only
            && (!creates_session || self.creation_id.is_none() || self.wait == Some(true))
        {
            return Err(CliFailure::invalid_args(
                "--prepare-only requires a new session, --creation-id and --no-wait",
            ));
        }
        if self.creation_id.is_some() && !creates_session {
            return Err(CliFailure::invalid_args(
                "--creation-id applies only to a new session",
            ));
        }
        if self.message_id.is_some() && self.wait == Some(true) {
            return Err(CliFailure::invalid_args("durable --message-id returns acceptance; use --no-wait and inspect the Session for answers"));
        }
        if self.task_run_id.is_some() && self.message_id.is_none() {
            return Err(CliFailure::invalid_args("--task-run requires --message-id"));
        }
        // Checked before anything is created, so a bad label cannot leave a
        // new session behind without its prompt.
        crate::session::store::apply_session_labels(&[], &self.labels, &[])
            .map_err(CliFailure::invalid_args)?;
        if self.system && self.message_id.is_none() {
            // A notice into a live session must carry a stable id: the sender may retry and the notice must
            // not be delivered twice. Creating a session is different: there is nothing to retry against, and
            // older scripts start their background sessions without an id, so derive one from the content.
            if !creates_session {
                return Err(CliFailure::invalid_args(
                    "a --system notice requires --message-id: a notice that cannot be retried safely is not durable",
                ));
            }
            self.message_id = Some(derived_message_id(&[
                self.agent_id.as_deref().unwrap_or(""),
                self.workspace_id.as_deref().unwrap_or(""),
                self.cwd.as_deref().unwrap_or(""),
                &self.prompt,
            ]));
        }
        if self.system && self.task_run_id.is_some() {
            return Err(CliFailure::invalid_args(
                "a --system notice cannot carry --task-run: a system notice is not a Run's notice",
            ));
        }
        self.media_tags = media_tags(&self.media_tags)?;
        if !self.tags.is_empty() {
            if agent_id.is_some()
                || self.model_id.is_some()
                || self.mode_id.is_some()
                || self.session_id.is_some()
            {
                return Err(CliFailure::invalid_args(
                    "--tag lets routing choose the Agent and model: it cannot be combined with --agent, --model, --mode or --session",
                ));
            }
            self.tags = tiers(&self.tags)?;
        }
        if self.tags.is_empty() && !self.media_tags.is_empty() {
            return Err(CliFailure::invalid_args(
                "--media narrows a --tag route: give --tag too, or name the model yourself",
            ));
        }
        self.agent_id = agent_id;
        Ok(self)
    }

    fn awaits_turn(&self) -> bool {
        self.wait.unwrap_or(self.message_id.is_none())
    }
}

/// A stable id for a notice nobody named: the same words to the same target always collide and are dropped,
/// so a retried start cannot deliver the same first turn twice.
fn derived_message_id(parts: &[&str]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for part in parts {
        std::hash::Hash::hash(part, &mut hasher);
    }
    format!("x.{:016x}", std::hash::Hasher::finish(&hasher))
}

async fn execute(command: Command, selection: &Selection) -> i32 {
    let dedicated = matches!(&command, Command::Run(run) if run.awaits_turn());
    let rpc = match query::connect_target(selection, dedicated).await {
        Ok(rpc) => rpc,
        Err(error) => return output::fail(error),
    };
    let result = match command {
        Command::Run(run) => run_conversation(&rpc, *run, selection.machine.is_none()).await,
        Command::Respond(args) => respond(&rpc, args)
            .await
            .map(|data| output::succeed("session.respond", data)),
        Command::Model(args) => set_model(&rpc, args)
            .await
            .map(|data| output::succeed("session.model", data)),
    };
    result.unwrap_or_else(output::fail)
}

/// One line per route, in the shape the router uses, so an Agent can choose
/// without reading every model of every Agent. `default` marks the model an
/// Agent starts with when nobody names one.
pub(super) fn routes_of(agents: &[genehub_proto::AgentInfo], required: Vec<String>) -> Value {
    let required = crate::agent_routing::normalize_tags(required);
    let mut routes = Vec::new();
    for agent in agents {
        for route in agent.routes.as_deref().unwrap_or_default() {
            if missing_tags(&route.tags, &required).next().is_none() {
                routes.push(json!({
                    "agentId": agent.id,
                    "modelId": route.model_id,
                    "tags": route.tags,
                    "cost": route.cost,
                    "default": route.model_id.is_some() && route.model_id == agent.catalog.default_model,
                }));
            }
        }
    }
    json!({ "routes": routes })
}

/// `genet session model`. A concrete model is pinned on the session's own
/// Agent; a routed session is refused, because its model is decided again at
/// every send and the pin would be undone by the next one.
async fn set_model(rpc: &Rpc, args: ModelArgs) -> Result<Value, CliFailure> {
    let ModelArgs {
        ref session_id,
        model_id,
        effort_id,
        tags,
        media: media_tags,
    } = args;
    if !tags.is_empty() {
        let summary = rpc
            .action(
                "session.route",
                json!({
                    "sessionId": session_id, "tags": tags, "mediaTags": media_tags,
                }),
            )
            .await?;
        return Ok(model_view(&summary));
    }
    let current = session_summary(rpc, session_id).await?;
    if !current.routing_tags.is_empty() {
        return Err(CliFailure::business(
            "sessionRouted",
            format!(
                "会话 {session_id} 由标签 {} 路由，每次发送都会重新选择模型，直接指定的模型会被下一次发送覆盖；要换档位请用 --tag，要固定模型请新建会话",
                current.routing_tags.join(" + ")
            ),
            Some(json!({"sessionId": session_id, "routingTags": current.routing_tags})),
        ));
    }
    let mut summary = current;
    use SessionRuntimeChange::{Effort, Model};
    for change in [
        model_id.map(|model_id| Model { model_id }),
        effort_id.map(|effort_id| Effort { effort_id }),
    ]
    .into_iter()
    .flatten()
    {
        summary = configure_runtime(rpc, session_id, change).await?;
    }
    Ok(model_view(&summary))
}

async fn session_summary(rpc: &Rpc, session_id: &str) -> Result<SessionSummary, CliFailure> {
    rpc.read_data("session.summary", Some(json!({"sessionId": session_id})))
        .await
        .map_err(CliFailure::from)
}

async fn session_snapshot(rpc: &Rpc, session_id: &str) -> Result<SessionSnapshot, CliFailure> {
    rpc.read_data(
        "session.history",
        Some(json!({"sessionId": session_id, "recentRounds": 0})),
    )
    .await
    .map_err(CliFailure::from)
}

async fn configure_runtime(
    rpc: &Rpc,
    session_id: &str,
    change: SessionRuntimeChange,
) -> Result<SessionSummary, CliFailure> {
    let args = SessionRuntimeArgs {
        session_id: session_id.into(),
        change,
    };
    rpc.action("session.configure", json!(args))
        .await
        .map_err(CliFailure::from)
}

fn model_view(summary: &SessionSummary) -> Value {
    json!({
        "sessionId": summary.id,
        "agentId": summary.agent_id,
        "modelId": summary.model_id,
        "effortId": summary.effort_id,
        "routingTags": summary.routing_tags,
        "mediaTags": summary.media_tags,
    })
}

async fn respond(rpc: &Rpc, args: RespondArgs) -> Result<Value, CliFailure> {
    let RespondArgs {
        ref session_id,
        ref request_id,
        option_id,
        text,
        question_id,
    } = args;
    let (choose, text, question) = (
        option_id.as_deref(),
        text.as_deref(),
        question_id.as_deref(),
    );
    let outcome = match (choose, text) {
        (Some(option_id), None) => PermissionOutcome::Selected {
            option_id: option_id.to_string(),
        },
        (None, Some(text)) => {
            let questions = session_snapshot(rpc, session_id)
                .await?
                .pending_permissions
                .into_iter()
                .find(|request| request.id == *request_id)
                .and_then(|request| request.questions)
                .unwrap_or_default();
            let ids = questions
                .iter()
                .map(|question| question.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let question_id = match (question, questions.as_slice()) {
                (Some(given), _) if questions.iter().any(|item| item.id == given) => {
                    given.to_string()
                }
                (Some(given), _) => {
                    return Err(CliFailure::invalid_args(format!(
                        "--question '{given}' is not one of this request's questions: {ids}"
                    )))
                }
                (None, []) => {
                    return Err(CliFailure::invalid_args(format!(
                        "request '{request_id}' has no question to answer with --text"
                    )))
                }
                (None, [only]) => only.id.clone(),
                (None, _) => {
                    return Err(CliFailure::invalid_args(format!(
                        "request '{request_id}' has several questions; name one with --question <id>: {ids}"
                    )))
                }
            };
            // No option picked: everything the person typed is the answer.
            PermissionOutcome::Answered {
                answers: vec![genehub_proto::InteractionAnswer {
                    question_id,
                    selected_option_ids: Vec::new(),
                    freeform_text: Some(text.to_string()),
                }],
            }
        }
        _ => {
            return Err(CliFailure::invalid_args(
                "genet session respond needs --request <id> and either --choose <optionId> or --text \"...\"",
            ))
        }
    };
    answer_permission(rpc, session_id, request_id, outcome).await?;
    Ok(json!({
        "sessionId": session_id,
        "requestId": request_id,
        "chose": choose,
        "text": text,
    }))
}

async fn answer_permission(
    rpc: &Rpc,
    session_id: &str,
    request_id: &str,
    outcome: PermissionOutcome,
) -> Result<(), CliFailure> {
    let args = PermissionAnswerArgs {
        session_id: session_id.into(),
        request_id: request_id.into(),
        outcome,
    };
    rpc.action("session.respondPermission", json!(args))
        .await
        .map_err(CliFailure::from)
}

async fn run_conversation(rpc: &Rpc, run: Run, here: bool) -> Result<i32, CliFailure> {
    let mut session = match run.session_id.as_deref() {
        Some(session_id) => attach(rpc, session_id, run.agent_id.as_deref()).await?,
        None => create(rpc, &run, here).await?,
    };
    if !run.labels.is_empty() || run.description.is_some() {
        let args = SessionMetaUpdateArgs {
            session_id: session.id,
            change: SessionMetaPatch {
                add: (!run.labels.is_empty()).then(|| run.labels.clone()),
                text: run.description.clone(),
                ..Default::default()
            },
        };
        session = rpc.action("session.updateMeta", json!(args)).await?;
    }

    // Subscribing before sending is what makes the stream gap-free: a turn that
    // starts and finishes between the two calls would otherwise be invisible.
    let live = if run.awaits_turn() {
        let (base, frames) = rpc
            .follow_live(genehub_proto::LiveOpen {
                session_id: session.id.clone(),
            })
            .await?;
        let snapshot = session_snapshot(rpc, &session.id).await?;
        let seq = snapshot.seq;
        if seq < base {
            return Err(CliFailure::business(
                "connectionUnavailable",
                "invalid live history revision",
                None,
            ));
        }
        opened(&session, Some(&snapshot), run.session_id.is_some());
        if let Some(hint) = run.resume_hint {
            // There can be one running round. Find the latest settled
            // boundary so the recovered history never overlaps that round.
            let history: genehub_proto::SessionRoundPage = rpc
                .read_data(
                    "session.history",
                    Some(json!({"sessionId": session.id, "layer": "rounds", "limit": 2})),
                )
                .await?;
            let settled = history
                .rounds
                .iter()
                .rev()
                .find(|round| round.outcome != genehub_proto::RoundLayerOutcome::Running);
            output::succeed(
                "session.desync",
                json!({
                    "sessionId": session.id, "resumeHint": hint, "seq": seq, "reset": true,
                    "throughRoundId": settled.map(|round| &round.round_id),
                    "recovery": ["session rounds", "session narrative"],
                }),
            );
        }
        Some((frames, base, seq, super::flow_output()?))
    } else {
        if !run.prepare_only {
            opened(&session, None, run.session_id.is_some());
        }
        None
    };

    if let Some(effort_id) = run.effort_id {
        configure_runtime(rpc, &session.id, SessionRuntimeChange::Effort { effort_id }).await?;
    }

    if run.prepare_only {
        return Ok(output::succeed(
            "session.created",
            json!({"sessionId": session.id, "prepared": true, "status": session.status}),
        ));
    }
    let origin = if run.system {
        Some(genehub_proto::InputOrigin {
            machine_id: String::new(),
            machine_name: None,
            session_id: "system".into(),
        })
    } else {
        caller_origin()
    };
    rpc.action::<()>(
        "session.send",
        json!({
            "messageId": run.message_id, "taskRunId": run.task_run_id,
            "sessionId": session.id, "text": run.prompt, "origin": origin,
        }),
    )
    .await?;

    let Some((mut frames, base, seq, sink)) = live else {
        return Ok(output::succeed(
            "session.result",
            json!({"sessionId": session.id, "messageId": run.message_id, "status": if run.message_id.is_some() { "accepted" } else { "running" }, "waited": false}),
        ));
    };
    let outcome = pump(
        rpc,
        &mut frames,
        &session.id,
        run.auto_approve,
        run.timeout,
        (base, seq),
        &sink,
    )
    .await;
    Ok(report(&session.id, outcome))
}

/// The Agent Session this CLI runs in, declared to whichever daemon receives
/// the send. A remote daemon cannot see the caller's local identity, so without
/// this its Agent would read another Agent's text as the Human's.
fn caller_origin() -> Option<genehub_proto::InputOrigin> {
    let crate::authz::Principal::SessionController { session_id, .. } = super::caller_principal()
    else {
        return None;
    };
    let state = super::local_state().ok()?;
    Some(genehub_proto::InputOrigin {
        machine_id: state.machine.machine_id.clone(),
        machine_name: Some(crate::link::default_display_name()),
        session_id,
    })
}

fn opened(session: &SessionSummary, snapshot: Option<&SessionSnapshot>, attached: bool) {
    let mut data = json!({
        "sessionId": session.id,
        "workspaceId": session.workspace_id,
        "agentId": session.agent_id,
        "modelId": session.model_id,
    });
    if let Some(snapshot) = snapshot {
        data["status"] = json!(snapshot.summary.status);
        data["seq"] = json!(snapshot.seq);
        data["pendingPermissions"] = json!(snapshot.pending_permissions);
    }
    output::succeed(
        if attached {
            "session.attached"
        } else {
            "session.created"
        },
        data,
    );
}

async fn attach(
    rpc: &Rpc,
    session_id: &str,
    expected_agent: Option<&str>,
) -> Result<SessionSummary, CliFailure> {
    let snapshot = session_snapshot(rpc, session_id).await?;
    if let Some(expected) = expected_agent {
        if expected != snapshot.summary.agent_id {
            return Err(CliFailure::invalid_args(format!(
                "session {session_id} belongs to {}, not {expected}; drop the agent name to \
                 continue it",
                snapshot.summary.agent_id
            )));
        }
    }
    Ok(snapshot.summary)
}

async fn create(rpc: &Rpc, run: &Run, here: bool) -> Result<SessionSummary, CliFailure> {
    let route = if run.tags.is_empty() {
        let agent_id = run
            .agent_id
            .clone()
            .ok_or_else(|| CliFailure::invalid_args("no agent named"))?;
        genehub_proto::SessionCreationRoute::Concrete {
            agent_id,
            model_id: run.model_id.clone(),
            mode_id: run.mode_id.clone(),
            effort_id: None,
            fast: None,
            runtime_values: None,
        }
    } else {
        genehub_proto::SessionCreationRoute::Tags {
            tags: run.tags.clone(),
            media_tags: run.media_tags.clone(),
        }
    };
    let (workspace_id, cwd) = resolve_workspace(rpc, run, here).await?;
    let args = genehub_proto::SessionCreateArgs {
        creation_id: run.creation_id.clone(),
        workspace_id,
        cwd,
        title: run.title.clone(),
        route,
    };
    rpc.action("session.create", json!(args))
        .await
        .map_err(CliFailure::from)
}

/// Turns `--workspace` or `--cwd` into the pair the daemon wants.
///
/// A `--cwd` inside a registered workspace keeps that workspace and starts the
/// agent in that directory, rather than registering a second workspace per
/// directory — one repository should not fragment into a workspace per
/// subdirectory just because tasks ran in different places inside it.
async fn resolve_workspace(
    rpc: &Rpc,
    run: &Run,
    here: bool,
) -> Result<(String, Option<String>), CliFailure> {
    let located =
        super::place::locate(rpc, run.workspace_id.clone(), run.cwd.as_deref(), here).await?;
    let uncovered = match located {
        super::place::Located::In { workspace_id, cwd } => return Ok((workspace_id, cwd)),
        super::place::Located::Uncovered(path) => path,
    };
    if !run.open_workspace {
        return Err(CliFailure::business(
            "targetNotFound",
            format!(
                "no workspace on the machine that answered contains {}; open it there first, \
                 or pass --workspace <id>",
                uncovered.display()
            ),
            Some(json!({"cwd": uncovered.to_string_lossy()})),
        ));
    }
    let call = genehub_proto::Call::from_arguments(
        "workspace.open",
        json!({"root": uncovered.to_string_lossy()}),
    )
    .map_err(|error| CliFailure::invalid_args(error.to_string()))?;
    let workspace: genehub_proto::WorkspaceInfo = rpc
        .call_result(
            &call,
            Some("the daemon answered workspace.open with something other than a workspace"),
        )
        .await?;
    Ok((workspace.id, None))
}

async fn pump(
    rpc: &Rpc,
    frames: &mut JsonFrames,
    session_id: &str,
    auto_approve: bool,
    timeout: Option<u64>,
    (mut revision, snapshot_revision): (u64, u64),
    sink: &tokio::sync::mpsc::UnboundedSender<super::CliRecord>,
) -> Outcome {
    let mut interrupts = 0u8;
    let deadline =
        timeout.map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds));
    let mut receipt = None;
    loop {
        let event = tokio::select! {
            event = async {
                super::confirm_flow(&mut receipt).await;
                frames.next::<SessionEvent>().await
            } => event,
            _ = wait_interrupt() => {
                interrupts += 1;
                // The session runs in the daemon, so quitting here would leave
                // an agent editing files with nobody watching. The first Ctrl-C
                // asks it to stop and keeps waiting for the turn to wind down.
                if interrupts == 1 {
                    super::emit_stderr(
                        "interrupting; press Ctrl-C again to leave the session running in the daemon",
                    );
                    let _ = rpc.action::<()>("session.interrupt", json!({"sessionId": session_id})).await;
                    continue;
                }
                return Outcome::Detached;
            }
            _ = expire(deadline) => return Outcome::TimedOut,
        };
        let event = match event {
            Ok(Some(event)) => event,
            _ => return Outcome::Disconnected,
        };
        revision += 1;
        if revision <= snapshot_revision {
            continue;
        }
        receipt = super::queue_flow(
            sink,
            output::envelope(
                "session.event",
                json!({"seq": revision, "sessionId": session_id, "event": event}),
            )
            .to_string(),
        );
        match event {
            SessionEvent::TurnCompleted { turn_id, .. } => return Outcome::Completed { turn_id },
            SessionEvent::TurnFailed { turn_id, error } => {
                return Outcome::Failed { turn_id, error }
            }
            SessionEvent::TurnCanceled { turn_id } => return Outcome::Canceled { turn_id },
            SessionEvent::PermissionRequested { request } => {
                let Some(option) = automatic_answer(&request, auto_approve) else {
                    return Outcome::Waiting(Box::new(request));
                };
                let outcome = PermissionOutcome::Selected { option_id: option };
                let _ = answer_permission(rpc, session_id, &request.id, outcome).await;
            }
            _ => {}
        }
    }
}

async fn expire(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What to answer without a person present, or `None` to stop and report.
///
/// Nobody is watching a non-interactive run, so an approval is refused unless
/// the caller opted in for this one invocation. A question is different: it has
/// no refusal, and guessing an answer would put words in the user's mouth, so
/// it always stops (`genet-remote-execution.md` §6.6).
fn automatic_answer(request: &PermissionRequest, auto_approve: bool) -> Option<String> {
    if request.kind != PermissionRequestKind::Permission {
        return None;
    }
    let wanted = if auto_approve {
        PermissionOptionKind::AllowOnce
    } else {
        PermissionOptionKind::Reject
    };
    request
        .options
        .iter()
        .find(|option| option.kind == wanted)
        .map(|option| option.id.clone())
}

fn report(session_id: &str, outcome: Outcome) -> i32 {
    let (status, exit, mut data) = match outcome {
        Outcome::Completed { turn_id } => ("completed", EXIT_OK, json!({"turnId": turn_id})),
        Outcome::Failed { turn_id, error } => (
            "failed",
            EXIT_FAILED,
            json!({"turnId": turn_id, "error": error}),
        ),
        Outcome::Canceled { turn_id } => ("canceled", EXIT_FAILED, json!({"turnId": turn_id})),
        Outcome::Waiting(request) => (
            "waiting",
            EXIT_FAILED,
            json!({
                "pendingRequest": request,
                "resume": format!("genet session respond {session_id} --request <id> --choose <optionId>"),
            }),
        ),
        Outcome::Detached => (
            "detached",
            EXIT_FAILED,
            json!({"note": "the session is still running in the daemon"}),
        ),
        Outcome::TimedOut => (
            "timedOut",
            EXIT_FAILED,
            json!({"note": "the session is still running in the daemon"}),
        ),
        Outcome::Disconnected => (
            "disconnected",
            EXIT_UNREACHABLE,
            json!({"note": "the daemon connection closed mid-turn; resubscribe with --since-seq"}),
        ),
    };
    data["sessionId"] = json!(session_id);
    data["status"] = json!(status);
    data["waited"] = json!(true);
    // A turn that failed is not a CLI failure: the command did exactly what it
    // was asked and observed the outcome. The terminal line therefore stays
    // `session.result`, which has somewhere to put the session and turn ids,
    // and the exit code carries the verdict.
    output::succeed("session.result", data);
    exit
}

async fn wait_interrupt() {
    #[cfg(not(target_family = "wasm"))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    #[cfg(target_family = "wasm")]
    {
        // The native CLI owns the tty. Closing /cli is how a user walks away;
        // the guest has no signal stream of its own.
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genehub_proto::PermissionOption;

    #[tokio::test]
    async fn interrupting_output_admission_keeps_the_already_queued_event() {
        let (sink, mut records) = tokio::sync::mpsc::unbounded_channel();
        let mut receipt = super::super::queue_flow(&sink, "one event".into());

        tokio::select! {
            biased;
            _ = super::super::confirm_flow(&mut receipt) => panic!("output was not acknowledged"),
            _ = std::future::ready(()) => {},
        }

        let super::super::CliRecord::Frame { line, accepted } = records.try_recv().unwrap() else {
            panic!("expected an acknowledged output record");
        };
        assert_eq!(line, "one event");
        assert!(records.is_empty());
        accepted.send(()).unwrap();
        assert!(super::super::confirm_flow(&mut receipt).await);
        assert!(receipt.is_none());
    }

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    fn selection(cwd: Option<&str>) -> Selection {
        Selection {
            machine: None,
            cwd: cwd.map(str::to_string),
        }
    }

    fn run_of(command: Command) -> Run {
        match command {
            Command::Run(run) => *run,
            other => panic!("expected a run, got {other:?}"),
        }
    }

    #[test]
    fn the_sugar_and_the_canonical_form_parse_to_the_same_request() {
        let canonical = run_of(
            parse_agent(
                &words(&["run", "--agent", "codex", "fix the build"]),
                &selection(Some("/srv/app")),
            )
            .unwrap(),
        );
        assert_eq!(canonical.agent_id.as_deref(), Some("codex"));
        assert_eq!(canonical.prompt, "fix the build");
        assert_eq!(canonical.cwd.as_deref(), Some("/srv/app"));
        // Waiting is the default: a caller that wanted fire-and-forget has to
        // say so, because the opposite mistake is silent.
        assert!(canonical.awaits_turn());
    }

    #[test]
    fn a_prompt_split_across_words_is_rejoined_rather_than_truncated() {
        let run = run_of(
            parse_agent(
                &words(&["run", "--agent", "codex", "fix", "the", "build"]),
                &selection(Some("/srv/app")),
            )
            .unwrap(),
        );
        assert_eq!(run.prompt, "fix the build");
    }

    #[test]
    fn a_conversation_without_a_prompt_is_a_mistake_not_an_empty_turn() {
        let error =
            parse_agent(&words(&["run", "--agent", "codex"]), &selection(Some("/s"))).unwrap_err();
        assert_eq!(error.code, "invalidArgs");
        assert!(error.message.contains("nothing to say"));
    }

    #[test]
    fn the_two_ways_to_name_a_directory_cannot_both_be_given() {
        let error = parse_agent(
            &words(&["run", "--agent", "codex", "--workspace", "w_1", "hello"]),
            &selection(Some("/srv/app")),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalidArgs");
        assert!(error.message.contains("--workspace"));
    }

    #[test]
    fn session_verbs_keep_their_session_id_and_reject_the_rest() {
        let alias = super::super::generic::command_metadata("session.interrupt").unwrap();
        let args = alias
            .parse_alias("session.interrupt", &words(&["s_1"]))
            .unwrap();
        assert_eq!(alias.alias_target(), Some("session.interrupt"));
        assert_eq!(args, json!({"sessionId": "s_1"}));
        assert_eq!(
            parse_session(
                &words(&["respond", "s_1", "--request", "r_1", "--choose", "allow"]),
                &selection(None)
            )
            .unwrap(),
            Command::Respond(RespondArgs {
                session_id: "s_1".into(),
                request_id: "r_1".into(),
                option_id: Some("allow".into()),
                text: None,
                question_id: None,
            })
        );
        assert_eq!(
            parse_session(
                &words(&[
                    "respond",
                    "s_1",
                    "--request",
                    "r_1",
                    "--text",
                    "ship to beta"
                ]),
                &selection(None)
            )
            .unwrap(),
            Command::Respond(RespondArgs {
                session_id: "s_1".into(),
                request_id: "r_1".into(),
                option_id: None,
                text: Some("ship to beta".into()),
                question_id: None,
            })
        );
        assert_eq!(
            parse_session(
                &words(&["respond", "s_1", "--request", "r_1"]),
                &selection(None)
            )
            .unwrap_err()
            .code,
            "invalidArgs"
        );
        assert_eq!(
            parse_session(
                &words(&[
                    "respond",
                    "s_1",
                    "--request",
                    "r_1",
                    "--choose",
                    "allow",
                    "--text",
                    "beta"
                ]),
                &selection(None)
            )
            .unwrap_err()
            .code,
            "invalidArgs"
        );
        assert_eq!(
            alias
                .parse_alias("session.interrupt", &[])
                .unwrap_err()
                .code,
            "invalidArgs"
        );
    }

    #[test]
    fn session_label_carries_both_halves_and_agent_run_takes_repeated_labels() {
        let alias = super::super::generic::command_metadata("session.label").unwrap();
        let args = alias
            .parse_alias(
                "session.label",
                &words(&["s_1", "--remove", "old", "--add", "4090", "--add", "评审"]),
            )
            .unwrap();
        assert_eq!(alias.alias_target(), Some("session.updateMeta"));
        assert_eq!(
            args,
            json!({"sessionId": "s_1", "add": ["4090", "评审"], "remove": ["old"]})
        );
        for bad in [
            &["label", "s_1"][..],
            &["label", "s_1", "--add"],
            &["label", "s_1", "x"],
        ] {
            assert_eq!(
                alias
                    .parse_alias("session.label", &words(&bad[1..]))
                    .unwrap_err()
                    .code,
                "invalidArgs"
            );
        }
        let run = run_of(
            parse_agent(
                &words(&[
                    "run", "--agent", "codex", "--label", "mac", "--label", "pm", "hi",
                ]),
                &selection(Some("/s")),
            )
            .unwrap(),
        );
        assert_eq!(run.labels, vec!["mac", "pm"]);
        let error = parse_agent(
            &words(&[
                "run",
                "--agent",
                "codex",
                "--label",
                "十一个字符的标签名称呀",
                "hi",
            ]),
            &selection(Some("/s")),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalidArgs");
    }

    #[test]
    fn session_send_continues_the_named_session_rather_than_opening_one() {
        let run =
            run_of(parse_session(&words(&["send", "s_1", "carry on"]), &selection(None)).unwrap());
        assert_eq!(run.session_id.as_deref(), Some("s_1"));
        assert_eq!(run.prompt, "carry on");
        assert_eq!(run.agent_id, None);
    }

    fn request(
        kind: PermissionRequestKind,
        options: &[(&str, PermissionOptionKind)],
    ) -> PermissionRequest {
        PermissionRequest {
            id: "r_1".into(),
            kind,
            title: "write a file".into(),
            detail: None,
            tool_call_id: None,
            options: options
                .iter()
                .map(|(id, kind)| PermissionOption {
                    id: (*id).to_string(),
                    label: (*id).to_string(),
                    kind: *kind,
                })
                .collect(),
            questions: None,
        }
    }

    #[test]
    fn nobody_is_watching_so_an_approval_is_refused_unless_it_was_opted_into() {
        let approval = request(
            PermissionRequestKind::Permission,
            &[
                ("yes", PermissionOptionKind::AllowOnce),
                ("no", PermissionOptionKind::Reject),
            ],
        );
        assert_eq!(automatic_answer(&approval, false).as_deref(), Some("no"));
        assert_eq!(automatic_answer(&approval, true).as_deref(), Some("yes"));
    }

    #[test]
    fn a_question_is_never_answered_on_the_users_behalf() {
        let question = request(
            PermissionRequestKind::Question,
            &[("a", PermissionOptionKind::AllowOnce)],
        );
        assert_eq!(automatic_answer(&question, true), None);
        assert_eq!(automatic_answer(&question, false), None);

        // Nor is a plan, which is a decision rather than a permission.
        let plan = request(
            PermissionRequestKind::PlanApproval,
            &[("go", PermissionOptionKind::AllowOnce)],
        );
        assert_eq!(automatic_answer(&plan, true), None);
    }

    #[test]
    fn an_approval_with_no_refusal_stops_instead_of_picking_something_else() {
        let odd = request(
            PermissionRequestKind::Permission,
            &[("only", PermissionOptionKind::AllowAlways)],
        );
        assert_eq!(automatic_answer(&odd, false), None);
    }

    #[test]
    fn every_terminal_status_maps_to_a_deliberate_exit_code() {
        assert_eq!(
            report(
                "s_1",
                Outcome::Completed {
                    turn_id: "t_1".into()
                }
            ),
            EXIT_OK
        );
        assert_eq!(report("s_1", Outcome::Detached), EXIT_FAILED);
        assert_eq!(report("s_1", Outcome::TimedOut), EXIT_FAILED);
        // A dropped connection is retryable infrastructure, not a verdict on
        // the turn, so it keeps the unreachable code.
        assert_eq!(report("s_1", Outcome::Disconnected), EXIT_UNREACHABLE);
    }
}
