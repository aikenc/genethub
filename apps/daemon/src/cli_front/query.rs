//! Agent-friendly queries and explicit catalogue/directory configuration.
//!
//! Every dynamic answer comes from the selected daemon RPC. The commands in
//! this module are deterministic reads; target selection and remote transport
//! stay centralized in `target` and `connect_selected`.

use genehub_proto::{
    BlobRef, ErrorCode, HelloResult, ProtocolError, RoundTrunk, SessionChangesQuery,
    SessionPageRequest, SessionPagesQuery, WorkspaceInfo,
};
use serde_json::{json, Value};

use super::generic::{command_metadata, command_names, command_synopsis, CommandMetadata};
use super::output::{self, CliFailure, CLI_SCHEMA};
use super::rpc::{ConnectError, Refusal, Rpc, RpcError};
use super::target::{Routing, Selection};

pub(super) fn unknown_arguments() -> CliFailure {
    CliFailure::invalid_args("use genet schema to find the command and accepted arguments")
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
    if let Some(command) = command_schema(&name) {
        return Some(output::succeed("help", json!({"command": command})));
    }
    let prefix = format!("{name}.");
    let commands: Vec<_> = command_names()
        .iter()
        .filter(|command| command.starts_with(&prefix))
        .map(|command| {
            let synopsis = command_synopsis(command);
            json!({"name": command, "synopsis": synopsis})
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

fn schema(args: &[String]) -> Result<Value, CliFailure> {
    let command = match args {
        [] => {
            return Ok(json!({
                "commands": command_names().iter().map(|name| command_schema(name).expect("cataloged command")).collect::<Vec<_>>()
            }))
        }
        [one] => one.clone(),
        [group, verb] => format!("{group}.{verb}"),
        _ => return Err(CliFailure::invalid_args("usage: genet schema [command]")),
    };
    command_schema(&command)
        .map(|schema| json!({"command": schema}))
        .ok_or_else(|| {
            CliFailure::invalid_args(format!(
                "unknown schema command '{command}'; use `genet schema` to list commands"
            ))
        })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct SessionListArguments {
    workspace_ids: Vec<String>,
    since: Option<String>,
    labels: Vec<String>,
    source_kind: Option<String>,
    include_archived: bool,
    lean: bool,
    active: bool,
    limit: Option<u32>,
    cursor: Option<String>,
}

fn validate_session_list(
    mut args: SessionListArguments,
) -> Result<SessionListArguments, CliFailure> {
    if std::collections::HashSet::<_>::from_iter(&args.workspace_ids).len()
        != args.workspace_ids.len()
    {
        return Err(CliFailure::invalid_args(
            "--workspace may name each project only once",
        ));
    }
    if args.limit.is_some_and(|limit| !(1..=100).contains(&limit)) {
        return Err(CliFailure::invalid_args("--limit takes 1..100"));
    }
    if args
        .cursor
        .iter()
        .chain(&args.since)
        .any(|cursor| cursor.len() > 4096)
    {
        return Err(CliFailure::invalid_args(
            "use an unchanged cursor returned by this machine",
        ));
    }
    for label in &mut args.labels {
        *label = label.trim().into();
    }
    let filtered = !args.labels.is_empty() || args.source_kind.is_some();
    if args.since.is_some() {
        if !(1..=100).contains(&args.workspace_ids.len()) {
            return Err(CliFailure::invalid_args(
                "--since needs 1..100 --workspace projects",
            ));
        }
        if args.active || args.limit.is_some() || args.cursor.is_some() || filtered {
            return Err(CliFailure::invalid_args(
                "--since combines only with --workspace, --include-archived and --lean",
            ));
        }
        return Ok(args);
    }
    if args.workspace_ids.len() > 1 {
        return Err(CliFailure::invalid_args(
            "--workspace may be supplied only once without --since",
        ));
    }
    if args.limit.is_none() && (args.cursor.is_some() || !(args.active || args.lean || filtered)) {
        args.limit = Some(50);
    }
    if args.limit.is_some() && filtered {
        return Err(CliFailure::invalid_args("--label/--source-kind filter current work only: use session list --active --include-archived [--workspace <id>] with those filters, without --limit/--cursor. For history, read --limit pages and filter each returned page locally; continue nextCursor until complete:true before claiming no match."));
    }
    Ok(args)
}

#[derive(Clone, Copy)]
pub(super) enum Discovery {
    Schema,
    Capabilities,
    Context,
}

pub(super) async fn discover(
    command: Discovery,
    args: &[String],
    selection: &Selection,
) -> Result<Value, CliFailure> {
    match command {
        Discovery::Schema => schema(args),
        Discovery::Capabilities if args.is_empty() => Ok(capabilities_data()),
        Discovery::Context if args.is_empty() => {
            let rpc = connect_selected(selection).await?;
            let authority = rpc.read_object("caller.authority", None).await?;
            Ok(context_data(
                rpc.hello(),
                selection.machine.as_deref(),
                authority,
            ))
        }
        _ => Err(unknown_arguments()),
    }
}

pub(super) async fn session_list(
    scope: &str,
    args: SessionListArguments,
    selection: &Selection,
) -> Result<Value, CliFailure> {
    use crate::dataplane::{client::read_pages, sync::FOREIGN_CURSOR};
    use crate::session::store::ACTIVITY_PAGE_CHANGED;

    let SessionListArguments {
        mut workspace_ids,
        since,
        labels,
        source_kind,
        include_archived,
        lean,
        active,
        limit,
        cursor,
    } = validate_session_list(args)?;
    if since.is_none() && !active && limit.is_none() {
        return Err(CliFailure::business(
            "unboundedQueryDisabled",
            "旧完整列表写法已禁用。查状态：session get <id>，读取 data.summary（--summary 仅为兼容别名）；查当前工作：session list --active --include-archived，可加 --workspace/--label/--source-kind；查历史：session list --limit 50，可加 --workspace，按 nextCursor 续页至 complete:true。--lean 是兼容字段选项，不能代替查询范围。修改原脚本，保留任务、会话 ID 和回执；读取失败表示未知，不要原样重试或重新派单。",
            None,
        ));
    }
    let rpc = connect_selected(selection).await?;
    if let Some(raw) = since {
        let query = SessionChangesQuery {
            workspace_ids,
            since: (raw != "start").then_some(raw),
            include_archived,
            lean,
            limit: 200,
        };
        let changes: genehub_proto::SessionChangesResult =
            rpc.read_data("session.changes", Some(json!(query))).await?;
        let mut data = json!(changes);
        data["workspaceIds"] = json!(query.workspace_ids);
        data["machineId"] = json!(rpc.hello().machine_id);
        return Ok(data);
    }
    let workspace_id = workspace_ids.pop();
    let (rows, next_cursor) = read_pages(
        cursor,
        limit.is_none(),
        |cursor| async {
            let query = SessionPagesQuery {
                requests: vec![SessionPageRequest {
                    workspace_id: workspace_id.clone(),
                    cursor,
                    limit: limit.unwrap_or(100),
                    active_only: active.then_some(true),
                    if_none_match: None,
                }],
                include_archived,
            };
            let [page]: [genehub_proto::SessionPageResult; 1] =
                rpc.read_data(scope, Some(json!(query))).await?;
            if let Some(message) = page.error {
                return Err(if message == FOREIGN_CURSOR {
                    CliFailure::invalid_args(message)
                } else {
                    CliFailure::business("sessionPageFailed", message, None)
                });
            }
            if page.workspace_id != workspace_id {
                return Err(CliFailure::business(
                    "invalidReply",
                    "session page has wrong scope",
                    None,
                ));
            }
            Ok((page.rows, page.next_cursor))
        },
        |error| error.code == "sessionPageFailed" && error.message == ACTIVITY_PAGE_CHANGED,
        || CliFailure::business("invalidReply", "session cursor did not advance", None),
    )
    .await?;
    let sessions: Vec<_> = rows
        .into_iter()
        .map(|row| row.summary)
        .filter(|session| {
            labels.iter().all(|label| session.labels.contains(label))
                && source_kind.as_deref().is_none_or(|kind| {
                    crate::session::store::derived_source_kind_for(&session.labels) == kind
                })
        })
        .collect();
    Ok(
        json!({"workspaceId": workspace_id, "sessions": sessions, "complete": next_cursor.is_none(), "nextCursor": next_cursor, "machineId": rpc.hello().machine_id}),
    )
}

/// The workspace catalogue, shared with the conversation surface so both
/// resolve `--workspace` and `--cwd` against exactly the same list.
pub async fn list_workspaces(rpc: &Rpc) -> Result<Vec<WorkspaceInfo>, CliFailure> {
    rpc.read_data("workspace-list", None)
        .await
        .map_err(CliFailure::from)
}

pub(super) async fn require_workspace(rpc: &Rpc, id: &str) -> Result<WorkspaceInfo, CliFailure> {
    list_workspaces(rpc)
        .await?
        .into_iter()
        .find(|workspace| workspace.id == id)
        .ok_or_else(|| CliFailure::target_not_found("workspace", id))
}

pub(super) fn decode_blob_ref(encoded: &str) -> Result<BlobRef, CliFailure> {
    crate::dataplane::sync::decode_cursor(encoded)
        .map_err(|_| CliFailure::invalid_args("--ref is not a valid genet blob reference"))
}

pub(super) fn encoded_blob_refs(trunk: &RoundTrunk) -> Vec<Value> {
    trunk
        .batches
        .iter()
        .flat_map(|batch| batch.blobs.iter())
        .filter_map(|blob| {
            blob.blob.as_ref().map(|reference| {
                json!({
                    "itemId": blob.item_id,
                    "kind": blob.kind,
                    "ref": crate::dataplane::sync::encode_cursor(reference),
                })
            })
        })
        .collect()
}

pub fn connect_error(error: ConnectError) -> CliFailure {
    connection_failure(None, error)
}

/// The same failures, said in the vocabulary of another machine.
///
/// The distinction that earns its place here is `retryable`. A machine that is
/// merely asleep and a credential that was revoked both look like "cannot
/// connect", but an agent should wait out the first and stop on the second,
/// and it can only do that if the two arrive under different codes.
pub fn remote_connect_error(machine_id: &str, error: ConnectError) -> CliFailure {
    connection_failure(Some(machine_id), error)
}

fn connection_failure(machine: Option<&str>, error: ConnectError) -> CliFailure {
    let machine_id = machine.unwrap_or_default();
    let unavailable = |code, message| CliFailure {
        code,
        message,
        retryable: true,
        details: Some(json!({"machineId": machine_id})),
        exit: super::EXIT_UNREACHABLE,
    };
    let admission = |code, reason, message, retryable| CliFailure {
        code,
        message,
        retryable,
        details: Some(
            json!({"machineId": machine_id, "stage": "remoteAdmission", "reason": reason}),
        ),
        exit: if retryable {
            super::EXIT_UNREACHABLE
        } else {
            super::EXIT_FAILED
        },
    };
    if let (Some(_), Some(message)) = (machine, error.credential_rejection()) {
        return admission(
            "credentialRejected",
            "credentialRejected",
            format!(
                "connection admission or authentication for {machine_id} was rejected ({message}); \
                 this does not prove device revocation. Hub enrollment and target connection \
                 authentication are separate; inspect the route and peer authentication failure \
                 before requesting re-pairing or changing authorization"
            ),
            false,
        );
    }
    match error {
        ConnectError::Rejected(ProtocolError {
            code: ErrorCode::WebProtocol,
            message,
        })
        | ConnectError::Protocol(message) => CliFailure::protocol(message),
        ConnectError::Rejected(error) => CliFailure::from(RpcError::Remote(error)),
        ConnectError::Unavailable(message) | ConnectError::Refused { message, .. }
            if machine.is_none() =>
        {
            CliFailure::daemon_unavailable(format!(
                "could not reach the local daemon: {message}; run `{} daemon start`",
                crate::channel::CLI_BINARY
            ))
        }
        // Nothing was consumed finding out that nobody was home, which is
        // exactly why retrying is safe and why a brief absence should not be
        // reported as breakage.
        ConnectError::Refused {
            reason: Refusal::Offline,
            ..
        } => unavailable(
            "machineOffline",
            format!("{machine_id} is not currently connected to its relay"),
        ),
        ConnectError::Refused {
            reason: Refusal::Revoked,
            message,
        } => admission(
            "credentialRevoked",
            "revoked",
            format!(
                "the authority revoked the route or endpoint for {machine_id} ({message}); \
                 check the revocation with the machine owner. Re-pair only if device access \
                 was revoked and the user authorizes restoring it"
            ),
            false,
        ),
        ConnectError::Refused {
            reason: Refusal::Expired,
            message,
        } => admission(
            "credentialExpired",
            "expired",
            format!(
                "connection admission for {machine_id} expired ({message}); establish a new \
                 connection using the current identity and a fresh ticket. Do not reuse the \
                 expired ticket; expiry alone does not require device re-pairing"
            ),
            true,
        ),
        ConnectError::Refused { message, .. } => unavailable(
            "relayUnavailable",
            format!("the relay in front of {machine_id} refused this call: {message}"),
        ),
        ConnectError::Unavailable(message) => unavailable(
            "relayUnavailable",
            format!("could not reach {machine_id}: {message}"),
        ),
    }
}

/// Connects to whichever machine this invocation named.
///
/// Every command that can be routed goes through here, so there is exactly one
/// place where `--machine` turns into a different socket. A command that
/// forgot to use it would run locally while claiming to run elsewhere, which is
/// the one failure mode nobody would notice.
pub async fn connect_selected(selection: &Selection) -> Result<std::sync::Arc<Rpc>, CliFailure> {
    connect_target(selection, false).await
}

pub(super) async fn connect_target(
    selection: &Selection,
    dedicated: bool,
) -> Result<std::sync::Arc<Rpc>, CliFailure> {
    let Some(machine_id) = selection.machine.as_deref() else {
        return Rpc::connect().await.map_err(connect_error);
    };
    // Direct pairing supplies its own credential. Hosted live readers use
    // a dedicated lease so a shared carrier stays available for other calls.
    match super::machines::lookup(&super::machines::load()?, machine_id) {
        Some(machine) => Rpc::connect_remote(machine)
            .await
            .map_err(|error| remote_connect_error(machine_id, error)),
        None if dedicated => super::hosted::dedicated(machine_id).await,
        None => super::hosted::shared(machine_id).await,
    }
}

fn context_data(hello: &HelloResult, machine: Option<&str>, authority: Value) -> Value {
    // A mutually authenticated Hello withholds the machine's public identity,
    // because proving the shared credential already settled who answered and
    // repeating it would only tell an eavesdropper. So when a machine was
    // named, that name is the honest answer for what this resolved to.
    let (machine_id, machine_name) = machine.map_or(
        (hello.machine_id.as_str(), hello.machine_name.as_str()),
        |id| (id, ""),
    );
    json!({
        "source": if machine.is_some() { "remoteDaemon" } else { "localDaemon" },
        "principal": {"type": authority["principalType"], "sessionId": authority["sessionId"],
            "providerOperations": authority["providerOperations"]},
        "authority": authority,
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
            "reserved": super::target::reserved(),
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
            "supportedBy": command_names().iter().filter(|name| command_metadata(name).is_some_and(|command| command.cwd))
                .collect::<Vec<_>>(),
            "inferred": false,
        },
        "commands": command_names().iter().map(|name| {
            command_summary(name, &command_metadata(name).expect("cataloged command"))
        }).collect::<Vec<_>>(),
    })
}

fn command_summary(name: &str, metadata: &CommandMetadata) -> Value {
    json!({
        "name": name, "requiresDaemon": metadata.requires_daemon,
        "mutation": metadata.mutates(), "routable": metadata.routing == Routing::Routable,
        "streaming": metadata.streams(),
    })
}

fn command_schema(name: &str) -> Option<Value> {
    let metadata = command_metadata(name)?;
    let mut schema = command_summary(name, &metadata);
    schema["synopsis"] = json!(metadata.synopsis);
    schema["inputSchema"] = with_selectors(
        &metadata,
        run_selection_schema(name, metadata.input_schema()),
    );
    schema["outputSchema"] = output_schema(name, &metadata);
    Some(schema)
}

fn output_schema(name: &str, metadata: &CommandMetadata) -> Value {
    match name {
        "sync" | "call" | "stream" => json!({"type": "object"}),
        "session.get" => {
            let mut schema = single_output(name);
            schema["properties"]["data"] =
                object_input(json!({"summary": session_summary_schema()}), &["summary"]);
            schema["properties"]["data"]["description"] = json!(
                    "Current state only, including with legacy --summary. Read data.summary, not data.session.summary; use session narrative/rounds for messages. A failed read is unknown, never idle or absent success.");
            schema
        }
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
        }
        "update.live" | "update.app" | "update.status" => single_output("update.status"),
        "status" | "daemon.status" => json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["running", "version"],
            "properties": {"running": {"type": "boolean"}, "version": {"type": "string"}},
            "$comment": "Native process facts, not a genet.cli/v1 envelope. A successful query may report running:false."
        }),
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
        }
        "file.transfer.cancel" => single_output("transfer.cancel"),
        _ if !metadata.streams() => single_output(metadata.envelope_kind(name)),
        "shell" => command_output(),
        _ => stream_output(),
    }
}

fn command_output() -> Value {
    let mut schema = stream_schema(
        &[
            "shell.started",
            "shell.output",
            "shell.truncated",
            "shell.exit",
        ],
        "shell.exit",
    );
    schema["x-streams"] = json!(["stdout", "stderr"]);
    schema["x-exitCode"] = json!("shell.exit.data.exitCode, not the exit code of this process");
    schema["x-timedOut"] = json!(
        "shell.exit.data.timedOut: the command was ended because it \
                               reached --timeout rather than because it finished. Its exit \
                               code is the one for being killed, which on its own would not \
                               tell you that retrying with more time is the sensible thing."
    );
    schema["x-truncated"] = json!(
        "shell.truncated, if present, means the output did not fit in \
                                --max-output: the records before it are the beginning and the \
                                ones after it are the end, and droppedBytes is what was in \
                                between. The kept end arrives after this record rather than \
                                in its place in the stream."
    );
    schema
}

fn stream_schema(types: &[&str], terminal: &str) -> Value {
    let types = types.iter().copied().chain(["error"]).collect::<Vec<_>>();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$comment": "JSON Lines: one envelope per line, in order",
        "type": "object",
        "required": ["schema", "type"],
        "properties": {"schema": {"const": CLI_SCHEMA}, "type": {"enum": types}},
        "x-terminalTypes": [terminal, "error"],
    })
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
    let mut schema = stream_schema(
        &[
            "session.created",
            "session.attached",
            "session.desync",
            "session.event",
            "session.result",
        ],
        "session.result",
    );
    schema["x-resultStatuses"] = json!([
        "completed",
        "failed",
        "canceled",
        "waiting",
        "detached",
        "timedOut",
        "disconnected",
        "running",
        "accepted",
    ]);
    schema
}

fn nullable_string() -> Value {
    json!({"type": ["string", "null"], "minLength": 1})
}

/// Adds the global selectors to a command's input schema, but only where they
/// mean something. A command that would reject `--machine` at runtime must not
/// advertise it here, or the map an agent reads once will send it down a path
/// that always fails.
fn with_selectors(command: &CommandMetadata, mut input: Value) -> Value {
    let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut) else {
        return input;
    };
    for (available, name, description) in [
        (
            command.routing == Routing::Routable,
            "machine",
            "--machine; exact id of a paired machine, never a name or a prefix",
        ),
        (
            command.cwd,
            "cwd",
            "--cwd; working directory on the target machine, absolute when --machine is used",
        ),
    ] {
        if available {
            let mut selector = nullable_string();
            selector["description"] = json!(description);
            properties.insert(name.into(), selector);
        }
    }
    input
}

pub(super) fn object_input(properties: Value, required: &[&str]) -> Value {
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

/// The routing failures the router names at the front of its message.
fn routing_failure_name(message: &str) -> Option<&'static str> {
    let (name, _) = message.split_once(": ")?;
    match name {
        "agentTagRouteUnavailable" => Some("agentTagRouteUnavailable"),
        "agentTagInvalid" => Some("agentTagInvalid"),
        _ => None,
    }
}

impl From<RpcError> for CliFailure {
    fn from(error: RpcError) -> Self {
        match error {
            RpcError::Transport(message) => CliFailure::daemon_unavailable(message),
            RpcError::Protocol(message) => CliFailure::protocol(message),
            // The router names its own failures (`agentTagRouteUnavailable: …`,
            // `agentTagInvalid: …`) at the front of the message. A script that has
            // to tell "no such route" from "the daemon broke" reads the code, not
            // the prose, so that name becomes the code.
            RpcError::Remote(ProtocolError { code, message }) => {
                let name = match routing_failure_name(&message) {
                    Some(name) => name,
                    None => match code {
                        ErrorCode::BadRequest => "invalidInput",
                        ErrorCode::Unauthorized => "unauthenticated",
                        ErrorCode::NotFound => "targetNotFound",
                        ErrorCode::Conflict => "conflict",
                        ErrorCode::Unsupported => "unsupportedCapability",
                        ErrorCode::Forbidden => "forbidden",
                        ErrorCode::Internal => "internal",
                        ErrorCode::WebProtocol => return CliFailure::protocol(message),
                    },
                };
                CliFailure::business(name, message, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_front::target;
    use genehub_proto::TransportKind;

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    fn parse_session_list(words: &[String]) -> Result<SessionListArguments, CliFailure> {
        let command = command_metadata("session.list").unwrap();
        assert_eq!(command.alias_target(), Some("session.page"));
        let args = serde_json::from_value(command.parse_alias("session.list", words)?).unwrap();
        validate_session_list(args)
    }

    #[test]
    fn parses_the_complete_read_only_command_surface() {
        assert!(schema(&[]).unwrap()["commands"].is_array());
        for command in ["context", "capabilities"] {
            assert_eq!(
                target::canonical(&words(&[command])).as_deref(),
                Some(command)
            );
            assert!(command_metadata(command).is_some());
        }
        let workspace_list = super::super::generic::command_metadata("workspace.list").unwrap();
        assert_eq!(workspace_list.alias_target(), Some("workspace-list"));
        assert_eq!(
            workspace_list.parse_alias("workspace.list", &[]).unwrap(),
            json!({})
        );
        let workspace_show = command_metadata("workspace.show").unwrap();
        assert_eq!(workspace_show.alias_target(), Some("workspace-list"));
        for id in ["w_1", "--exact-id"] {
            assert_eq!(
                workspace_show
                    .parse_alias("workspace.show", &words(&[id]))
                    .unwrap(),
                json!({"workspaceId": id})
            );
        }
        for (argv, action, args) in [
            (
                &["workspace", "remove", "w_1", "--terminate"][..],
                "workspace.lifecycle",
                json!({"workspaceId":"w_1","operation":"remove", "stop":true}),
            ),
            (
                &["workspace", "terminate", "w_1"],
                "workspace.lifecycle",
                json!({"workspaceId":"w_1","operation":"terminate"}),
            ),
            (
                &["workspace", "resume", "w_1"],
                "workspace.lifecycle",
                json!({"workspaceId":"w_1","operation":"resume"}),
            ),
        ] {
            let words = words(argv);
            let alias =
                super::super::generic::command_metadata(&target::canonical(&words).unwrap())
                    .unwrap();
            let mapped = alias
                .parse_alias(&target::canonical(&words).unwrap(), &words[2..])
                .unwrap();
            assert_eq!(alias.alias_target(), Some(action));
            assert_eq!(mapped, args);
        }
        for (argv, view, query) in [
            (
                &["session", "get", "s_1"][..],
                "session.summary",
                json!({"sessionId": "s_1"}),
            ),
            (
                &["session", "get", "s_1", "--summary"][..],
                "session.summary",
                json!({"sessionId": "s_1"}),
            ),
            (
                &[
                    "session",
                    "narrative",
                    "s_1",
                    "--through-round",
                    "r_2",
                    "--cursor",
                    "before:20",
                    "--limit",
                    "10",
                ],
                "session.history",
                json!({"sessionId": "s_1", "layer": "narrative", "throughRoundId": "r_2", "cursor": "before:20", "limit": 10}),
            ),
            (
                &["session", "trunk", "s_1", "--round", "r_2", "--index", "3"],
                "round.trunk.read",
                json!({"sessionId": "s_1", "roundId": "r_2", "trunkIndex": 3}),
            ),
            (
                &["session", "context", "s_1", "--budget-tokens", "12000"],
                "session.history",
                json!({"sessionId": "s_1", "layer": "context", "tokenBudget": 12_000}),
            ),
        ] {
            let words = words(argv);
            let alias =
                super::super::generic::command_metadata(&target::canonical(&words).unwrap())
                    .unwrap();
            let mapped = alias
                .parse_alias(&target::canonical(&words).unwrap(), &words[2..])
                .unwrap();
            assert_eq!(alias.alias_target(), Some(view));
            assert_eq!(mapped, query);
        }
    }

    #[test]
    fn session_list_has_an_optional_workspace_and_repeatable_labels() {
        assert_eq!(
            parse_session_list(&[]).unwrap(),
            SessionListArguments {
                labels: Vec::new(),
                source_kind: None,
                include_archived: false,
                active: false,
                limit: Some(50),
                cursor: None,
                ..Default::default()
            }
        );
        assert_eq!(
            parse_session_list(&words(&[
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
            SessionListArguments {
                workspace_ids: vec!["w_1".into()],
                labels: vec!["4090".into(), "pm".into()],
                source_kind: Some("system".into()),
                include_archived: true,
                active: false,
                limit: None,
                cursor: None,
                ..Default::default()
            }
        );
        let duplicate =
            parse_session_list(&words(&["--workspace", "w_1", "--workspace", "w_2"])).unwrap_err();
        assert_eq!(duplicate.code, "invalidArgs");
        assert!(duplicate.message.contains("only once"));
    }

    #[test]
    fn session_list_since_reads_changes_across_projects() {
        assert_eq!(
            parse_session_list(&words(&[
                "--workspace",
                "w_1",
                "--workspace",
                "w_2",
                "--since",
                "start",
                "--lean"
            ]))
            .unwrap(),
            SessionListArguments {
                workspace_ids: vec!["w_1".into(), "w_2".into()],
                since: Some("start".into()),
                include_archived: false,
                lean: true,
                ..Default::default()
            }
        );
        assert_eq!(
            parse_session_list(&words(&["--workspace", "w_1", "--since", "abc"])).unwrap(),
            SessionListArguments {
                workspace_ids: vec!["w_1".into()],
                since: Some("abc".into()),
                include_archived: false,
                lean: false,
                ..Default::default()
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
                parse_session_list(&words(wrong)[2..]).unwrap_err().code,
                "invalidArgs",
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn a_device_selector_is_rejected_instead_of_silently_becoming_a_target() {
        let error = parse_session_list(&words(&["--device", "node-a"])).unwrap_err();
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
            let name = target::canonical(&args).unwrap();
            let command = command_metadata(&name).unwrap();
            assert_eq!(
                command.parse_alias(&name, &args[2..]).unwrap_err().code,
                "invalidArgs"
            );
        }
    }

    #[test]
    fn blob_references_are_opaque_url_safe_round_trips() {
        let reference = BlobRef {
            id: "0123456789abcdef01234567".into(),
            bytes: 42,
            at: "3:100:42".into(),
        };
        let encoded = crate::dataplane::sync::encode_cursor(&reference);
        assert_eq!(
            encoded,
            "eyJpZCI6IjAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2NyIsImJ5dGVzIjo0MiwiYXQiOiIzOjEwMDo0MiJ9"
        );
        assert!(!encoded.contains(['+', '/', '=']));
        assert_eq!(decode_blob_ref(&encoded).unwrap(), reference);
        assert_eq!(decode_blob_ref("not-json").unwrap_err().code, "invalidArgs");
    }

    #[tokio::test]
    async fn missing_and_extra_arguments_have_the_same_stable_error_code() {
        let command = command_metadata("workspace.show").unwrap();
        for words in [&[][..], &words(&["w_1", "extra"])[..]] {
            let failure = command.parse_alias("workspace.show", words).unwrap_err();
            assert_eq!(failure.code, "invalidArgs");
            assert_eq!(
                failure.message,
                "use genet schema to find the command and accepted arguments"
            );
        }
        for args in [
            words(&["workspace", "list", "extra"]),
            words(&["workspace", "terminate"]),
            words(&["workspace", "remove", "w_1", "--force"]),
            words(&["session", "get"]),
        ] {
            let name = target::canonical(&args).unwrap();
            let command = command_metadata(&name).unwrap();
            assert_eq!(
                command.parse_alias(&name, &args[2..]).unwrap_err().code,
                "invalidArgs"
            );
        }
        for (command, args) in [
            (Discovery::Context, words(&["extra"])),
            (Discovery::Schema, words(&["not.real"])),
        ] {
            let error = discover(command, &args, &Selection::default())
                .await
                .unwrap_err();
            assert_eq!(error.code, "invalidArgs");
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
        let authority = json!({"principalType":"sessionController","sessionId":"s-origin","providerOperations":true});
        let data = context_data(&hello(), None, authority.clone());
        assert_eq!(data["authority"], authority);
        assert_eq!(
            data["principal"],
            json!({
                "type":"sessionController","sessionId":"s-origin","providerOperations":true
            })
        );
        assert_eq!(data["source"], "localDaemon");
        assert_eq!(data["target"]["resolvedFrom"], "loopback");
        assert_eq!(data["defaultWorkspaceId"], Value::Null);
        assert_eq!(data["workspaceSelection"], "explicitOnly");
        assert_eq!(data["daemon"]["machineId"], "m_local");

        // A mutually authenticated Hello withholds the machine's public
        // identity, so the named machine is the only honest answer for what
        // this resolved to. Reporting the empty string it came back with would
        // read as "nowhere".
        let routed = context_data(&hello(), Some("m_far"), authority);
        assert_eq!(routed["source"], "remoteDaemon");
        assert_eq!(routed["target"]["machineId"], "m_far");
        assert_eq!(routed["target"]["resolvedFrom"], "--machine");
        assert_eq!(routed["target"]["credential"], "pairedDeviceSecret");
    }

    fn schema_extends(reference: &Value, actual: &Value) -> bool {
        match (reference, actual) {
            (Value::Object(reference), Value::Object(actual)) => {
                reference.iter().all(|(key, value)| {
                    actual
                        .get(key)
                        .is_some_and(|candidate| schema_extends(value, candidate))
                })
            }
            (Value::Array(reference), Value::Array(actual)) => reference.iter().all(|value| {
                actual
                    .iter()
                    .any(|candidate| schema_extends(value, candidate))
            }),
            _ => reference == actual,
        }
    }

    #[test]
    fn published_cli_schemas_preserve_baseline() {
        let reference: Value = serde_json::from_str(include_str!(
            "../../../../docs/proposals/cli-schema-baseline.json"
        ))
        .expect("published CLI schema baseline");
        assert_eq!(
            reference["source"],
            "d3ac1303be4f1e5102ded8302047173769197d2d"
        );
        let commands = reference["commands"].as_array().expect("baseline commands");
        assert_eq!(commands.len(), 86);
        let mut missing = Vec::new();
        for command in commands {
            let name = command["name"].as_str().expect("baseline command name");
            if !command_names().contains(&name) {
                missing.push(name.to_owned());
                continue;
            }
            let actual = command_schema(name).expect("cataloged command");
            for kind in ["inputSchema", "outputSchema"] {
                if let Some(schema) = command.get(kind) {
                    for (key, value) in schema.as_object().expect("object schema") {
                        if key == "properties" {
                            for (field, rule) in value.as_object().expect("schema properties") {
                                if !actual[kind][key]
                                    .get(field)
                                    .is_some_and(|current| schema_extends(rule, current))
                                {
                                    missing.push(format!("{name}.{kind}.{field}"));
                                }
                            }
                        } else if !actual[kind]
                            .get(key)
                            .is_some_and(|current| schema_extends(value, current))
                        {
                            missing.push(format!("{name}.{kind}.{key}"));
                        }
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "published schema regressed: {}",
            missing.join(", ")
        );
    }

    #[test]
    fn every_routable_command_has_a_schema() {
        assert_eq!(
            command_names()
                .iter()
                .filter(|name| command_metadata(name)
                    .is_some_and(|entry| entry.routing == Routing::Routable))
                .count(),
            61
        );
        for &name in command_names() {
            assert!(command_schema(name).is_some(), "missing schema for {name}");
        }
    }

    #[test]
    fn schema_and_capabilities_are_complete_without_a_daemon() {
        let schema = schema(&[]).unwrap();
        assert_eq!(
            schema["commands"].as_array().unwrap().len(),
            command_names().len()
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
        let schema = discover(Discovery::Schema, &words(&["session.list"]), &here)
            .await
            .unwrap();
        assert_eq!(schema["command"]["name"], "session.list");

        let capabilities = discover(Discovery::Capabilities, &[], &here).await.unwrap();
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
        use super::super::rpc::action_data;
        let wrong = action_data::<WorkspaceInfo>(
            json!({"type": "sessions", "data": []}),
            Some("workspace.open returned the wrong reply"),
        );
        assert_eq!(
            wrong.unwrap_err(),
            RpcError::Protocol("workspace.open returned the wrong reply".into())
        );
        assert!(
            action_data::<Vec<WorkspaceInfo>>(json!({"type": "action", "data": []}), None).is_ok()
        );
        let mismatch = CliFailure::from(
            action_data::<Vec<WorkspaceInfo>>(json!({"type": "sessions", "data": []}), None)
                .unwrap_err(),
        );
        assert_eq!(mismatch.code, "protocolIncompatible");
        assert!(mismatch.message.contains("returned sessions"));
    }

    #[test]
    fn daemon_error_codes_are_mapped_without_parsing_the_message() {
        let forbidden = CliFailure::from(RpcError::Remote(ProtocolError {
            code: ErrorCode::Forbidden,
            message: "translated wording may change".into(),
        }));
        assert_eq!(forbidden.code, "forbidden");

        let version = CliFailure::from(RpcError::Remote(ProtocolError {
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
        let dotted = schema(&words(&["workspace.list"])).unwrap();
        assert_eq!(dotted["command"]["name"], "workspace.list");
        assert_eq!(schema(&words(&["workspace", "list"])).unwrap(), dotted);
        assert!(schema(&words(&["workflow.definition"])).is_err());
    }
}
