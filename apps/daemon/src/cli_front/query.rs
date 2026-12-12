//! Agent-friendly queries and explicit catalogue/directory configuration.
//!
//! Every dynamic answer comes from the selected daemon RPC. The commands in
//! this module are deterministic reads; target selection and remote transport
//! stay centralized in `target` and `connect_selected`.

use base64::Engine;
use genehub_proto::{
    BlobRef, ErrorCode, HelloResult, ProtocolError, Reply, Request, RoundLayer, RoundTrunk,
    SessionContext, SessionInspection, SessionNarrativePage, SessionPageRequest, SessionRoundPage,
    SessionSummary, WorkspaceInfo,
};
use serde_json::{json, Value};

use crate::session::manager::{
    input_receipt_ids_valid, INPUT_RECEIPTS_FEATURE, MAX_INPUT_RECEIPT_IDS,
};

use super::output::{self, CliFailure, CLI_SCHEMA};
use super::rpc::{ConnectError, Refusal, Rpc, RpcError};
use super::target::{self, Routing, Selection};

const COMMAND_NAMES: [&str; 84] = [
    "schema",
    "status",
    "daemon.status",
    "context",
    "capabilities",
    "update.check",
    "update.live",
    "update.app",
    "update.status",
    "provider.list",
    "provider.configure",
    "provider.get",
    "provider.verify",
    "shell",
    "file.download",
    "file.transfer.status",
    "file.transfer.cancel",
    "process.list",
    "hook.list",
    "process.kill",
    "process.killAll",
    "file-access.list",
    "file-access.configure",
    "access.status",
    "access.request",
    "workspace.open",
    "workspace.add-root",
    "workspace.list",
    "workspace.show",
    "workspace.remove",
    "workspace.terminate",
    "workspace.resume",
    "space.open",
    "preview.feedback",
    "session.list",
    "session.get",
    "session.input-receipts",
    "session.components",
    "session.inspect",
    "session.narrative",
    "session.rounds",
    "session.trunks",
    "session.trunk",
    "session.blob",
    "session.context",
    "agent.list",
    "agent.run",
    "agent.show",
    "agent.action",
    "agent.reload",
    "agent.reset",
    "agent.test",
    "agent.logs",
    "session.send",
    "session.ask",
    "session.respond",
    "session.interrupt",
    "session.close",
    "session.archive",
    "session.label",
    "session.describe",
    "session.model",
    "machine.list",
    "machine.show",
    "machine.pair",
    "machine.forget",
    "device.list",
    "device.invite",
    "device.revoke",
    "client.list",
    "client.attach",
    "client.status",
    "client.result",
    "client.inspect",
    "client.eval",
    "client.act",
    "client.events",
    "client.screenshot",
    "client.reload",
    "client.revoke",
    "speech.runtime.status",
    "speech.runtime.probe",
    "speech.runtime.register",
    "speech.runtime.unregister",
];

/// Commands that change something on the target machine. Read by agents that
/// need to know what is safe to retry, so it is a property of the command
/// rather than a judgement made at each call site.
fn mutates(name: &str) -> bool {
    if name.starts_with("client.") {
        return !matches!(name, "client.list" | "client.status");
    }
    matches!(
        name,
        "shell"
            | "update.live"
            | "update.app"
            | "space.open"
            | "provider.configure"
            | "provider.verify"
            | "file.download"
            | "file.transfer.cancel"
            | "process.kill"
            | "process.killAll"
            | "agent.run"
            | "agent.action"
            | "agent.reload"
            | "agent.reset"
            | "session.send"
            | "session.ask"
            | "session.respond"
            | "session.interrupt"
            | "session.close"
            | "session.archive"
            | "session.label"
            | "session.describe"
            | "session.model"
            | "workspace.remove"
            | "workspace.terminate"
            | "workspace.resume"
            | "machine.pair"
            | "machine.forget"
            | "device.invite"
            | "device.revoke"
            | "speech.runtime.register"
            | "speech.runtime.unregister"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Query {
    Schema {
        command: Option<String>,
    },
    Context,
    Capabilities,
    PreviewFeedback {
        workspace_id: String,
        id: String,
    },
    FileAccessList,
    FileAccessConfigure {
        expected_revision: String,
        directories: Vec<String>,
    },
    AccessStatus,
    /// `ids` empty means "everything recommended that is still missing".
    AccessRequest {
        ids: Vec<String>,
    },
    WorkspaceOpen {
        root: String,
    },
    WorkspaceAddRoot {
        workspace_id: String,
        root: String,
    },
    WorkspaceList,
    WorkspaceShow {
        workspace_id: String,
    },
    WorkspaceRemove {
        workspace_id: String,
        terminate: bool,
    },
    WorkspaceTerminate {
        workspace_id: String,
    },
    WorkspaceResume {
        workspace_id: String,
    },
    SessionList {
        workspace_id: Option<String>,
        labels: Vec<String>,
        source_kind: Option<String>,
        include_archived: bool,
        lean: bool,
        active: bool,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    /// `session list --since`: what changed in several projects.
    SessionChanges {
        workspace_ids: Vec<String>,
        since: Option<String>,
        include_archived: bool,
        lean: bool,
    },
    SessionGet {
        session_id: String,
    },
    SessionInputReceipts {
        session_id: String,
        message_ids: Vec<String>,
    },
    SessionComponents {
        session_id: String,
    },

    SessionInspect {
        session_id: String,
        through_round_id: Option<String>,
    },
    SessionNarrative {
        session_id: String,
        through_round_id: Option<String>,
        item_id: Option<String>,
        cursor: Option<String>,
        limit: Option<u32>,
    },
    SessionRounds {
        session_id: String,
        through_round_id: Option<String>,
        cursor: Option<String>,
        limit: Option<u32>,
    },
    SessionTrunks {
        session_id: String,
        round_id: String,
        cursor: Option<String>,
        limit: Option<u32>,
    },
    SessionTrunk {
        session_id: String,
        round_id: String,
        index: u32,
    },
    SessionBlob {
        session_id: String,
        reference: String,
    },
    SessionContext {
        session_id: String,
        through_round_id: Option<String>,
        token_budget: Option<u64>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CliPageCursor {
    version: u8,
    machine_id: String,
    fingerprint: String,
    cursor: String,
}

fn encode_page_cursor(cursor: String, source: &HelloResult) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&CliPageCursor {
            version: 1,
            machine_id: source.machine_id.clone(),
            fingerprint: source.fingerprint.clone(),
            cursor,
        })
        .expect("serializable page cursor"),
    )
}

fn decode_page_cursor(raw: &str, source: &HelloResult) -> Result<String, CliFailure> {
    let invalid = || {
        CliFailure::invalid_args(
            "use an unchanged nextCursor returned by session list on this machine",
        )
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| invalid())?;
    let cursor: CliPageCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.version != 1
        || cursor.machine_id != source.machine_id
        || cursor.fingerprint != source.fingerprint
    {
        return Err(invalid());
    }
    Ok(cursor.cursor)
}

pub async fn run(args: &[String], selection: &Selection) -> i32 {
    let command = match parse(args) {
        Ok(command) => command,
        Err(error) => return output::fail(error),
    };
    match execute(command, selection).await {
        Ok((kind, data)) => output::succeed(kind, data),
        Err(error) => output::fail(error),
    }
}

/// Only a command path followed by a help flag is help. In particular, do
/// not consume a prompt, an option value, or argv after `--`.
pub(super) fn help(args: &[String]) -> Option<i32> {
    let (flag, path) = args.split_last()?;
    if !matches!(flag.as_str(), "--help" | "-h")
        || path.is_empty()
        || path.iter().any(|part| part.starts_with('-'))
    {
        return None;
    }
    let name = path.join(".");
    if COMMAND_NAMES.contains(&name.as_str()) {
        return Some(output::succeed(
            "help",
            json!({"command": command_schema(&name)}),
        ));
    }
    let prefix = format!("{name}.");
    let commands: Vec<_> = COMMAND_NAMES
        .iter()
        .filter(|command| command.starts_with(&prefix))
        .map(|command| {
            let schema = command_schema(command);
            json!({"name": command, "synopsis": schema["synopsis"]})
        })
        .collect();
    if commands.is_empty() {
        return None;
    }
    Some(output::succeed(
        "help",
        json!({
            "commands": commands, "schemaHint": "genet schema <command>"
        }),
    ))
}

fn parse(args: &[String]) -> Result<Query, CliFailure> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(CliFailure::invalid_args("a command is required"));
    };
    let rest = &args[1..];
    match command {
        "schema" => parse_schema(rest),
        "context" => no_args(rest, Query::Context, "context"),
        "capabilities" => no_args(rest, Query::Capabilities, "capabilities"),
        "preview" => match rest {
            [verb, action, id] if verb == "feedback" && action == "show" => {
                Ok(Query::PreviewFeedback {workspace_id: String::new(), id: id.clone()})
            }
            [verb, action, id, flag, workspace]
                if verb == "feedback" && action == "show" && flag == "--workspace" =>
            {
                Ok(Query::PreviewFeedback {
                    workspace_id: workspace.clone(),
                    id: id.clone(),
                })
            }
            _ => Err(CliFailure::invalid_args(
                "usage: genet preview feedback show <id> [--workspace <workspace-id>]",
            )),
        },
        "workspace" => parse_workspace(rest),
        "file-access" => match rest {
            [verb] if verb == "list" => Ok(Query::FileAccessList),
            [verb, flag, revision, directories @ ..] if verb == "configure" && flag == "--expected-revision" => {
                let mut paths = Vec::new();
                for pair in directories.chunks(2) {
                    if pair.len() != 2 || pair[0] != "--directory" { return Err(CliFailure::invalid_args("use --directory <absolute-path> for each additional directory")); }
                    paths.push(pair[1].clone());
                }
                Ok(Query::FileAccessConfigure {expected_revision: revision.clone(), directories: paths})
            }
            _ => Err(CliFailure::invalid_args("usage: genet file-access list | configure --expected-revision <revision> [--directory <path>]...")),
        },
        "access" => match rest {
            [verb] if verb == "status" => Ok(Query::AccessStatus),
            [verb, ids @ ..] if verb == "request" => {
                // `--all` is the one-click path; naming items is the fine-grained one.
                let ids: Vec<String> = ids.iter().filter(|id| id.as_str() != "--all").cloned().collect();
                if ids.iter().any(|id| id.starts_with('-')) {
                    return Err(CliFailure::invalid_args("usage: genet access request [--all | <id>...]"));
                }
                Ok(Query::AccessRequest { ids })
            }
            _ => Err(CliFailure::invalid_args("usage: genet access status | request [--all | <id>...]")),
        },
        "session" => parse_session(rest),
        _ => Err(CliFailure::invalid_args(format!(
            "unknown read-only command: {command}"
        ))),
    }
}

fn no_args(args: &[String], command: Query, name: &str) -> Result<Query, CliFailure> {
    if args.is_empty() {
        Ok(command)
    } else {
        Err(CliFailure::invalid_args(format!(
            "genet {name} takes no arguments"
        )))
    }
}

fn parse_schema(args: &[String]) -> Result<Query, CliFailure> {
    let command = match args {
        [] => None,
        [one] => Some(one.clone()),
        [group, verb] => Some(format!("{group}.{verb}")),
        _ => return Err(CliFailure::invalid_args("usage: genet schema [command]")),
    };
    if let Some(name) = command.as_deref() {
        if !COMMAND_NAMES.contains(&name) {
            return Err(CliFailure::invalid_args(format!(
                "unknown schema command '{name}'; use `genet schema` to list commands"
            )));
        }
    }
    Ok(Query::Schema { command })
}

fn parse_workspace(args: &[String]) -> Result<Query, CliFailure> {
    match args {
        [verb] if verb == "list" => Ok(Query::WorkspaceList),
        [verb, root] if verb == "open" => Ok(Query::WorkspaceOpen { root: root.clone() }),
        [verb, workspace_id, root] if verb == "add-root" => Ok(Query::WorkspaceAddRoot {
            workspace_id: workspace_id.clone(),
            root: root.clone(),
        }),
        [verb, workspace_id] if verb == "show" && !workspace_id.trim().is_empty() => {
            Ok(Query::WorkspaceShow {
                workspace_id: workspace_id.clone(),
            })
        }
        [verb] if verb == "show" => Err(CliFailure::invalid_args(
            "workspace show needs a workspace id",
        )),
        [verb, workspace_id] if verb == "remove" && workspace_id.starts_with("w_") => {
            Ok(Query::WorkspaceRemove {
                workspace_id: workspace_id.clone(),
                terminate: false,
            })
        }
        [verb, workspace_id, flag]
            if verb == "remove" && workspace_id.starts_with("w_") && flag == "--terminate" =>
        {
            Ok(Query::WorkspaceRemove {
                workspace_id: workspace_id.clone(),
                terminate: true,
            })
        }
        [verb] if verb == "remove" => Err(CliFailure::invalid_args(
            "workspace remove needs a workspace id",
        )),
        [verb, workspace_id] if verb == "terminate" && workspace_id.starts_with("w_") => {
            Ok(Query::WorkspaceTerminate {
                workspace_id: workspace_id.clone(),
            })
        }
        [verb, workspace_id] if verb == "resume" && workspace_id.starts_with("w_") => {
            Ok(Query::WorkspaceResume {
                workspace_id: workspace_id.clone(),
            })
        }
        [verb] if verb == "terminate" || verb == "resume" => Err(CliFailure::invalid_args(
            format!("workspace {verb} needs a workspace id"),
        )),
        _ => Err(CliFailure::invalid_args(
            "usage: genet workspace list | genet workspace show <id> | genet workspace remove <id> [--terminate] | genet workspace terminate <id> | genet workspace resume <id>",
        )),
    }
}

fn parse_session(args: &[String]) -> Result<Query, CliFailure> {
    let Some(verb) = args.first().map(String::as_str) else {
        return Err(CliFailure::invalid_args(
            "usage: genet session <list|get|input-receipts|inspect|narrative|rounds|trunks|trunk|blob|context> ...",
        ));
    };
    match verb {
        "list" => {
            let mut workspace_ids: Vec<String> = Vec::new();
            let mut since = None;
            let mut labels = Vec::new();
            let mut source_kind = None;
            let mut include_archived = false;
            let mut lean = false;
            let mut active = false;
            let mut limit = None;
            let mut cursor = None;
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--workspace" => {
                        index += 1;
                        let value = args.get(index).ok_or_else(|| {
                            CliFailure::invalid_args("--workspace needs a workspace id")
                        })?;
                        if value.trim().is_empty() {
                            return Err(CliFailure::invalid_args(
                                "--workspace needs a non-empty workspace id",
                            ));
                        }
                        if workspace_ids.contains(value) {
                            return Err(CliFailure::invalid_args(
                                "--workspace may name each project only once",
                            ));
                        }
                        workspace_ids.push(value.clone());
                    }
                    "--since" if since.is_none() => {
                        index += 1;
                        since = Some(
                            args.get(index)
                                .filter(|s| !s.is_empty() && s.len() <= 4096)
                                .ok_or_else(|| {
                                    CliFailure::invalid_args(
                                        "--since needs start or a returned cursor",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    "--label" => {
                        index += 1;
                        let value = args
                            .get(index)
                            .filter(|value| !value.trim().is_empty())
                            .ok_or_else(|| CliFailure::invalid_args("--label needs a label"))?;
                        labels.push(value.trim().to_string());
                    }
                    "--source-kind" => {
                        if source_kind.is_some() {
                            return Err(CliFailure::invalid_args(
                                "--source-kind may be supplied only once",
                            ));
                        }
                        index += 1;
                        let value = args
                            .get(index)
                            .filter(|value| !value.trim().is_empty())
                            .ok_or_else(|| {
                                CliFailure::invalid_args("--source-kind needs a value")
                            })?;
                        if !matches!(value.trim(), "human" | "system") {
                            return Err(CliFailure::invalid_args(
                                "--source-kind takes human or system",
                            ));
                        }
                        source_kind = Some(value.trim().to_string());
                    }
                    "--include-archived" => {
                        include_archived = true;
                    }
                    "--active" => {
                        active = true;
                    }
                    "--lean" => {
                        lean = true;
                    }
                    "--limit" if limit.is_none() => {
                        index += 1;
                        limit = Some(
                            args.get(index)
                                .and_then(|s| s.parse::<u32>().ok())
                                .filter(|n| (1..=100).contains(n))
                                .ok_or_else(|| CliFailure::invalid_args("--limit takes 1..100"))?,
                        );
                    }
                    "--cursor" if cursor.is_none() => {
                        index += 1;
                        cursor = Some(
                            args.get(index)
                                .filter(|s| !s.is_empty() && s.len() <= 4096)
                                .ok_or_else(|| {
                                    CliFailure::invalid_args(
                                        "--cursor needs a returned page cursor",
                                    )
                                })?
                                .clone(),
                        );
                    }
                    other => {
                        return Err(CliFailure::invalid_args(format!(
                            "unknown session list argument: {other}"
                        )))
                    }
                }
                index += 1;
            }
            if let Some(since) = since {
                if workspace_ids.is_empty() || workspace_ids.len() > 100 {
                    return Err(CliFailure::invalid_args(
                        "--since needs 1..100 --workspace projects",
                    ));
                }
                if active
                    || limit.is_some()
                    || cursor.is_some()
                    || !labels.is_empty()
                    || source_kind.is_some()
                {
                    return Err(CliFailure::invalid_args(
                        "--since combines only with --workspace, --include-archived and --lean",
                    ));
                }
                return Ok(Query::SessionChanges {
                    workspace_ids,
                    since: (since != "start").then_some(since),
                    include_archived,
                    lean,
                });
            }
            if workspace_ids.len() > 1 {
                return Err(CliFailure::invalid_args(
                    "--workspace may be supplied only once without --since",
                ));
            }
            let workspace_id = workspace_ids.pop();
            // Discovery is one page by default. Legacy complete-list spellings
            // remain explicit migration errors rather than silently losing rows.
            if !active && limit.is_none() && !lean && labels.is_empty() && source_kind.is_none() {
                limit = Some(50);
            }
            if cursor.is_some() && limit.is_none() {
                limit = Some(50);
            }
            if limit.is_some() && (!labels.is_empty() || source_kind.is_some()) {
                return Err(CliFailure::invalid_args("--label/--source-kind filter current work only: use session list --active --include-archived [--workspace <id>] with those filters, without --limit/--cursor. For history, read --limit pages and filter each returned page locally; continue nextCursor until complete:true before claiming no match."));
            }
            Ok(Query::SessionList {
                workspace_id,
                labels,
                source_kind,
                include_archived,
                lean,
                active,
                limit,
                cursor,
            })
        }
        "get" => match &args[1..] {
            [session_id] if !session_id.trim().is_empty() => Ok(Query::SessionGet {
                session_id: session_id.clone(),
            }),
            [session_id, flag] if !session_id.trim().is_empty() && flag == "--summary" => {
                Ok(Query::SessionGet {
                    session_id: session_id.clone(),
                })
            }
            _ => Err(CliFailure::invalid_args(
                "session get needs a session id and optional --summary",
            )),
        },
        "input-receipts" => match &args[1..] {
            [session_id, message_ids @ ..]
                if !session_id.trim().is_empty() && input_receipt_ids_valid(message_ids) =>
            {
                Ok(Query::SessionInputReceipts {
                    session_id: session_id.clone(),
                    message_ids: message_ids.to_vec(),
                })
            }
            _ => Err(CliFailure::invalid_args(format!(
                "session input-receipts needs a session id and 1..={MAX_INPUT_RECEIPT_IDS} distinct stable message IDs"
            ))),
        },
        "components" => match &args[1..] {
            [session_id] if !session_id.trim().is_empty() => Ok(Query::SessionComponents {
                session_id: session_id.clone(),
            }),
            _ => Err(CliFailure::invalid_args(
                "session components needs exactly one session id",
            )),
        },

        "inspect" => {
            let (session_id, flags) = session_id_and_flags(args, "inspect")?;
            reject_unknown_flags(&flags, &["--through-round"])?;
            Ok(Query::SessionInspect {
                session_id,
                through_round_id: optional_string_flag(&flags, "--through-round")?,
            })
        }
        "narrative" => {
            let (session_id, flags) = session_id_and_flags(args, "narrative")?;
            reject_unknown_flags(
                &flags,
                &["--through-round", "--item", "--cursor", "--limit"],
            )?;
            let item_id = optional_string_flag(&flags, "--item")?;
            let cursor = optional_string_flag(&flags, "--cursor")?;
            if item_id.is_some() && cursor.is_some() {
                return Err(CliFailure::invalid_args(
                    "--item and --cursor are mutually exclusive",
                ));
            }
            Ok(Query::SessionNarrative {
                session_id,
                through_round_id: optional_string_flag(&flags, "--through-round")?,
                item_id,
                cursor,
                limit: optional_u32_flag(&flags, "--limit")?,
            })
        }
        "rounds" => {
            let (session_id, flags) = session_id_and_flags(args, "rounds")?;
            reject_unknown_flags(&flags, &["--through-round", "--cursor", "--limit"])?;
            Ok(Query::SessionRounds {
                session_id,
                through_round_id: optional_string_flag(&flags, "--through-round")?,
                cursor: optional_string_flag(&flags, "--cursor")?,
                limit: optional_u32_flag(&flags, "--limit")?,
            })
        }
        "trunks" => {
            let (session_id, flags) = session_id_and_flags(args, "trunks")?;
            reject_unknown_flags(&flags, &["--round", "--cursor", "--limit"])?;
            Ok(Query::SessionTrunks {
                session_id,
                round_id: required_string_flag(&flags, "--round")?,
                cursor: optional_string_flag(&flags, "--cursor")?,
                limit: optional_u32_flag(&flags, "--limit")?,
            })
        }
        "trunk" => {
            let (session_id, flags) = session_id_and_flags(args, "trunk")?;
            reject_unknown_flags(&flags, &["--round", "--index"])?;
            Ok(Query::SessionTrunk {
                session_id,
                round_id: required_string_flag(&flags, "--round")?,
                index: required_u32_flag(&flags, "--index")?,
            })
        }
        "blob" => {
            let (session_id, flags) = session_id_and_flags(args, "blob")?;
            reject_unknown_flags(&flags, &["--ref"])?;
            Ok(Query::SessionBlob {
                session_id,
                reference: required_string_flag(&flags, "--ref")?,
            })
        }
        "context" => {
            let (session_id, flags) = session_id_and_flags(args, "context")?;
            reject_unknown_flags(&flags, &["--through-round", "--budget-tokens"])?;
            Ok(Query::SessionContext {
                session_id,
                through_round_id: optional_string_flag(&flags, "--through-round")?,
                token_budget: optional_u64_flag(&flags, "--budget-tokens")?,
            })
        }
        _ => Err(CliFailure::invalid_args(format!(
            "unknown session command: {verb}"
        ))),
    }
}

fn session_id_and_flags(
    args: &[String],
    verb: &str,
) -> Result<(String, Vec<(String, String)>), CliFailure> {
    let session_id = args
        .get(1)
        .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| CliFailure::invalid_args(format!("session {verb} needs a session id")))?;
    let mut flags = Vec::new();
    let mut index = 2;
    while index < args.len() {
        let name = args[index].clone();
        if !name.starts_with("--") {
            return Err(CliFailure::invalid_args(format!(
                "unexpected session {verb} argument: {name}"
            )));
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| CliFailure::invalid_args(format!("{name} needs a value")))?;
        if value.trim().is_empty() || value.starts_with("--") {
            return Err(CliFailure::invalid_args(format!("{name} needs a value")));
        }
        if flags.iter().any(|(seen, _)| seen == &name) {
            return Err(CliFailure::invalid_args(format!(
                "{name} may be supplied only once"
            )));
        }
        flags.push((name, value.clone()));
        index += 2;
    }
    Ok((session_id, flags))
}

fn optional_string_flag(
    flags: &[(String, String)],
    name: &str,
) -> Result<Option<String>, CliFailure> {
    Ok(flags
        .iter()
        .find(|(flag, _)| flag == name)
        .map(|(_, value)| value.clone()))
}

fn required_string_flag(flags: &[(String, String)], name: &str) -> Result<String, CliFailure> {
    optional_string_flag(flags, name)?
        .ok_or_else(|| CliFailure::invalid_args(format!("session command requires {name} <value>")))
}

fn optional_u32_flag(flags: &[(String, String)], name: &str) -> Result<Option<u32>, CliFailure> {
    optional_number_flag(flags, name)
}

fn required_u32_flag(flags: &[(String, String)], name: &str) -> Result<u32, CliFailure> {
    optional_u32_flag(flags, name)?.ok_or_else(|| {
        CliFailure::invalid_args(format!("session command requires {name} <number>"))
    })
}

fn optional_u64_flag(flags: &[(String, String)], name: &str) -> Result<Option<u64>, CliFailure> {
    optional_number_flag(flags, name)
}

fn optional_number_flag<T>(flags: &[(String, String)], name: &str) -> Result<Option<T>, CliFailure>
where
    T: std::str::FromStr,
{
    optional_string_flag(flags, name)?
        .map(|value| {
            value.parse().map_err(|_| {
                CliFailure::invalid_args(format!("{name} needs a non-negative integer"))
            })
        })
        .transpose()
}

fn reject_unknown_flags(flags: &[(String, String)], allowed: &[&str]) -> Result<(), CliFailure> {
    if let Some((name, _)) = flags
        .iter()
        .find(|(name, _)| !allowed.contains(&name.as_str()))
    {
        return Err(CliFailure::invalid_args(format!(
            "unknown argument: {name}"
        )));
    }
    Ok(())
}

async fn execute(
    command: Query,
    selection: &Selection,
) -> Result<(&'static str, Value), CliFailure> {
    match command {
        Query::Schema { command } => Ok(("schema", schema_data(command.as_deref()))),
        Query::Capabilities => Ok(("capabilities", capabilities_data())),
        Query::Context => {
            let rpc = connect_selected(selection).await?;
            let mut value = context_data(rpc.hello(), selection.machine.as_deref());
            if !rpc.hello().features.as_ref().is_some_and(|features| {
                features
                    .iter()
                    .any(|feature| feature == "provider.configuration.v1")
            }) {
                value["principal"] = serde_json::json!({"type":"unreported"});
                value["authority"] = serde_json::json!({"available":false,"reason":"selected daemon does not report effective caller authority"});
                return Ok(("context", value));
            }
            match rpc
                .call(Request::CallerAuthority)
                .await
                .map_err(rpc_error)?
            {
                Reply::CallerAuthority(authority) => {
                    value["principal"] = serde_json::json!({"type":authority.principal_type,"sessionId":authority.session_id,"providerOperations":authority.provider_operations});
                    value["authority"] =
                        serde_json::to_value(authority).expect("serializable authority");
                }
                other => return Err(unexpected_reply("caller authority", &other)),
            }
            Ok(("context", value))
        }
        Query::PreviewFeedback { workspace_id, id } => {
            let rpc = connect_selected(selection).await?;
            let reply = rpc
                .call(Request::PreviewFeedback(
                    genehub_proto::PreviewFeedbackRequest {
                        visitor_key: None,
                        workspace_id,
                        operation: genehub_proto::PreviewFeedbackOperation::Read { id },
                    },
                ))
                .await
                .map_err(rpc_error)?;
            match reply {
                Reply::PreviewFeedback(genehub_proto::PreviewFeedbackResponse::Receipt(record)) => {
                    Ok(("preview.feedback", json!({"feedback":record})))
                }
                other => Err(unexpected_reply("preview feedback", &other)),
            }
        }
        Query::FileAccessList | Query::FileAccessConfigure { .. } => {
            let rpc = connect_selected(selection).await?;
            let (kind, request) = match command {
                Query::FileAccessList => ("file-access.list", Request::FileAccessList),
                Query::FileAccessConfigure {
                    expected_revision,
                    directories,
                } => (
                    "file-access.configure",
                    Request::FileAccessConfigure {
                        expected_revision,
                        additional_directories: directories,
                    },
                ),
                _ => unreachable!(),
            };
            match rpc.call(request).await.map_err(rpc_error)? {
                Reply::FileAccess(info) => Ok((kind, json!(info))),
                reply => Err(unexpected_reply("file access directories", &reply)),
            }
        }
        Query::AccessStatus | Query::AccessRequest { .. } => {
            let rpc = connect_selected(selection).await?;
            match command {
                Query::AccessStatus => {
                    match rpc.call(Request::AccessList).await.map_err(rpc_error)? {
                        Reply::Access(report) => Ok(("access.status", json!(report))),
                        reply => Err(unexpected_reply("access status", &reply)),
                    }
                }
                Query::AccessRequest { ids } => {
                    let ids = (!ids.is_empty()).then_some(ids);
                    match rpc
                        .call(Request::AccessRequest { ids })
                        .await
                        .map_err(rpc_error)?
                    {
                        Reply::AccessSetup(result) => Ok(("access.request", json!(result))),
                        reply => Err(unexpected_reply("access request", &reply)),
                    }
                }
                _ => unreachable!(),
            }
        }
        Query::WorkspaceOpen { .. } | Query::WorkspaceAddRoot { .. } => {
            let rpc = connect_selected(selection).await?;
            let (kind, request) = match command {
                Query::WorkspaceOpen { root } => {
                    ("workspace.open", Request::WorkspaceOpen { root })
                }
                Query::WorkspaceAddRoot { workspace_id, root } => (
                    "workspace.add-root",
                    Request::WorkspaceAddRoot { workspace_id, root },
                ),
                _ => unreachable!(),
            };
            match rpc.call(request).await.map_err(rpc_error)? {
                Reply::Workspace(workspace) => Ok((kind, json!({"workspace":workspace}))),
                reply => Err(unexpected_reply("workspace registration", &reply)),
            }
        }
        Query::WorkspaceList => {
            let rpc = connect_selected(selection).await?;
            let workspaces =
                workspaces(rpc.call(Request::WorkspaceList).await.map_err(rpc_error)?)?;
            Ok(("workspace.list", json!({"workspaces": workspaces})))
        }
        Query::WorkspaceShow { workspace_id } => {
            let rpc = connect_selected(selection).await?;
            let listed = workspaces(rpc.call(Request::WorkspaceList).await.map_err(rpc_error)?)?;
            let workspace = listed
                .into_iter()
                .find(|workspace| workspace.id == workspace_id)
                .ok_or_else(|| CliFailure::target_not_found("workspace", &workspace_id))?;
            Ok(("workspace.show", json!({"workspace": workspace})))
        }
        Query::WorkspaceRemove {
            workspace_id,
            terminate,
        } => {
            let rpc = connect_selected(selection).await?;
            rpc.call(Request::WorkspaceRemove {
                workspace_id: workspace_id.clone(),
                terminate: terminate.then_some(true),
            })
            .await
            .map_err(rpc_error)?;
            Ok((
                "workspace.remove",
                json!({"workspaceId": workspace_id, "removed": true}),
            ))
        }
        Query::WorkspaceTerminate { workspace_id } => {
            let rpc = connect_selected(selection).await?;
            rpc.call(Request::WorkspaceTerminate {
                workspace_id: workspace_id.clone(),
            })
            .await
            .map_err(rpc_error)?;
            Ok((
                "workspace.terminate",
                json!({"workspaceId": workspace_id, "terminated": true}),
            ))
        }
        Query::WorkspaceResume { workspace_id } => {
            let rpc = connect_selected(selection).await?;
            rpc.call(Request::WorkspaceResume {
                workspace_id: workspace_id.clone(),
            })
            .await
            .map_err(rpc_error)?;
            Ok((
                "workspace.resume",
                json!({"workspaceId": workspace_id, "terminated": false}),
            ))
        }
        Query::SessionChanges {
            workspace_ids,
            since,
            include_archived,
            lean,
        } => {
            let rpc = connect_selected(selection).await?;
            if !rpc
                .hello()
                .features
                .iter()
                .flatten()
                .any(|f| f == "session.changes.v1")
            {
                return Err(CliFailure::business(
                    "upgradeRequired",
                    "target needs session.changes.v1 for --since; read with --limit pages instead",
                    None,
                ));
            }
            // A cursor this target cannot have issued restarts the scope
            // instead of failing the caller's sync.
            let (since, foreign) = match since {
                None => (None, false),
                Some(raw) => match decode_page_cursor(&raw, rpc.hello()) {
                    Ok(cursor) => (Some(cursor), false),
                    Err(_) => (None, true),
                },
            };
            let reply = rpc
                .call(Request::SessionChanges {
                    workspace_ids: workspace_ids.clone(),
                    since,
                    include_archived,
                    lean,
                    limit: 200,
                })
                .await
                .map_err(rpc_error)?;
            let Reply::SessionChanges(changes) = reply else {
                return Err(unexpected_reply("session changes", &reply));
            };
            let reset = changes.reset || foreign;
            Ok((
                "session.list",
                json!({"workspaceIds": workspace_ids, "sessions": changes.sessions,
                "removed": changes.removed, "cursor": encode_page_cursor(changes.cursor, rpc.hello()),
                "complete": changes.complete, "reset": reset, "machineId": rpc.hello().machine_id}),
            ))
        }
        Query::SessionList {
            workspace_id,
            labels,
            source_kind,
            include_archived,
            lean,
            active,
            limit,
            cursor,
        } => {
            if !active && limit.is_none() {
                return Err(CliFailure::business(
                    "unboundedQueryDisabled",
                    "旧完整列表写法已禁用。查状态：session get <id>，读取 data.summary（--summary 仅为兼容别名）；查当前工作：session list --active --include-archived，可加 --workspace/--label/--source-kind；查历史：session list --limit 50，可加 --workspace，按 nextCursor 续页至 complete:true。--lean 是兼容字段选项，不能代替查询范围。修改原脚本，保留任务、会话 ID 和回执；读取失败表示未知，不要原样重试或重新派单。",
                    None,
                ));
            }
            let rpc = connect_selected(selection).await?;
            if active
                && !rpc
                    .hello()
                    .features
                    .iter()
                    .flatten()
                    .any(|f| f == "session.active-page.v1")
            {
                return Err(CliFailure::business(
                    "upgradeRequired",
                    "target needs session.active-page.v1 for complete activity",
                    None,
                ));
            }
            let mut sessions = Vec::new();
            if let Some(limit) = limit {
                if !rpc
                    .hello()
                    .features
                    .iter()
                    .flatten()
                    .any(|f| f == "session.page.v1")
                {
                    return Err(CliFailure::business(
                        "upgradeRequired",
                        "target needs session.page.v1 for bounded reads",
                        None,
                    ));
                }
                let cursor = cursor
                    .as_deref()
                    .map(|raw| decode_page_cursor(raw, rpc.hello()))
                    .transpose()?;
                let reply = rpc
                    .call(Request::SessionPage {
                        requests: vec![SessionPageRequest {
                            workspace_id: workspace_id.clone(),
                            cursor,
                            limit,
                            active_only: active.then_some(true),
                            if_none_match: None,
                        }],
                        include_archived,
                    })
                    .await
                    .map_err(rpc_error)?;
                let Reply::SessionPages(mut pages) = reply else {
                    return Err(unexpected_reply("session pages", &reply));
                };
                if pages.len() != 1 {
                    return Err(CliFailure::business(
                        "invalidReply",
                        "expected one session page",
                        None,
                    ));
                }
                let page = pages.remove(0);
                if page.workspace_id != workspace_id {
                    return Err(CliFailure::business(
                        "invalidReply",
                        "session page has wrong scope",
                        None,
                    ));
                }
                if let Some(error) = page.error {
                    return Err(CliFailure::business("sessionPageFailed", error, None));
                }
                let next = page
                    .next_cursor
                    .map(|cursor| encode_page_cursor(cursor, rpc.hello()));
                return Ok((
                    "session.list",
                    json!({"workspaceId": workspace_id, "sessions": page.sessions,
                    "nextCursor": next, "complete": next.is_none(), "machineId": rpc.hello().machine_id}),
                ));
            } else if (lean || active)
                && rpc
                    .hello()
                    .features
                    .iter()
                    .flatten()
                    .any(|f| f == "session.page.v1")
            {
                let mut cursor = None;
                let mut seen = std::collections::HashSet::new();
                let mut restarts = 0;
                loop {
                    let reply = rpc
                        .call(Request::SessionPage {
                            requests: vec![SessionPageRequest {
                                if_none_match: None,
                                workspace_id: workspace_id.clone(),
                                limit: 100,
                                cursor: cursor.clone(),
                                active_only: active.then_some(true),
                            }],
                            include_archived,
                        })
                        .await
                        .map_err(rpc_error)?;
                    let Reply::SessionPages(mut pages) = reply else {
                        return Err(unexpected_reply("session pages", &reply));
                    };
                    if pages.len() != 1 {
                        return Err(CliFailure::business(
                            "invalidReply",
                            "expected one session page",
                            None,
                        ));
                    }
                    let page = pages.remove(0);
                    if let Some(error) = page.error {
                        // This is a read-only, complete activity query. A
                        // changed cursor invalidates every earlier page, so
                        // discard the whole pass, just as the public client
                        // does. Never reconnect/replay mutations or return a
                        // partial set as complete, and keep retries bounded.
                        if active
                            && error == "activity changed; restart activity pages"
                            && restarts < 2
                        {
                            restarts += 1;
                            sessions.clear();
                            seen.clear();
                            cursor = None;
                            continue;
                        }
                        return Err(CliFailure::business("sessionPageFailed", error, None));
                    }
                    sessions.extend(page.sessions);
                    cursor = page.next_cursor;
                    let Some(next) = cursor.as_ref() else {
                        break;
                    };
                    if !seen.insert(next.clone()) {
                        return Err(CliFailure::business(
                            "invalidReply",
                            "session cursor did not advance",
                            None,
                        ));
                    }
                }
            } else {
                sessions = self::sessions(
                    rpc.call(Request::SessionList {
                        workspace_id: workspace_id.clone(),
                        include_archived,
                        lean,
                    })
                    .await
                    .map_err(rpc_error)?,
                )?;
            }
            sessions.retain(|session| {
                labels.iter().all(|label| session.labels.contains(label))
                    && source_kind.as_deref().is_none_or(|kind| {
                        crate::session::store::derived_source_kind_for(&session.labels) == kind
                    })
            });
            Ok((
                "session.list",
                json!({"workspaceId": workspace_id, "sessions": sessions, "complete": true, "nextCursor": null, "machineId": rpc.hello().machine_id}),
            ))
        }
        Query::SessionGet { session_id } => {
            let rpc = connect_selected(selection).await?;
            if !rpc
                .hello()
                .features
                .iter()
                .flatten()
                .any(|f| f == "session.summary.v1")
            {
                return Err(CliFailure::business("upgradeRequired", "target needs session.summary.v1; session get returns status, not history; upgrade the target", None));
            }
            let reply = rpc
                .call(Request::SessionGet {
                    session_id,
                    summary_only: Some(true),
                    recent_rounds: None,
                    before_item_id: None,
                })
                .await
                .map_err(rpc_error)?;
            match reply {
                Reply::Session(summary) => Ok(("session.get", json!({"summary": summary}))),
                other => Err(unexpected_reply("session summary", &other)),
            }
        }
        Query::SessionInputReceipts {
            session_id,
            message_ids,
        } => {
            let rpc = connect_selected(selection).await?;
            if !rpc
                .hello()
                .features
                .iter()
                .flatten()
                .any(|f| f == INPUT_RECEIPTS_FEATURE)
            {
                return Err(CliFailure::business(
                    "upgradeRequired",
                    format!("target needs {INPUT_RECEIPTS_FEATURE} to query input receipts"),
                    None,
                ));
            }
            let reply = rpc
                .call(Request::SessionInputReceipts {
                    session_id,
                    message_ids,
                })
                .await
                .map_err(rpc_error)?;
            match reply {
                Reply::SessionInputReceipts(receipts) => {
                    Ok(("session.input-receipts", json!(receipts)))
                }
                other => Err(unexpected_reply("session input receipts", &other)),
            }
        }
        Query::SessionComponents { session_id } => {
            let rpc = connect_selected(selection).await?;
            let instances = component_instances(
                rpc.call(Request::SessionComponents {
                    session_id: session_id.clone(),
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok((
                "session.components",
                json!({"sessionId": session_id, "components": instances}),
            ))
        }

        Query::SessionInspect {
            session_id,
            through_round_id,
        } => {
            let rpc = connect_selected(selection).await?;
            let inspection = inspection(
                rpc.call(Request::SessionInspect {
                    session_id,
                    through_round_id,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.inspect", json!({"inspection": inspection})))
        }
        Query::SessionNarrative {
            session_id,
            through_round_id,
            item_id,
            cursor,
            limit,
        } => {
            let rpc = connect_selected(selection).await?;
            let page = narrative(
                rpc.call(Request::SessionNarrative {
                    session_id,
                    through_round_id,
                    item_id,
                    cursor,
                    limit,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.narrative", json!({"page": page})))
        }
        Query::SessionRounds {
            session_id,
            through_round_id,
            cursor,
            limit,
        } => {
            let rpc = connect_selected(selection).await?;
            let page = round_page(
                rpc.call(Request::SessionRounds {
                    session_id,
                    through_round_id,
                    cursor,
                    limit,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.rounds", json!({"page": page})))
        }
        Query::SessionTrunks {
            session_id,
            round_id,
            cursor,
            limit,
        } => {
            let rpc = connect_selected(selection).await?;
            let layer = round_layer(
                rpc.call(Request::RoundTrunkList {
                    session_id,
                    round_id,
                    cursor,
                    limit,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.trunks", json!({"layer": layer})))
        }
        Query::SessionTrunk {
            session_id,
            round_id,
            index,
        } => {
            let rpc = connect_selected(selection).await?;
            let trunk = round_trunk(
                rpc.call(Request::RoundTrunkGet {
                    session_id,
                    round_id,
                    trunk_index: index,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            let blob_refs = encoded_blob_refs(&trunk);
            Ok((
                "session.trunk",
                json!({"trunk": trunk, "blobRefs": blob_refs}),
            ))
        }
        Query::SessionBlob {
            session_id,
            reference,
        } => {
            let rpc = connect_selected(selection).await?;
            let blob_ref = decode_blob_ref(&reference)?;
            let blob = blob(
                rpc.call(Request::BlobGet {
                    session_id,
                    blob: blob_ref,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.blob", json!({"blob": blob})))
        }
        Query::SessionContext {
            session_id,
            through_round_id,
            token_budget,
        } => {
            let rpc = connect_selected(selection).await?;
            let context = session_context(
                rpc.call(Request::SessionContext {
                    session_id,
                    through_round_id,
                    token_budget,
                })
                .await
                .map_err(rpc_error)?,
            )?;
            Ok(("session.context", json!({"context": context})))
        }
    }
}

/// The workspace catalogue, shared with the conversation surface so both
/// resolve `--workspace` and `--cwd` against exactly the same list.
pub async fn list_workspaces(rpc: &Rpc) -> Result<Vec<WorkspaceInfo>, CliFailure> {
    workspaces(rpc.call(Request::WorkspaceList).await.map_err(rpc_error)?)
}

fn encode_blob_ref(blob: &BlobRef) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(blob).expect("BlobRef is always JSON serializable"))
}

fn decode_blob_ref(encoded: &str) -> Result<BlobRef, CliFailure> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| CliFailure::invalid_args("--ref is not a valid genet blob reference"))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| CliFailure::invalid_args("--ref is not a valid genet blob reference"))
}

fn encoded_blob_refs(trunk: &RoundTrunk) -> Vec<Value> {
    trunk
        .batches
        .iter()
        .flat_map(|batch| batch.blobs.iter())
        .filter_map(|blob| {
            blob.blob.as_ref().map(|reference| {
                json!({
                    "itemId": blob.item_id,
                    "kind": blob.kind,
                    "ref": encode_blob_ref(reference),
                })
            })
        })
        .collect()
}

pub fn connect_error(error: ConnectError) -> CliFailure {
    match error {
        ConnectError::Rejected(ProtocolError {
            code: ErrorCode::WebProtocol,
            message,
        })
        | ConnectError::Protocol(message) => CliFailure::protocol(message),
        ConnectError::Rejected(error) => rpc_error(RpcError::Remote(error)),
        ConnectError::Unavailable(message) | ConnectError::Refused { message, .. } => {
            CliFailure::daemon_unavailable(format!(
                "could not reach the local daemon: {message}; run `{} daemon start`",
                crate::channel::CLI_BINARY
            ))
        }
    }
}

/// The same failures, said in the vocabulary of another machine.
///
/// The distinction that earns its place here is `retryable`. A machine that is
/// merely asleep and a credential that was revoked both look like "cannot
/// connect", but an agent should wait out the first and stop on the second,
/// and it can only do that if the two arrive under different codes.
pub fn remote_connect_error(machine_id: &str, error: ConnectError) -> CliFailure {
    let details = Some(json!({"machineId": machine_id}));
    match error {
        ConnectError::Rejected(ProtocolError {
            code: ErrorCode::WebProtocol,
            message,
        })
        | ConnectError::Protocol(message) => CliFailure::protocol(message),
        ConnectError::Rejected(ProtocolError {
            code: ErrorCode::Unauthorized,
            message,
        })
        | ConnectError::Refused {
            reason: Refusal::Credential,
            message,
        } => CliFailure {
            code: "credentialRejected",
            message: format!(
                "connection admission or authentication for {machine_id} was rejected ({message}); \
                 this does not prove device revocation. Hub enrollment and target connection \
                 authentication are separate; inspect the route and peer authentication failure \
                 before requesting re-pairing or changing authorization"
            ),
            retryable: false,
            details: Some(
                json!({"machineId": machine_id, "stage": "remoteAdmission", "reason": "credentialRejected"}),
            ),
            exit: super::EXIT_FAILED,
        },
        ConnectError::Rejected(error) => rpc_error(RpcError::Remote(error)),
        // Nothing was consumed finding out that nobody was home, which is
        // exactly why retrying is safe and why a brief absence should not be
        // reported as breakage.
        ConnectError::Refused {
            reason: Refusal::Offline,
            ..
        } => CliFailure {
            code: "machineOffline",
            message: format!("{machine_id} is not currently connected to its relay"),
            retryable: true,
            details,
            exit: super::EXIT_UNREACHABLE,
        },
        ConnectError::Refused {
            reason: Refusal::Revoked,
            message,
        } => CliFailure {
            code: "credentialRevoked",
            message: format!(
                "the authority revoked the route or endpoint for {machine_id} ({message}); \
                 check the revocation with the machine owner. Re-pair only if device access \
                 was revoked and the user authorizes restoring it"
            ),
            retryable: false,
            details: Some(
                json!({"machineId": machine_id, "stage": "remoteAdmission", "reason": "revoked"}),
            ),
            exit: super::EXIT_FAILED,
        },
        ConnectError::Refused {
            reason: Refusal::Expired,
            message,
        } => CliFailure {
            code: "credentialExpired",
            message: format!(
                "connection admission for {machine_id} expired ({message}); establish a new \
                 connection using the current identity and a fresh ticket. Do not reuse the \
                 expired ticket; expiry alone does not require device re-pairing"
            ),
            retryable: true,
            details: Some(
                json!({"machineId": machine_id, "stage": "remoteAdmission", "reason": "expired"}),
            ),
            exit: super::EXIT_UNREACHABLE,
        },
        ConnectError::Refused { message, .. } => CliFailure {
            code: "relayUnavailable",
            message: format!("the relay in front of {machine_id} refused this call: {message}"),
            retryable: true,
            details,
            exit: super::EXIT_UNREACHABLE,
        },
        ConnectError::Unavailable(message) => CliFailure {
            code: "relayUnavailable",
            message: format!("could not reach {machine_id}: {message}"),
            retryable: true,
            details,
            exit: super::EXIT_UNREACHABLE,
        },
    }
}

/// Connects to whichever machine this invocation named.
///
/// Every command that can be routed goes through here, so there is exactly one
/// place where `--machine` turns into a different socket. A command that
/// forgot to use it would run locally while claiming to run elsewhere, which is
/// the one failure mode nobody would notice.
pub async fn connect_selected(selection: &Selection) -> Result<Rpc, CliFailure> {
    let Some(machine_id) = selection.machine.as_deref() else {
        return Rpc::connect().await.map_err(connect_error);
    };
    // A machine paired directly with this installation wins. Its credential is
    // this installation's own, so reaching it does not depend on a daemon
    // running here or on a Hub being up.
    if let Some(machine) = super::machines::lookup(machine_id)? {
        return Rpc::connect_remote(&machine)
            .await
            .map_err(|error| remote_connect_error(machine_id, error));
    }
    super::hosted::shared(machine_id).await
}

/// The same choice for a command that follows the target's events. Those
/// belong to one connection, so a hosted target gets one of its own.
pub async fn connect_selected_dedicated(selection: &Selection) -> Result<Rpc, CliFailure> {
    match selection.machine.as_deref() {
        Some(machine_id) if super::machines::lookup(machine_id)?.is_none() => {
            super::hosted::dedicated(machine_id).await
        }
        _ => connect_selected(selection).await,
    }
}

fn context_data(hello: &HelloResult, machine: Option<&str>) -> Value {
    // A mutually authenticated Hello withholds the machine's public identity,
    // because proving the shared credential already settled who answered and
    // repeating it would only tell an eavesdropper. So when a machine was
    // named, that name is the honest answer for what this resolved to.
    let (machine_id, machine_name) = match machine {
        Some(id) => (id.to_string(), String::new()),
        None => (hello.machine_id.clone(), hello.machine_name.clone()),
    };
    json!({
        "source": if machine.is_some() { "remoteDaemon" } else { "localDaemon" },
        "principal": {"type": if machine.is_some() { "pairedDevice" } else { "localUser" }},
        "defaultWorkspaceId": null,
        "workspaceSelection": "explicitOnly",
        "remoteExec": true,
        "deviceSelector": false,
        // Which machine this call actually resolved to, and how. An agent that
        // wants to know whether it is talking to itself should read this rather
        // than infer it from the absence of a flag.
        "target": {
            "machineId": machine_id,
            "machineName": machine_name,
            "resolvedFrom": if machine.is_some() { "--machine" } else { "loopback" },
            "transport": hello.transport,
            "credential": if machine.is_some() { "pairedDeviceSecret" } else { "loopbackAdmission" },
        },
        "workingDirectory": {"selector": "--cwd", "value": null, "inferred": false},
        "daemon": {
            "version": hello.daemon_version,
            "features": hello.features,
            "webProtocol": hello.web_protocol,
            "machineId": hello.machine_id,
            "machineName": hello.machine_name,
            "fingerprint": hello.fingerprint,
            "transport": hello.transport,
            // What that machine can hold a process to, as measured there
            // rather than assumed here. An agent weighing whether to run
            // something it does not fully trust reads this; null means the
            // daemon predates the question, which is not the same as "no"
            // (`genet-remote-execution.md` §7.5).
            "isolation": hello.isolation,
        }
    })
}

fn capabilities_data() -> Value {
    json!({
        "source": "staticCliContract",
        "effectiveAuthority": "context.authority",
        "providerConfiguration": {"request":"provider.configure","receipt":"provider.get","verification":"provider.verify","secretInput":"Human workbench -> daemon only","requiresConfirmation":true},
        "transport": "localDaemon",
        "readOnly": false,
        "agentConversation": {
            "sugar": "genet <agentId> \"<prompt>\"",
            "canonical": "agent.run",
            "reserved": super::target::RESERVED,
            "sessionBacked": true,
            "resume": ["--session", "--since-seq", "session.respond"],
            "permissionsWithoutAPerson": "denied unless --auto-approve; questions always stop",
        },
        // Kept a boolean because agents and scripts already branch on it. The
        // detail that does not fit in a boolean lives in `remote` beside it,
        // which is an added field rather than a changed type.
        "remoteExec": true,
        "remote": {
            "transports": ["rendezvous", "hostedHub"],
            "hostedHub": true,
            // The condition is stated because it is not one an agent could
            // guess from a boolean. The CLI holds no Hub enrolment of its own,
            // so a hosted machine is reached by borrowing the local daemon's —
            // which means this path needs a daemon running here, and the
            // rendezvous path does not.
            "hostedHubRequires": "a local daemon enrolled with the Hub",
            "resolutionOrder": ["machines.json", "hub.connect"],
            "selector": {"kind": "exactId", "flag": "--machine", "implicitDefault": false},
            "pairing": ["machine.pair", "device.invite"],
            "credentialStore": "machines.json",
        },
        // Commands run as the target daemon OS user. The separate machine
        // report describes kernel capabilities, not applied confinement.
        "isolation": {
            "arbitraryCommands": true,
            "commandLineParsing": false,
            "engine": null,
            // What a *machine* can enforce is not a property of this binary,
            // and answering it from here would be answering it about the
            // wrong computer. It is measured on the machine that would run
            // the process and reported where that machine speaks.
            "reportedBy": "context.daemon.isolation",
        },
        "deviceSelector": false,
        "workspaceSelector": {
            "kind": "exactId",
            "supportedBy": ["session.list"],
            "implicitDefault": false,
        },
        "workingDirectory": {
            "flag": "--cwd",
            "supportedBy": COMMAND_NAMES.iter().filter(|name| target::accepts_cwd(name))
                .collect::<Vec<_>>(),
            "inferred": false,
        },
        "commands": COMMAND_NAMES.iter().map(|name| json!({
            "name": name,
            "requiresDaemon": command_schema(name)["requiresDaemon"],
            "mutation": mutates(name),
            "routable": matches!(target::routing(name), Routing::Routable),
            "streaming": streams(name),
        })).collect::<Vec<_>>(),
    })
}

fn schema_data(command: Option<&str>) -> Value {
    match command {
        Some(command) => json!({"command": command_schema(command)}),
        None => json!({
            "commands": COMMAND_NAMES.iter().map(|name| command_schema(name)).collect::<Vec<_>>()
        }),
    }
}

fn command_schema(name: &str) -> Value {
    let (synopsis, requires_daemon, input) = match name {
        "update.check" => ("genet update check",true,object_input(json!({}),&[])),
        "update.live" | "update.app" => ("genet update live|app [--request-id <id>] [--resume-session <id>] [--wait]",true,object_input(json!({"requestId":{"type":"string"},"resumeSession":{"type":"string"},"wait":{"type":"boolean"}}),&[])),
        "update.status" => ("genet update status --request-id <id> [--wait]",false,object_input(json!({"requestId":{"type":"string"},"wait":{"type":"boolean"}}),&["requestId"])),
        "preview.feedback" => ("genet preview feedback show <id> [--workspace <workspace-id>]",true,object_input(json!({"id":{"type":"string"},"workspaceId":{"type":"string"}}), &["id"])) ,
        "client.list" => ("genet client list [--machine <coordinator>]", true, object_input(json!({}), &[])),
        "client.attach" => ("genet client attach <clientId> --label <operator> [--machine <coordinator>]", true, object_input(json!({"clientId":{"type":"string"},"label":{"type":"string"}}), &["clientId","label"])),
        "client.eval" => (
            "genet client eval <clientId> --session <capability> --script <js> [--machine <coordinator>]",
            true, object_input(json!({"clientId":{"type":"string"},"session":{"type":"string"},"script":{"type":"string"}}), &["clientId","session","script"])
        ),
        "client.act" => (
            "genet client act <clientId> --session <capability> --selector <css> [--value <text>] [--machine <coordinator>]",
            true, object_input(json!({"clientId":{"type":"string"},"session":{"type":"string"},"selector":{"type":"string"},"value":{"type":"string"}}), &["clientId","session","selector"])
        ),
        "client.result" => (
            "genet client result <clientId> --session <capability> --command <commandId> [--machine <coordinator>]",
            true, object_input(json!({"clientId":{"type":"string"},"session":{"type":"string"},"command":{"type":"string"}}), &["clientId","session","command"])
        ),
        "client.status" | "client.inspect" | "client.events" | "client.screenshot" | "client.reload" | "client.revoke" => (
            "genet client <verb> <clientId> --session <capability> [--machine <coordinator>]",
            true, object_input(json!({"clientId":{"type":"string"},"session":{"type":"string"}}), &["clientId","session"])
        ),
        "schema" => (
            "genet schema [command]",
            false,
            object_input(json!({"command": {"type": "string"}}), &[]),
        ),
        "status" | "daemon.status" => (
            if name == "status" { "genet status" } else { "genet daemon status" },
            false,
            object_input(json!({}), &[]),
        ),
        "provider.list" => ("genet provider list", true, object_input(json!({}), &[])),
        "provider.configure" => ("genet provider configure <id> --session <id> --action <stable-id> --base-url <url> --dialect <openai|anthropic> --label <name> [--model <id>]", true,
            object_input(json!({"providerId":{"type":"string"},"sessionId":{"type":"string"},"actionId":{"type":"string"},"baseUrl":{"type":"string"},"dialect":{"enum":["openai","anthropic"]},"label":{"type":"string"},"models":{"type":"array","items":{"type":"string"}}}), &["providerId","sessionId","actionId","baseUrl","dialect","label"])),
        "provider.get" | "provider.verify" => ("genet provider <get|verify> <action-id> --session <session-id>", true,
            object_input(json!({"actionId":{"type":"string"},"sessionId":{"type":"string"}}), &["actionId","sessionId"])),
        "context" => ("genet context", true, object_input(json!({}), &[])),
        "capabilities" => ("genet capabilities", false, object_input(json!({}), &[])),
        "speech.runtime.status" => (
            "genet speech runtime status",
            true,
            object_input(json!({}), &[]),
        ),
        "speech.runtime.probe" => (
            "genet speech runtime probe",
            true,
            object_input(json!({}), &[]),
        ),
        "speech.runtime.register" => (
            "genet speech runtime register --command <absolute-path> [--arg <value>...]",
            true,
            object_input(
                json!({
                    "command": {
                        "type": "string",
                        "minLength": 1,
                        "$comment": "an absolute executable path; never resolved through PATH or a shell",
                    },
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": 32,
                    },
                }),
                &["command"],
            ),
        ),
        "speech.runtime.unregister" => (
            "genet speech runtime unregister",
            true,
            object_input(json!({}), &[]),
        ),
        "file-access.list" => ("genet file-access list", true, object_input(json!({}), &[])),
        "file-access.configure" => ("genet file-access configure --expected-revision <revision> [--directory <path>]...", true, object_input(json!({"expectedRevision":{"type":"string"},"directories":{"type":"array","items":{"type":"string"}}}), &["expectedRevision"])),
        "access.status" => ("genet access status", true, object_input(json!({}), &[])),
        "access.request" => ("genet access request [--all | <id>...]", true, object_input(json!({"ids":{"type":"array","items":{"type":"string"}}}), &[])),
        "workspace.open" => ("genet workspace open <path>", true, object_input(json!({"root":{"type":"string"}}), &["root"])),
        "workspace.add-root" => ("genet workspace add-root <id> <path>", true, object_input(json!({"workspaceId":{"type":"string"},"root":{"type":"string"}}), &["workspaceId","root"])),
        "workspace.list" => ("genet workspace list", true, object_input(json!({}), &[])),
        "space.open" => (
            "genet space open <root>",
            true,
            object_input(json!({"root": {"type":"string", "minLength":1,
                "description":"Space directory or agent-space.genet.json on this machine"}}), &["root"]),
        ),
        "workspace.show" => (
            "genet workspace show <id>",
            true,
            object_input(
                json!({"workspaceId": {"type": "string", "minLength": 1}}),
                &["workspaceId"],
            ),
        ),
        "workspace.remove" => (
            "genet workspace remove <id> [--terminate]",
            true,
            object_input(
                json!({"workspaceId": {"type": "string", "minLength": 1},
                    "terminate": {"type": "boolean",
                        "description": "--terminate; first terminate running or waiting sessions, as workspace.terminate does"}}),
                &["workspaceId"],
            ),
        ),
        "workspace.terminate" => (
            "genet workspace terminate <id>",
            true,
            object_input(
                json!({"workspaceId": {"type": "string", "minLength": 1,
                    "description": "stops every session of the project and its members; nothing starts there again until workspace.resume"}}),
                &["workspaceId"],
            ),
        ),
        "workspace.resume" => (
            "genet workspace resume <id>",
            true,
            object_input(
                json!({"workspaceId": {"type": "string", "minLength": 1,
                    "description": "lifts workspace.terminate; restarts nothing by itself"}}),
                &["workspaceId"],
            ),
        ),
        "session.list" => (
            "genet session list [--limit <1..100>] [--cursor <nextCursor>] [--active] [--workspace <id>] [--include-archived] [--lean] | --since <start|cursor> --workspace <id>... [--include-archived] [--lean]",
            true,
            object_input(
                json!({
                    "workspaceId": {"type": ["string", "null"], "minLength": 1,
                        "description": "--workspace; scope to a project; ordinary discovery defaults to one page of 50; repeat only with --since to sync several projects"},
                    "limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 100,
                        "description": "--limit; one summary page, default 50; does not auto-follow nextCursor; excludes label/source filters"},
                    "cursor": {"type": ["string", "null"], "description": "--cursor; opaque nextCursor from the same machine and query; page size defaults to 50"},
                    "since": {"type": ["string", "null"], "description": "--since start|<cursor>; with one or more --workspace, returns sessions changed since the cursor plus removed, cursor, complete and reset; repeat with the returned cursor until complete; reset means the reply restarts the whole scope; needs session.changes.v1"},
                    "labels": {"type": "array", "items": {"type": "string", "minLength": 1},
                        "description": "--label, repeatable; AND filter on complete --active queries only, without --limit/--cursor; for history filter each page locally"},
                    "sourceKind": {"enum": ["human", "system", null],
                        "description": "--source-kind; human/system filter on complete --active queries only, without --limit/--cursor; for history filter each page locally"},
                    "includeArchived": {"type": "boolean", "description": "--include-archived; include archived sessions"},
                    "lean": {"type": "boolean", "description": "--lean; legacy field projection, not a query scope; use with explicit --limit, --active or --since; bare --lean is refused to prevent old scripts mistaking one page for all history"},
                    "active": {"type": "boolean", "description": "--active; complete current work via session.active-page.v1; combine --include-archived for archived obligations"},
                }),
                &[],
            ),
        ),
        "session.get" => (
            "genet session get <id> [--summary]",
            true,
            object_input(
                json!({"sessionId": {"type": "string", "minLength": 1},
                    "summaryOnly": {"type": "boolean", "description": "Compatibility alias; session get always returns data.summary from metadata/current state, without history; requires session.summary.v1"}}),
                &["sessionId"],
            ),
        ),
        "session.input-receipts" => session_schema_required(
            "genet session input-receipts <session-id> <message-id>... [--machine <id>]",
            json!({"messageIds": {
                "type": "array",
                "items": {"type": "string", "pattern": "^[A-Za-z0-9_.-]{1,128}$"},
                "minItems": 1, "maxItems": MAX_INPUT_RECEIPT_IDS, "uniqueItems": true,
                "description": "Stable message IDs in request order; requires session.input-receipts.v1 on the target"
            }}),
            &["sessionId", "messageIds"],
        ),
        "session.components" => session_schema("genet session components <id>", json!({})),
        "shell" => (
            "genet shell [--workspace <id> | --cwd <dir>] [--machine <id>] [--env NAME=VALUE]... \
             [--timeout <s>] [--max-output <bytes>] -- <command> [args...]",
            true,
            object_input(
                json!({
                    "argv": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "$comment": "a list, never a command line: it is not parsed by a shell, \
                                     so nothing in it can become a second command",
                    },
                    "workspaceId": {"type": ["string", "null"], "minLength": 1},
                    "env": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "$comment": "added to the machine's environment, overriding it name by \
                                     name; there is no way to ask for a cleared one",
                    },
                    "timeout": {
                        "type": ["integer", "null"],
                        "minimum": 1,
                        "$comment": "seconds; absent means the command may run indefinitely, so a \
                                     caller that cannot interrupt it should say a number",
                    },
                    "maxOutput": {
                        "type": "integer",
                        "minimum": 0,
                        "default": super::shell::DEFAULT_MAX_OUTPUT_BYTES,
                        "$comment": "bytes of output to repeat; past it the middle is dropped and \
                                     a shell.truncated record says how much, 0 means all of it",
                    },
                    "stdin": {
                        "type": "string",
                        "$comment": "not an option: whatever is piped into this process is sent as \
                                     the command's standard input, and a terminal is not read \
                                     from. Input that has to depend on the command's output is a \
                                     terminal's job, not this one's",
                    },
                }),
                &["argv"],
            ),
        ),
        "file.download" => (
            "genet file download --from <machineId> <source> <destination> [--overwrite] \
             [--no-wait] [--timeout <s>]",
            true,
            object_input(
                json!({
                    "from": {
                        "type": "string",
                        "minLength": 1,
                        "$comment": "the machine the file is on, from `machine list --reachable`; \
                                     the file lands on the machine running this command, so \
                                     to receive elsewhere run it there (e.g. through \
                                     `--machine <id> shell`)",
                    },
                    "source": {"type": "string", "minLength": 1, "$comment": "absolute path on the source machine"},
                    "destination": {
                        "type": "string",
                        "minLength": 1,
                        "$comment": "file path on this machine; relative paths resolve against \
                                     the caller's directory; an existing file is refused \
                                     unless overwrite",
                    },
                    "overwrite": {"type": "boolean"},
                    "wait": {"type": "boolean", "$comment": "default true; --no-wait returns transfer.started at once"},
                    "timeout": {
                        "type": ["integer", "null"],
                        "minimum": 1,
                        "$comment": "seconds to wait; the transfer itself keeps running after \
                                     the wait ends, and asking for the same download again \
                                     resumes it rather than starting over",
                    },
                }),
                &["from", "source", "destination"],
            ),
        ),
        "file.transfer.status" => (
            "genet file transfer status [<transferId>]",
            true,
            object_input(json!({"transferId": {"type": ["string", "null"]}}), &[]),
        ),
        "file.transfer.cancel" => (
            "genet file transfer cancel <transferId>",
            true,
            object_input(json!({"transferId": {"type": "string", "minLength": 1}}), &["transferId"]),
        ),
        "hook.list" => (
            "genet hook list [--workspace <id>]",
            true,
            object_input(
                json!({
                    "workspaceId": {"type": ["string", "null"], "minLength": 1,
                        "description": "--workspace; defaults to the project the working directory is in"},
                }),
                &[],
            ),
        ),
        "process.list" => (
            "genet process list [--machine <id>]",
            true,
            object_input(json!({}), &[]),
        ),
        "process.kill" => (
            "genet process kill <pid> [--session <id>] [--machine <id>]",
            true,
            object_input(
                json!({
                    "pid": {"type": "integer", "minimum": 1},
                    "sessionId": {
                        "type": ["string", "null"],
                        "minLength": 1,
                        "$comment": "looked up from the list when absent; the machine will only \
                                     end a process the named session is answerable for",
                    },
                }),
                &["pid"],
            ),
        ),
        "process.killAll" => (
            "genet process kill-all --session <id> [--machine <id>]",
            true,
            object_input(
                json!({"sessionId": {"type": "string", "minLength": 1}}),
                &["sessionId"],
            ),
        ),
        "agent.list" => (
            "genet agent list [--routes] [--tag <tier>]... [--media image|video]",
            true,
            object_input(
                json!({
                    "routes": {"type": "boolean", "default": false,
                        "description": "--routes; print only the routable Agent/model pairs, one per line: agentId, modelId, tags, cost, default. This is what `agent run --tag` chooses from"},
                    "tags": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 40}, "maxItems": 4,
                        "description": "--tag, repeatable; implies --routes; keep routes whose tags contain every one (Ultra, Max, Pro, Flash, Mini, 图片理解, 视频理解, or a Human-defined tag)"},
                    "media": {"type": "array", "items": {"enum": ["image", "video"]}, "maxItems": 2,
                        "description": "--media; implies --routes; keep routes that understand the medium"},
                }),
                &[],
            ),
        ),
        "agent.show" | "agent.reload" | "agent.reset" => (
            match name {
                "agent.show" => "genet agent show <id>",
                "agent.reload" => "genet agent reload <id>",
                _ => "genet agent reset <id>",
            },
            true,
            object_input(json!({"agentId": {"type": "string", "minLength": 1}}), &["agentId"]),
        ),
        "agent.action" => (
            "genet agent action <id> <action>",
            true,
            object_input(
                json!({
                    "agentId": {"type": "string", "minLength": 1},
                    "actionId": {"type": "string", "minLength": 1,
                        "$comment": "one of the ids in the Agent's `actions`; needs the settings grant"},
                }),
                &["agentId", "actionId"],
            ),
        ),
        "agent.test" => (
            "genet agent test <id> [--live]",
            true,
            object_input(
                json!({
                    "agentId": {"type": "string", "minLength": 1},
                    "live": {"type": "boolean", "default": false},
                }),
                &["agentId"],
            ),
        ),
        "agent.logs" => (
            "genet agent logs <id> [--lines <1-500>]",
            true,
            object_input(
                json!({
                    "agentId": {"type": "string", "minLength": 1},
                    "lines": {"type": ["integer", "null"], "minimum": 1, "maximum": 500},
                }),
                &["agentId"],
            ),
        ),
        "agent.run" => (
            "genet agent run (--agent <id> | --tag <tier>... [--media image|video]) \"<prompt>\" [--cwd <dir> | --workspace <id>] \
             [--session <id>] [--model <id>] [--mode <id>] [--effort <id>] [--title <t>] \
             [--label <label>]... [--description <text>] [--system] [--creation-id <id>] [--prepare-only] [--message-id <id>] [--wait|--no-wait] [--since-seq <n>] \
             [--auto-approve] [--timeout <s>] [--open-workspace]",
            true,
            object_input(
                json!({
                    "agentId": {"type": "string", "minLength": 1,
                        "description": "required unless --tag is given; with --tag routing chooses the Agent and model"},
                    "tags": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 40}, "minItems": 0, "maxItems": 4,
                        "description": "--tag, repeatable; resolve the Agent and model from machine routing at creation (cheapest live route whose tags contain every one: Ultra, Max, Pro, Flash, Mini, 图片理解, 视频理解). Exclusive with --agent, --model, --mode, --session. Fails with agentTagRouteUnavailable and creates nothing when no route matches"},
                    "media": {"type": "array", "items": {"enum": ["image", "video"]}, "maxItems": 2,
                        "description": "--media, only with --tag; the task contains images or video, so the route must understand them"},
                    "prompt": {"type": "string", "minLength": 1},
                    "system": {"type": "boolean", "description": "--system; script-created input, never a Human decision"},
                    "messageId": {"type": "string", "minLength": 1, "maxLength": 128, "description": "--message-id; durable acceptance with stable input identity"},
                    "creationId": {"type": "string", "pattern": "^[A-Za-z0-9._-]{1,128}$", "description": "--creation-id; opt-in durable creation identity; same intent returns original SID; conflicts/deletion refuse; requires session.create-id.v1"},
                    "prepareOnly": {"type": "boolean", "description": "--prepare-only; requires creationId and session.prepare.v1; return SID without sending the prompt; persist relationships before explicit session send"},
                    "sessionId": {"type": ["string", "null"], "minLength": 1},
                    "workspaceId": {"type": ["string", "null"], "minLength": 1},
                    "modelId": {"type": ["string", "null"], "minLength": 1},
                    "modeId": {"type": ["string", "null"], "minLength": 1},
                    "effortId": {"type": ["string", "null"], "minLength": 1},
                    "title": {"type": ["string", "null"], "minLength": 1},
                    "labels": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 10},
                        "description": "--label, repeatable; added to the session before the prompt is sent"},
                    "description": {"type": ["string", "null"], "minLength": 1, "maxLength": 300,
                        "description": "--description; one line, like a Skill description: what this session does and when to ask it. Set before the prompt is sent, at most 300 bytes"},
                    "wait": {"type": "boolean", "description": "defaults to false with messageId, true otherwise; --wait is incompatible with messageId"},
                    "sinceSeq": {"type": ["integer", "null"], "minimum": 0},
                    "autoApprove": {"type": "boolean", "default": false},
                    "timeout": {"type": ["integer", "null"], "minimum": 1},
                    "openWorkspace": {"type": "boolean", "default": false},
                }),
                &["prompt"],
            ),
        ),
        "session.ask" => (
            "genet session ask <id> --question <text> [--choice <label>]... [--request-id <id>] [--title <text>] [--no-text]",
            false,
            object_input(json!({
                "sessionId": {"type": "string", "minLength": 1},
                "question": {"type": "string", "minLength": 1, "maxLength": 2048},
                "choices": {"type": "array", "maxItems": 8, "items": {"type": "string", "minLength": 1, "maxLength": 200}},
                "requestId": {"type": "string", "description": "stable question identity; reuse only for the identical question"},
                "title": {"type": "string", "maxLength": 200},
                "freeform": {"type": "boolean", "default": true},
            }), &["sessionId", "question"]),
        ),
        "session.send" => (
            "genet session send <id> \"<text>\" [--system] [--message-id <id> [--task-run <run>]] [--wait|--no-wait] [--timeout <s>]",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "prompt": {"type": "string", "minLength": 1},
                    "system": {"type": "boolean", "description": "--system; explicitly attributed script notice; requires stable messageId and never lifts a pause"},
                    "messageId": {"type": "string", "minLength": 1, "maxLength": 128,
                        "description": "--message-id; stable receipt ID, requires session.input.v1; returns acceptance"},
                    "taskRunId": {"type": "string", "minLength": 1,
                        "description": "--task-run; optional related Run owned by this PM; requires messageId"},
                    "wait": {"type": "boolean",
                        "description": "defaults to false with messageId, true otherwise; --wait is incompatible with messageId"},
                    "timeout": {"type": ["integer", "null"], "minimum": 1},
                }),
                &["sessionId", "prompt"],
            ),
        ),
        "session.respond" => (
            "genet session respond <id> --request <rid> (--choose <optionId> | --text \"...\" [--question <qid>])",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "requestId": {"type": "string", "minLength": 1},
                    "optionId": {"type": "string", "minLength": 1, "description": "--choose: one of the offered options"},
                    "text": {"type": "string", "minLength": 1, "description": "--text: your own answer, with no option picked; mutually exclusive with optionId"},
                    "questionId": {"type": "string", "minLength": 1, "description": "--question: which question --text answers, when the request asks more than one"},
                }),
                &["sessionId", "requestId"],
            ),
        ),
        "session.label" => (
            "genet session label <id> [--add <label>]... [--remove <label>]...",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "add": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 10},
                        "description": "--add, repeatable; trimmed, at most 10 characters, at most 16 labels per session"},
                    "remove": {"type": "array", "items": {"type": "string", "minLength": 1},
                        "description": "--remove, repeatable; applied before --add, so --remove old --add new renames atomically"},
                }),
                &["sessionId"],
            ),
        ),
        "session.describe" => (
            "genet session describe <id> \"<text>\"",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "text": {"type": "string", "maxLength": 300,
                        "description": "one line, like a Skill description: what this session does and when to ask it; at most 300 bytes; an empty string clears it"},
                }),
                &["sessionId", "text"],
            ),
        ),
        "session.model" => (
            "genet session model <id> (--model <id> [--effort <level>] | --effort <level> | --tag <tier>... [--media image|video])",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "modelId": {"type": ["string", "null"], "minLength": 1,
                        "description": "--model; pin a model the session's own Agent offers. Refused with sessionRouted when the session follows tag routing"},
                    "effortId": {"type": ["string", "null"], "minLength": 1,
                        "description": "--effort; the thinking level, a level the current model offers"},
                    "tags": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 40}, "maxItems": 4,
                        "description": "--tag, repeatable; move the session to the cheapest live route with every tier. The session then follows routing at each send; an Agent change keeps the visible history and starts a new native thread. Exclusive with --model and --effort"},
                    "media": {"type": "array", "items": {"enum": ["image", "video"]}, "maxItems": 2,
                        "description": "--media, only with --tag"},
                }),
                &["sessionId"],
            ),
        ),
        "session.archive" => (
            "genet session archive <id> [--unarchive]",
            true,
            object_input(
                json!({
                    "sessionId": {"type": "string", "minLength": 1},
                    "archived": {"type": "boolean", "default": true, "description": "--unarchive sets archived=false"},
                }),
                &["sessionId"],
            ),
        ),
        "session.interrupt" | "session.close" => (
            if name == "session.close" {
                "genet session close <id>"
            } else {
                "genet session interrupt <id>"
            },
            true,
            object_input(
                json!({"sessionId": {"type": "string", "minLength": 1}}),
                &["sessionId"],
            ),
        ),
        "machine.list" => ("genet machine list [--paired | --reachable]", true, object_input(json!({
            "reachable": {"type":"boolean", "default":false,
                "description":"Compatibility alias for the default: this machine, direct records and the current identity's Hub directory; no target connection probes"},
            "paired": {"type":"boolean", "default":false,
                "description":"Only direct pairing records; does not query the Hub. Mutually exclusive with reachable. The thin CLI still requires the local daemon"}
        }), &[])),
        "machine.show" => (
            "genet machine show <machineId> [--paired]",
            true,
            object_input(
                json!({"machineId": {"type": "string", "minLength": 1},
                    "paired": {"type": "boolean", "default": false,
                        "description": "Only inspect a direct pairing record; default resolves through the same directory as machine list"}}),
                &["machineId"],
            ),
        ),
        "machine.pair" => (
            "genet machine pair <code> --endpoint <url> [--name <label>]",
            false,
            object_input(
                json!({
                    "code": {"type": "string", "minLength": 1},
                    "endpoint": {"type": "string", "minLength": 1},
                    "name": {"type": ["string", "null"], "minLength": 1},
                }),
                &["code", "endpoint"],
            ),
        ),
        "machine.forget" => (
            "genet machine forget <machineId>",
            false,
            object_input(
                json!({"machineId": {"type": "string", "minLength": 1}}),
                &["machineId"],
            ),
        ),
        "device.list" => ("genet device list", true, object_input(json!({}), &[])),
        "device.invite" => ("genet device invite", true, object_input(json!({}), &[])),
        "device.revoke" => (
            "genet device revoke <deviceId>",
            true,
            object_input(
                json!({"deviceId": {"type": "string", "minLength": 1}}),
                &["deviceId"],
            ),
        ),
        "session.inspect" => session_schema(
            "genet session inspect <id> [--through-round <round-id>]",
            json!({"throughRoundId": nullable_string()}),
        ),
        "session.narrative" => session_schema(
            "genet session narrative <id> [--through-round <round-id>] [--item <item-id> | --cursor <cursor>] [--limit <n>]",
            json!({
                "throughRoundId": nullable_string(),
                "itemId": nullable_string(),
                "cursor": nullable_string(),
                "limit": nullable_integer(),
            }),
        ),
        "session.rounds" => session_schema(
            "genet session rounds <id> [--through-round <round-id>] [--cursor <cursor>] [--limit <n>]",
            json!({
                "throughRoundId": nullable_string(),
                "cursor": nullable_string(),
                "limit": nullable_integer(),
            }),
        ),
        "session.trunks" => session_schema_required(
            "genet session trunks <id> --round <round-id> [--cursor <cursor>] [--limit <n>]",
            json!({
                "roundId": {"type": "string", "minLength": 1},
                "cursor": nullable_string(),
                "limit": nullable_integer(),
            }),
            &["sessionId", "roundId"],
        ),
        "session.trunk" => session_schema_required(
            "genet session trunk <id> --round <round-id> --index <n>",
            json!({
                "roundId": {"type": "string", "minLength": 1},
                "index": {"type": "integer", "minimum": 0},
            }),
            &["sessionId", "roundId", "index"],
        ),
        "session.blob" => session_schema_required(
            "genet session blob <id> --ref <opaque-ref>",
            json!({"ref": {"type": "string", "minLength": 1}}),
            &["sessionId", "ref"],
        ),
        "session.context" => session_schema(
            "genet session context <id> [--through-round <round-id>] [--budget-tokens <n>]",
            json!({
                "throughRoundId": nullable_string(),
                "tokenBudget": nullable_integer(),
            }),
        ),
        _ => unreachable!("schema names are validated before lookup"),
    };
    json!({
        "name": name,
        "synopsis": synopsis,
        "requiresDaemon": requires_daemon,
        "mutation": mutates(name),
        "routable": matches!(target::routing(name), Routing::Routable),
        "streaming": streams(name),
        "inputSchema": with_selectors(name, run_selection_schema(name, input)),
        "outputSchema": match name {
            "session.get" => {
                let mut schema = single_output(name);
                schema["properties"]["data"] = object_input(
                    json!({"summary": session_summary_schema()}), &["summary"]);
                schema["properties"]["data"]["description"] = json!(
                    "Current state only, including with legacy --summary. Read data.summary, not data.session.summary; use session narrative/rounds for messages. A failed read is unknown, never idle or absent success.");
                schema
            },
            "session.input-receipts" => {
                let mut schema = single_output(name);
                schema["properties"]["data"] = object_input(
                    json!({
                        "sessionId": {"type": "string"},
                        "paused": {"type": ["boolean", "null"]},
                        "items": {"type": "array", "items": {
                            "type": "object", "required": ["messageId", "lookup"],
                            "properties": {
                                "messageId": {"type": "string"},
                                "lookup": {"enum": ["found", "notFound", "unknown", "historyOnly"]},
                                "source": {"type": "string"},
                                "receivedAtMs": nullable_integer(),
                                "delivery": {"enum": ["receiving", "queued", "sent", "handled"]},
                                "turnId": nullable_string(),
                                "executionEvidence": {"enum": ["linked", "unknown"]},
                                "turnOutcome": {"enum": ["completed", "failed", "canceled", null]},
                            },
                            "if": {"properties": {"lookup": {"const": "found"}}},
                            "then": {"required": ["source", "receivedAtMs", "delivery", "turnId", "executionEvidence", "turnOutcome"]}
                        }},
                    }),
                    &["sessionId", "paused", "items"],
                );
                schema["properties"]["data"]["description"] = json!(
                    "Ordered ledger snapshot. A linked turn does not confirm execution. notFound means absent from this snapshot and is not permission to resend."
                );
                schema
            },
            "session.list" => {
                let mut schema = single_output(name);
                schema["properties"]["data"] = json!({
                    "type": "object",
                    "required": ["sessions", "complete", "machineId"],
                    "properties": {
                        "sessions": {"type": "array", "items": session_summary_schema()},
                        "complete": {"type": "boolean", "description": "Whether this query scope is complete; false is not evidence that a missing session does not exist"},
                        "machineId": {"type": "string", "description": "Source machine; never mix its cursors with another machine"},
                        "workspaceId": nullable_string(),
                        "nextCursor": {"type": ["string", "null"], "description": "History page: pass unchanged to --cursor with the same machine, workspace, archive and activity choices; null ends paging. Default list is one page of 50; --active without a limit drains current work, not idle history"},
                        "workspaceIds": {"type": "array", "items": {"type": "string"}},
                        "cursor": {"type": "string", "description": "--since mode only: use with --since, never --cursor; continue even after complete:true to poll for later changes"},
                        "removed": {"type": "array", "items": {"type": "string"}, "description": "--since mode only: remove these session IDs from the cached scope"},
                        "reset": {"type": "boolean", "description": "--since mode only: discard the previous scoped snapshot before applying this response and its continuations"}
                    },
                    "oneOf": [
                        {"required": ["workspaceId", "nextCursor"], "not": {"required": ["cursor"]}},
                        {"required": ["workspaceIds", "cursor", "removed", "reset"], "not": {"required": ["nextCursor"]}}
                    ]
                });
                schema
            },
            "update.check" => single_output("update.check"),
            "update.live" | "update.app" | "update.status" => single_output("update.status"),
            "status" | "daemon.status" => json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "required": ["running", "version"],
                "properties": {"running": {"type": "boolean"}, "version": {"type": "string"}},
                "$comment": "Native process facts, not a genet.cli/v1 envelope. A successful query may report running:false."
            }),
            _ if name.starts_with("client.") => single_output("client.debug"),
            "file.download" => json!({
                "type": "object",
                "$comment": "JSON Lines; transfer.started first, transfer.progress every 10s \
                             while waiting, then transfer.result (completed, or waited:false \
                             after --timeout) or error (transferFailed, transferInterrupted, \
                             transferCanceled, destinationExists). Completion means the file \
                             was verified against the source's SHA-256 and renamed into place.",
                "required": ["schema", "type"],
                "properties": {"schema": {"const": CLI_SCHEMA},
                    "type": {"enum": ["transfer.started", "transfer.progress", "transfer.result", "error"]}},
            }),
            "file.transfer.status" => {
                let mut schema = single_output("transfer");
                schema["properties"]["type"] = json!({"enum": ["transfer", "transfers"]});
                schema
            },
            "file.transfer.cancel" => single_output("transfer.cancel"),
            _ if !streams(name) => single_output(name),
            "shell" => command_output(),
            _ => stream_output(),
        },
    })
}

/// What a running command prints: the same envelope per line, and the two
/// output streams named rather than merged.
///
/// `shell.exit` is the terminal record and carries the command's own status.
/// The exit code of the CLI process deliberately does not: its codes are
/// frozen and describe whether the CLI could do its job, so a command exiting 4
/// must not be indistinguishable from a machine refusing the request.
fn command_output() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$comment": "JSON Lines: one envelope per line, in order",
        "type": "object",
        "required": ["schema", "type"],
        "properties": {
            "schema": {"const": CLI_SCHEMA},
            "type": {
                "enum": [
                    "shell.started",
                    "shell.output",
                    "shell.truncated",
                    "shell.exit",
                    "error",
                ],
            },
        },
        "x-terminalTypes": ["shell.exit", "error"],
        "x-streams": ["stdout", "stderr"],
        "x-exitCode": "shell.exit.data.exitCode, not the exit code of this process",
        "x-timedOut": "shell.exit.data.timedOut: the command was ended because it \
                       reached --timeout rather than because it finished. Its exit \
                       code is the one for being killed, which on its own would not \
                       tell you that retrying with more time is the sensible thing.",
        "x-truncated": "shell.truncated, if present, means the output did not fit in \
                        --max-output: the records before it are the beginning and the \
                        ones after it are the end, and droppedBytes is what was in \
                        between. The kept end arrives after this record rather than \
                        in its place in the stream.",
    })
}

fn streams(name: &str) -> bool {
    matches!(
        name,
        "shell" | "file.download" | "agent.run" | "session.send"
    )
}

fn single_output(name: &str) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "type", "data"],
        "properties": {
            "schema": {"const": CLI_SCHEMA},
            "type": {"const": name},
            "data": {"type": "object"},
        }
    })
}

// Describe the CLI's useful state fields without cloning the entire evolving
// protocol type; optional coordination/interaction projections remain additive.
fn session_summary_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id", "workspaceId", "agentId", "status", "archived", "createdAtMs", "updatedAtMs"],
        "properties": {
            "id": {"type": "string"},
            "workspaceId": {"type": "string"},
            "agentId": {"type": "string"},
            "title": nullable_string(),
            "status": {"type": "string", "description": "Native execution status; inspect interactionSummary and coordination for pending input/work independently"},
            "modelId": nullable_string(),
            "labels": {"type": "array", "items": {"type": "string"}},
            "archived": {"type": "boolean"},
            "createdAtMs": {"type": "integer"},
            "updatedAtMs": {"type": "integer"},
            "interactionSummary": {"type": "object", "description": "Optional pending user-interaction projection; absence is not a history transcript"},
            "coordination": {"type": "object", "description": "Optional current coordination obligations, independent of native status"}
        }
    })
}

/// A watched conversation prints many lines, but not a second envelope shape:
/// each line is the same three fields with a different `type`, and the last one
/// is always terminal so a reader knows it is done without relying on EOF —
/// which could equally mean the pipe broke.
fn stream_output() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$comment": "JSON Lines: one envelope per line, in order",
        "type": "object",
        "required": ["schema", "type"],
        "properties": {
            "schema": {"const": CLI_SCHEMA},
            "type": {"enum": [
                "session.created",
                "session.attached",
                "session.desync",
                "session.event",
                "session.result",
                "error",
            ]},
        },
        "x-terminalTypes": ["session.result", "error"],
        "x-resultStatuses": [
            "completed", "failed", "canceled", "waiting",
            "detached", "timedOut", "disconnected", "running", "accepted",
        ],
    })
}

/// Adds the global selectors to a command's input schema, but only where they
/// mean something. A command that would reject `--machine` at runtime must not
/// advertise it here, or the map an agent reads once will send it down a path
/// that always fails.
fn with_selectors(name: &str, mut input: Value) -> Value {
    let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut) else {
        return input;
    };
    if matches!(target::routing(name), Routing::Routable) {
        // Named for the flag rather than for what it holds, so it cannot
        // collide with a command whose own subject is a machine id. `genet
        // machine show m_a --machine m_b` is a coherent thing to type, and a
        // schema that spelled both of those `machineId` could not say so.
        properties.insert(
            "machine".into(),
            json!({
                "type": ["string", "null"],
                "minLength": 1,
                "description": "--machine; exact id of a paired machine, never a name or a prefix",
            }),
        );
    }
    if target::accepts_cwd(name) {
        properties.insert(
            "cwd".into(),
            json!({
                "type": ["string", "null"],
                "minLength": 1,
                "description": "--cwd; working directory on the target machine, absolute when --machine is used",
            }),
        );
    }
    input
}

fn session_schema(synopsis: &'static str, extra: Value) -> (&'static str, bool, Value) {
    session_schema_required(synopsis, extra, &["sessionId"])
}

fn session_schema_required(
    synopsis: &'static str,
    extra: Value,
    required: &[&str],
) -> (&'static str, bool, Value) {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "sessionId".into(),
        json!({"type": "string", "minLength": 1}),
    );
    properties.extend(extra.as_object().cloned().unwrap_or_default());
    (
        synopsis,
        true,
        object_input(Value::Object(properties), required),
    )
}

fn nullable_string() -> Value {
    json!({"type": ["string", "null"], "minLength": 1})
}

fn nullable_integer() -> Value {
    json!({"type": ["integer", "null"], "minimum": 0})
}

fn object_input(properties: Value, required: &[&str]) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn run_selection_schema(name: &str, mut schema: Value) -> Value {
    if name == "agent.run" {
        // Resuming a session, choosing an Agent, and routing by tags are all
        // public entry paths. A tag route must not require an explicit Agent.
        schema["anyOf"] = json!([
            {"required": ["agentId"]},
            {"required": ["tags"], "properties": {"tags": {"minItems": 1}}},
            {"required": ["sessionId"], "properties": {"sessionId": {"type": "string"}}}
        ]);
        schema["allOf"] = json!([
            {"if": {"required": ["tags"], "properties": {"tags": {"minItems": 1}}},
             "then": {"not": {"anyOf": [
                 {"required": ["agentId"]}, {"required": ["modelId"]},
                 {"required": ["modeId"]}, {"required": ["sessionId"]}
             ]}}}
        ]);
    }
    schema
}

fn workspaces(reply: Reply) -> Result<Vec<WorkspaceInfo>, CliFailure> {
    match reply {
        Reply::Workspaces(workspaces) => Ok(workspaces),
        other => Err(unexpected_reply("workspaces", &other)),
    }
}

fn sessions(reply: Reply) -> Result<Vec<SessionSummary>, CliFailure> {
    match reply {
        Reply::Sessions(sessions) => Ok(sessions),
        other => Err(unexpected_reply("sessions", &other)),
    }
}

fn component_instances(
    reply: Reply,
) -> Result<Vec<genehub_proto::ComponentInstanceInfo>, CliFailure> {
    match reply {
        Reply::SessionComponents(instances) => Ok(instances),
        other => Err(unexpected_reply("session components", &other)),
    }
}

fn inspection(reply: Reply) -> Result<SessionInspection, CliFailure> {
    match reply {
        Reply::SessionInspection(value) => Ok(value),
        other => Err(unexpected_reply("session inspection", &other)),
    }
}

fn narrative(reply: Reply) -> Result<SessionNarrativePage, CliFailure> {
    match reply {
        Reply::SessionNarrative(value) => Ok(value),
        other => Err(unexpected_reply("session narrative", &other)),
    }
}

fn round_page(reply: Reply) -> Result<SessionRoundPage, CliFailure> {
    match reply {
        Reply::SessionRounds(value) => Ok(value),
        other => Err(unexpected_reply("session rounds", &other)),
    }
}

fn round_layer(reply: Reply) -> Result<RoundLayer, CliFailure> {
    match reply {
        Reply::RoundLayer(value) => Ok(value),
        other => Err(unexpected_reply("round layer", &other)),
    }
}

fn round_trunk(reply: Reply) -> Result<RoundTrunk, CliFailure> {
    match reply {
        Reply::RoundTrunk(value) => Ok(value),
        other => Err(unexpected_reply("round trunk", &other)),
    }
}

fn blob(reply: Reply) -> Result<genehub_proto::BlobPayload, CliFailure> {
    match reply {
        Reply::Blob(value) => Ok(value),
        other => Err(unexpected_reply("blob", &other)),
    }
}

fn session_context(reply: Reply) -> Result<SessionContext, CliFailure> {
    match reply {
        Reply::SessionContext(value) => Ok(value),
        other => Err(unexpected_reply("session context", &other)),
    }
}

pub fn unexpected_reply(expected: &str, actual: &Reply) -> CliFailure {
    CliFailure::protocol(format!(
        "the local daemon returned {}, expected {expected}",
        reply_kind(actual)
    ))
}

pub fn reply_kind(reply: &Reply) -> &'static str {
    match reply {
        Reply::ClientDebug(_) => "client debug",
        Reply::Hello(_) => "hello",
        Reply::Subscribed { .. } => "subscribed",
        Reply::Agents(_) => "agents",
        Reply::AgentRequests(_) => "agent requests",
        Reply::AgentTestResult { .. } => "agent test result",
        Reply::AgentLogs { .. } => "agent logs",
        Reply::HubStatus(_) => "hub status",
        Reply::HubClaim { .. } => "hub claim",
        Reply::HubMachines(_) => "hub machines",
        Reply::HubTicket(_) => "hub ticket",
        Reply::Devices { .. } => "devices",
        Reply::Invite(_) => "invite",
        Reply::Claimed(_) => "claimed device",
        Reply::RemoteAccess(_) => "remote access",
        Reply::Settings(_) => "settings",
        Reply::CallerAuthority(_) => "caller authority",
        Reply::Providers(_) => "providers",
        Reply::ProviderOperation(_) => "provider operation",
        Reply::SpeechCapabilities(_) => "speech capabilities",
        Reply::SpeechRuntimeStatus(_) => "speech runtime status",
        Reply::SpeechContext(_) => "speech context",
        Reply::SpeechFeedbackReceipt(_) => "speech feedback receipt",
        Reply::Log(_) => "log",
        Reply::Diagnostics(_) => "diagnostics",
        Reply::Update(_) => "update",
        Reply::UpdateDownload(_) => "update download",
        Reply::Session(_) => "session",
        Reply::ForkTransfer(_) => "forkTransfer",
        Reply::Sessions(_) => "sessions",
        Reply::SessionPages(_) => "sessionPages",
        Reply::SessionChanges(_) => "sessionChanges",
        Reply::SessionInputReceipts(_) => "session input receipts",
        Reply::SessionDrafts(_) => "session drafts",
        Reply::PreviewAnnotations(_) => "preview annotations",
        Reply::SessionComponents(_) => "session components",
        Reply::SessionImports(_) => "session imports",
        Reply::Snapshot(_) => "session snapshot",
        Reply::SessionInspection(_) => "session inspection",
        Reply::SessionNarrative(_) => "session narrative",
        Reply::SessionRounds(_) => "session rounds",
        Reply::SessionContext(_) => "session context",
        Reply::RoundLayer(_) => "round layer",
        Reply::RoundTrunk(_) => "round trunk",
        Reply::RoundTrunks(_) => "round trunks",
        Reply::Blob(_) => "blob",
        Reply::Blobs(_) => "blobs",
        Reply::SessionArtifactUpload(_) => "session artifact upload",
        Reply::SessionArtifact(_) => "session artifact",
        Reply::AgentSpaceChangePlan(_) => "agent space change plan",
        Reply::Workspace(_) => "workspace",
        Reply::Workspaces(_) => "workspaces",
        Reply::Directory(_) => "directory",
        Reply::FileTree(_) => "file tree",
        Reply::GitStatus(_) => "git status",
        Reply::GitDiff { .. } => "git diff",
        Reply::GitCommit { .. } => "git commit",
        Reply::Pty { .. } => "pty",
        Reply::Processes(_) => "background processes",
        Reply::PreviewFeedback(_) => "preview feedback",
        Reply::FileAccess(_) => "fileAccess",
        Reply::Access(_) => "access",
        Reply::AccessSetup(_) => "accessSetup",
        Reply::Ack => "ack",
    }
}

/// The routing failures the router names at the front of its message.
fn routing_failure_name(message: &str) -> Option<&'static str> {
    let (name, _) = message.split_once(": ")?;
    match name {
        "agentTagRouteUnavailable" => Some("agentTagRouteUnavailable"),
        "agentTagInvalid" => Some("agentTagInvalid"),
        _ => None,
    }
}

pub fn rpc_error(error: RpcError) -> CliFailure {
    match error {
        RpcError::Transport(message) => CliFailure::daemon_unavailable(message),
        // The router names its own failures (`agentTagRouteUnavailable: …`,
        // `agentTagInvalid: …`) at the front of the message. A script that has
        // to tell "no such route" from "the daemon broke" reads the code, not
        // the prose, so that name becomes the code.
        RpcError::Remote(ProtocolError { code: _, message })
            if routing_failure_name(&message).is_some() =>
        {
            let name = routing_failure_name(&message).unwrap_or("internal");
            CliFailure::business(name, message, None)
        }
        RpcError::Remote(ProtocolError { code, message }) => match code {
            ErrorCode::BadRequest => CliFailure::business("invalidInput", message, None),
            ErrorCode::Unauthorized => CliFailure::business("unauthenticated", message, None),
            ErrorCode::NotFound => CliFailure::business("targetNotFound", message, None),
            ErrorCode::Conflict => CliFailure::business("conflict", message, None),
            ErrorCode::Unsupported => CliFailure::business("unsupportedCapability", message, None),
            ErrorCode::Forbidden => CliFailure::business("forbidden", message, None),
            ErrorCode::Internal => CliFailure::business("internal", message, None),
            ErrorCode::WebProtocol => CliFailure::protocol(message),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genehub_proto::{SessionStatus, TransportKind};

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn parses_the_complete_read_only_command_surface() {
        assert_eq!(
            parse(&words(&["schema"])).unwrap(),
            Query::Schema { command: None }
        );
        assert_eq!(parse(&words(&["context"])).unwrap(), Query::Context);
        assert_eq!(
            parse(&words(&["capabilities"])).unwrap(),
            Query::Capabilities
        );
        assert_eq!(
            parse(&words(&["workspace", "list"])).unwrap(),
            Query::WorkspaceList
        );
        assert_eq!(
            parse(&words(&["workspace", "show", "w_1"])).unwrap(),
            Query::WorkspaceShow {
                workspace_id: "w_1".into()
            }
        );
        assert_eq!(
            parse(&words(&["workspace", "remove", "w_1", "--terminate"])).unwrap(),
            Query::WorkspaceRemove {
                workspace_id: "w_1".into(),
                terminate: true,
            }
        );
        assert_eq!(
            parse(&words(&["workspace", "terminate", "w_1"])).unwrap(),
            Query::WorkspaceTerminate {
                workspace_id: "w_1".into()
            }
        );
        assert_eq!(
            parse(&words(&["workspace", "resume", "w_1"])).unwrap(),
            Query::WorkspaceResume {
                workspace_id: "w_1".into()
            }
        );
        assert_eq!(
            parse(&words(&["session", "get", "s_1"])).unwrap(),
            Query::SessionGet {
                session_id: "s_1".into(),
            }
        );
        assert_eq!(
            parse(&words(&[
                "session",
                "narrative",
                "s_1",
                "--through-round",
                "r_2",
                "--cursor",
                "before:20",
                "--limit",
                "10",
            ]))
            .unwrap(),
            Query::SessionNarrative {
                session_id: "s_1".into(),
                through_round_id: Some("r_2".into()),
                item_id: None,
                cursor: Some("before:20".into()),
                limit: Some(10),
            }
        );
        assert_eq!(
            parse(&words(&[
                "session", "trunk", "s_1", "--round", "r_2", "--index", "3"
            ]))
            .unwrap(),
            Query::SessionTrunk {
                session_id: "s_1".into(),
                round_id: "r_2".into(),
                index: 3,
            }
        );
        assert_eq!(
            parse(&words(&[
                "session",
                "context",
                "s_1",
                "--budget-tokens",
                "12000"
            ]))
            .unwrap(),
            Query::SessionContext {
                session_id: "s_1".into(),
                through_round_id: None,
                token_budget: Some(12_000),
            }
        );
    }

    #[test]
    fn session_list_has_an_optional_workspace_and_repeatable_labels() {
        assert_eq!(
            parse(&words(&["session", "list"])).unwrap(),
            Query::SessionList {
                workspace_id: None,
                labels: Vec::new(),
                source_kind: None,
                include_archived: false,
                lean: false,
                active: false,
                limit: Some(50),
                cursor: None,
            }
        );
        assert_eq!(
            parse(&words(&[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--label",
                "4090",
                "--label",
                "pm",
                "--source-kind",
                "system",
                "--include-archived"
            ]))
            .unwrap(),
            Query::SessionList {
                workspace_id: Some("w_1".into()),
                labels: vec!["4090".into(), "pm".into()],
                source_kind: Some("system".into()),
                include_archived: true,
                lean: false,
                active: false,
                limit: None,
                cursor: None,
            }
        );
        let duplicate = parse(&words(&[
            "session",
            "list",
            "--workspace",
            "w_1",
            "--workspace",
            "w_2",
        ]))
        .unwrap_err();
        assert_eq!(duplicate.code, "invalidArgs");
        assert!(duplicate.message.contains("only once"));
    }

    #[test]
    fn session_list_since_reads_changes_across_projects() {
        assert_eq!(
            parse(&words(&[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--workspace",
                "w_2",
                "--since",
                "start",
                "--lean"
            ]))
            .unwrap(),
            Query::SessionChanges {
                workspace_ids: vec!["w_1".into(), "w_2".into()],
                since: None,
                include_archived: false,
                lean: true,
            }
        );
        assert_eq!(
            parse(&words(&[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--since",
                "abc"
            ]))
            .unwrap(),
            Query::SessionChanges {
                workspace_ids: vec!["w_1".into()],
                since: Some("abc".into()),
                include_archived: false,
                lean: false,
            }
        );
        for wrong in [
            &["session", "list", "--since", "start"][..],
            &[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--since",
                "start",
                "--limit",
                "5",
            ],
            &[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--since",
                "start",
                "--active",
            ],
            &[
                "session",
                "list",
                "--workspace",
                "w_1",
                "--workspace",
                "w_1",
                "--since",
                "start",
            ],
        ] {
            assert_eq!(
                parse(&words(wrong)).unwrap_err().code,
                "invalidArgs",
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn a_device_selector_is_rejected_instead_of_silently_becoming_a_target() {
        let error = parse(&words(&["session", "list", "--device", "node-a"])).unwrap_err();
        assert_eq!(error.code, "invalidArgs");
        assert!(error.message.contains("--device"));
    }

    #[test]
    fn bounded_history_flags_are_strict_and_unambiguous() {
        for args in [
            words(&[
                "session",
                "narrative",
                "s_1",
                "--item",
                "i_1",
                "--cursor",
                "before:2",
            ]),
            words(&["session", "trunks", "s_1"]),
            words(&["session", "trunk", "s_1", "--round", "r_1", "--index", "-1"]),
            words(&["session", "context", "s_1", "--unknown", "x"]),
        ] {
            assert_eq!(parse(&args).unwrap_err().code, "invalidArgs");
        }
    }

    #[test]
    fn blob_references_are_opaque_url_safe_round_trips() {
        let reference = BlobRef {
            id: "0123456789abcdef01234567".into(),
            bytes: 42,
            at: "3:100:42".into(),
        };
        let encoded = encode_blob_ref(&reference);
        assert!(!encoded.contains(['+', '/', '=']));
        assert_eq!(decode_blob_ref(&encoded).unwrap(), reference);
        assert_eq!(decode_blob_ref("not-json").unwrap_err().code, "invalidArgs");
    }

    #[test]
    fn missing_and_extra_arguments_have_the_same_stable_error_code() {
        for args in [
            words(&["workspace", "show"]),
            words(&["workspace", "list", "extra"]),
            words(&["workspace", "terminate"]),
            words(&["workspace", "remove", "w_1", "--force"]),
            words(&["session", "get"]),
            words(&["context", "extra"]),
            words(&["schema", "not.real"]),
        ] {
            assert_eq!(parse(&args).unwrap_err().code, "invalidArgs");
        }
    }

    fn hello() -> HelloResult {
        HelloResult {
            data_channel_url: None,
            daemon_version: "1.2.3".into(),
            daemon_instance_id: "test-daemon-instance".into(),
            web_protocol: genehub_proto::DATA_PLANE_VERSION,
            machine_id: "m_local".into(),
            fingerprint: "AA-BB".into(),
            transport: TransportKind::Loopback,
            machine_name: "desk".into(),
            rtc_supported: false,
            features: None,
            isolation: None,
        }
    }

    #[test]
    fn context_never_invents_a_workspace_and_says_which_machine_answered() {
        let data = context_data(&hello(), None);
        assert_eq!(data["source"], "localDaemon");
        assert_eq!(data["target"]["resolvedFrom"], "loopback");
        assert_eq!(data["defaultWorkspaceId"], Value::Null);
        assert_eq!(data["workspaceSelection"], "explicitOnly");
        assert_eq!(data["daemon"]["machineId"], "m_local");

        // A mutually authenticated Hello withholds the machine's public
        // identity, so the named machine is the only honest answer for what
        // this resolved to. Reporting the empty string it came back with would
        // read as "nowhere".
        let routed = context_data(&hello(), Some("m_far"));
        assert_eq!(routed["source"], "remoteDaemon");
        assert_eq!(routed["target"]["machineId"], "m_far");
        assert_eq!(routed["target"]["resolvedFrom"], "--machine");
        assert_eq!(routed["target"]["credential"], "pairedDeviceSecret");
    }

    #[test]
    fn every_routable_command_has_a_schema() {
        for name in target::ROUTABLE {
            assert!(
                COMMAND_NAMES.contains(&name),
                "{name} is routable but has no schema"
            );
        }
        for name in COMMAND_NAMES {
            command_schema(name);
        }
    }

    #[test]
    fn schema_and_capabilities_are_complete_without_a_daemon() {
        let schema = schema_data(None);
        assert_eq!(
            schema["commands"].as_array().unwrap().len(),
            COMMAND_NAMES.len()
        );
        assert_eq!(
            schema["commands"][0]["outputSchema"]["properties"]["schema"]["const"],
            CLI_SCHEMA
        );

        let capabilities = capabilities_data();
        assert_eq!(capabilities["source"], "staticCliContract");
        assert_eq!(capabilities["remoteExec"], true);
        assert_eq!(capabilities["remote"]["transports"][0], "rendezvous");
        assert_eq!(capabilities["deviceSelector"], false);
        assert_eq!(capabilities["workspaceSelector"]["implicitDefault"], false);
    }

    #[tokio::test]
    async fn static_introspection_executes_without_opening_an_rpc_connection() {
        let here = Selection::default();
        let (schema_kind, schema) = execute(
            Query::Schema {
                command: Some("session.list".into()),
            },
            &here,
        )
        .await
        .unwrap();
        assert_eq!(schema_kind, "schema");
        assert_eq!(schema["command"]["name"], "session.list");

        let (capability_kind, capabilities) = execute(Query::Capabilities, &here).await.unwrap();
        assert_eq!(capability_kind, "capabilities");
        assert_eq!(capabilities["remoteExec"], true);
    }

    #[test]
    fn an_exact_workspace_miss_names_the_resource_without_guessing() {
        let error = CliFailure::target_not_found("workspace", "w_missing");
        assert_eq!(error.code, "targetNotFound");
        assert_eq!(error.details.unwrap()["workspaceId"], "w_missing");
    }

    #[test]
    fn reply_extractors_accept_only_the_expected_variant() {
        assert!(workspaces(Reply::Workspaces(Vec::new())).is_ok());
        let mismatch = workspaces(Reply::Sessions(Vec::new())).unwrap_err();
        assert_eq!(mismatch.code, "protocolIncompatible");
        assert!(mismatch.message.contains("returned sessions"));

        let summary = SessionSummary {
            coordination: None,
            cwd: None,
            interaction_summary: None,
            input_summary: None,
            message_preview: None,
            draft_count: None,
            latest_reply: None,
            id: "s_1".into(),
            workspace_id: "w_1".into(),
            agent_id: "genet".into(),
            pending_agent_target: None,
            routing_tags: Vec::new(),
            media_tags: Vec::new(),
            title: None,
            labels: Vec::new(),
            description: None,
            status: SessionStatus::Idle,
            model_id: None,
            mode_id: None,
            effort_id: None,
            fast: None,
            runtime_values: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            archived: false,
            unsupported: None,
            lineage: None,
            imported: None,
            last_activity_at_ms: None,
            history_only: None,
        };
        assert_eq!(
            sessions(Reply::Sessions(vec![summary.clone()])).unwrap(),
            vec![summary]
        );
        assert!(sessions(Reply::Ack).is_err());
    }

    #[test]
    fn daemon_error_codes_are_mapped_without_parsing_the_message() {
        let forbidden = rpc_error(RpcError::Remote(ProtocolError {
            code: ErrorCode::Forbidden,
            message: "translated wording may change".into(),
        }));
        assert_eq!(forbidden.code, "forbidden");

        let version = rpc_error(RpcError::Remote(ProtocolError {
            code: ErrorCode::WebProtocol,
            message: "wrong version".into(),
        }));
        assert_eq!(version.code, "protocolIncompatible");
        assert_eq!(version.exit, crate::cli_front::EXIT_UNREACHABLE);

        let handshake = connect_error(ConnectError::Rejected(ProtocolError {
            code: ErrorCode::WebProtocol,
            message: "wrong version during Hello".into(),
        }));
        assert_eq!(handshake.code, "protocolIncompatible");
        assert!(!handshake.retryable);
    }
    #[test]
    fn schema_accepts_both_dotted_and_command_path_names() {
        assert_eq!(
            parse(&words(&["schema", "workspace.list"])).unwrap(),
            Query::Schema {
                command: Some("workspace.list".into())
            }
        );
        assert_eq!(
            parse(&words(&["schema", "workspace", "list"])).unwrap(),
            Query::Schema {
                command: Some("workspace.list".into())
            }
        );
        assert!(parse(&words(&["schema", "workflow.definition"])).is_err());
    }
}
