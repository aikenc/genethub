//! Agent-friendly queries and explicit catalogue/directory configuration.
//!
//! Every dynamic answer comes from the selected daemon RPC. The commands in
//! this module are deterministic reads; target selection and remote transport
//! stay centralized in `target` and `connect_selected`.

use base64::Engine;
use genehub_proto::{
    BlobRef, ErrorCode, HelloResult, ProtocolError, RoundTrunk, SessionPageRequest,
    SessionPageResult, WorkspaceInfo,
};
use serde_json::{json, Value};

pub(super) use super::generic::command_metadata;
use super::generic::{command_input, command_names};
use super::output::{self, CliFailure, CLI_SCHEMA};
use super::rpc::{ConnectError, Refusal, Rpc, RpcError};
use super::target::{self, Routing, Selection};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Query {
    Schema {
        command: Option<String>,
    },
    Context,
    Capabilities,
    WorkspaceShow {
        workspace_id: String,
    },
    SessionList {
        workspace_id: Option<String>,
        labels: Vec<String>,
        source_kind: Option<String>,
        include_archived: bool,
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
    if command_names().contains(&name.as_str()) {
        return Some(output::succeed(
            "help",
            json!({"command": command_schema(&name)}),
        ));
    }
    let prefix = format!("{name}.");
    let commands: Vec<_> = command_names()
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
    match args {
        [command, rest @ ..] if command == "schema" => parse_schema(rest),
        [command] if command == "context" => Ok(Query::Context),
        [command] if command == "capabilities" => Ok(Query::Capabilities),
        [command, verb, id]
            if command == "workspace" && verb == "show" && !id.trim().is_empty() =>
        {
            Ok(Query::WorkspaceShow {
                workspace_id: id.clone(),
            })
        }
        [command, verb, rest @ ..] if command == "session" && verb == "list" => {
            parse_session_list(rest)
        }
        _ => Err(CliFailure::invalid_args(
            "use genet schema to find the command and accepted arguments",
        )),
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
        if !command_names().contains(&name) {
            return Err(CliFailure::invalid_args(format!(
                "unknown schema command '{name}'; use `genet schema` to list commands"
            )));
        }
    }
    Ok(Query::Schema { command })
}

#[derive(serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct SessionListArguments {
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

fn parse_session_list(words: &[String]) -> Result<Query, CliFailure> {
    let SessionListArguments {
        mut workspace_ids,
        since,
        mut labels,
        source_kind,
        include_archived,
        lean,
        active,
        mut limit,
        cursor,
    } = super::generic::command_arguments("session.list", words)?;
    if std::collections::HashSet::<_>::from_iter(&workspace_ids).len() != workspace_ids.len() {
        return Err(CliFailure::invalid_args(
            "--workspace may name each project only once",
        ));
    }
    if limit.is_some_and(|limit| !(1..=100).contains(&limit)) {
        return Err(CliFailure::invalid_args("--limit takes 1..100"));
    }
    if cursor
        .iter()
        .chain(&since)
        .any(|cursor| cursor.len() > 4096)
    {
        return Err(CliFailure::invalid_args(
            "use an unchanged cursor returned by this machine",
        ));
    }
    for label in &mut labels {
        *label = label.trim().into();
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
        active,
        limit,
        cursor,
    })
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
            let authority = rpc
                .read_object("caller.authority", None)
                .await
                .map_err(rpc_error)?;
            value["principal"] = json!({"type":authority["principalType"],
                "sessionId":authority["sessionId"], "providerOperations":authority["providerOperations"]});
            value["authority"] = authority;
            Ok(("context", value))
        }
        Query::WorkspaceShow { workspace_id } => {
            let rpc = connect_selected(selection).await?;
            let workspace = require_workspace(&rpc, &workspace_id).await?;
            Ok(("workspace.show", json!({"workspace": workspace})))
        }
        Query::SessionChanges {
            workspace_ids,
            since,
            include_archived,
            lean,
        } => {
            let rpc = connect_selected(selection).await?;
            // A cursor this target cannot have issued restarts the scope
            // instead of failing the caller's sync.
            let (since, foreign) = match since {
                None => (None, false),
                Some(raw) => match decode_page_cursor(&raw, rpc.hello()) {
                    Ok(cursor) => (Some(cursor), false),
                    Err(_) => (None, true),
                },
            };
            let changes: genehub_proto::SessionChangesResult = rpc
                .read_data(
                    "session.changes",
                    Some(json!({"workspaceIds": workspace_ids, "since": since,
                    "includeArchived": include_archived, "lean": lean, "limit": 200})),
                )
                .await
                .map_err(rpc_error)?;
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
            let mut request = SessionPageRequest {
                workspace_id: workspace_id.clone(),
                cursor: cursor
                    .as_deref()
                    .map(|raw| decode_page_cursor(raw, rpc.hello()))
                    .transpose()?,
                limit: limit.unwrap_or(100),
                active_only: active.then_some(true),
                if_none_match: None,
            };
            let mut sessions = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut restarts = 0;
            loop {
                let page = read_session_page(&rpc, &request, include_archived).await?;
                if let Some(error) = page.error {
                    if limit.is_none()
                        && error == "activity changed; restart activity pages"
                        && restarts < 2
                    {
                        restarts += 1;
                        sessions.clear();
                        seen.clear();
                        request.cursor = None;
                        continue;
                    }
                    return Err(CliFailure::business("sessionPageFailed", error, None));
                }
                if limit.is_some() {
                    let next = page
                        .next_cursor
                        .map(|cursor| encode_page_cursor(cursor, rpc.hello()));
                    return Ok((
                        "session.list",
                        json!({"workspaceId": workspace_id, "sessions": page.sessions,
                        "nextCursor": next, "complete": next.is_none(), "machineId": rpc.hello().machine_id}),
                    ));
                }
                sessions.extend(page.sessions);
                let Some(next) = page.next_cursor else { break };
                if !seen.insert(next.clone()) {
                    return Err(CliFailure::business(
                        "invalidReply",
                        "session cursor did not advance",
                        None,
                    ));
                }
                request.cursor = Some(next);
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
    }
}

async fn read_session_page(
    rpc: &Rpc,
    request: &SessionPageRequest,
    include_archived: bool,
) -> Result<SessionPageResult, CliFailure> {
    let [page]: [SessionPageResult; 1] = rpc
        .read_data(
            "session.page",
            Some(json!({"requests": [request], "includeArchived": include_archived})),
        )
        .await
        .map_err(rpc_error)?;
    if page.workspace_id != request.workspace_id {
        return Err(CliFailure::business(
            "invalidReply",
            "session page has wrong scope",
            None,
        ));
    }
    Ok(page)
}

pub(super) async fn open_workspace(
    rpc: &Rpc,
    root: &str,
    mismatch: &str,
) -> Result<WorkspaceInfo, CliFailure> {
    let call = genehub_proto::Call::new(
        "workspace.open".into(),
        Some(json!({"root": root})),
        None,
        None,
    );
    let mut reply = rpc.call_envelope(&call).await.map_err(rpc_error)?;
    if reply["type"] != "workspace" {
        return Err(CliFailure::protocol(mismatch));
    }
    serde_json::from_value(reply["data"].take())
        .map_err(|error| CliFailure::protocol(error.to_string()))
}

/// The workspace catalogue, shared with the conversation surface so both
/// resolve `--workspace` and `--cwd` against exactly the same list.
pub async fn list_workspaces(rpc: &Rpc) -> Result<Vec<WorkspaceInfo>, CliFailure> {
    let reply = rpc
        .read_view("workspace-list", None)
        .await
        .map_err(rpc_error)?;
    super::rpc::tagged_data(reply, "workspaces").map_err(rpc_error)
}

pub(super) async fn require_workspace(rpc: &Rpc, id: &str) -> Result<WorkspaceInfo, CliFailure> {
    list_workspaces(rpc)
        .await?
        .into_iter()
        .find(|workspace| workspace.id == id)
        .ok_or_else(|| CliFailure::target_not_found("workspace", id))
}

fn encode_blob_ref(blob: &BlobRef) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(blob).expect("BlobRef is always JSON serializable"))
}

pub(super) fn decode_blob_ref(encoded: &str) -> Result<BlobRef, CliFailure> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| CliFailure::invalid_args("--ref is not a valid genet blob reference"))?;
    serde_json::from_slice(&bytes)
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
pub async fn connect_selected(selection: &Selection) -> Result<std::sync::Arc<Rpc>, CliFailure> {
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
pub async fn connect_selected_dedicated(
    selection: &Selection,
) -> Result<std::sync::Arc<Rpc>, CliFailure> {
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
            "supportedBy": command_names().iter().filter(|name| target::accepts_cwd(name))
                .collect::<Vec<_>>(),
            "inferred": false,
        },
        "commands": command_names().iter().map(|name| {
            let metadata = command_metadata(name).expect("cataloged command");
            json!({
                "name": name, "requiresDaemon": metadata.requires_daemon,
                "mutation": metadata.mutates(), "routable": metadata.routing == Routing::Routable,
                "streaming": metadata.streams(),
            })
        }).collect::<Vec<_>>(),
    })
}

fn schema_data(command: Option<&str>) -> Value {
    match command {
        Some(command) => json!({"command": command_schema(command)}),
        None => json!({
            "commands": command_names().iter().map(|name| command_schema(name)).collect::<Vec<_>>()
        }),
    }
}

fn command_schema(name: &str) -> Value {
    let (synopsis, input) = command_input(name);
    let metadata = command_metadata(name).expect("cataloged command");
    json!({
        "name": name,
        "synopsis": synopsis,
        "requiresDaemon": metadata.requires_daemon,
        "mutation": metadata.mutates(),
        "routable": metadata.routing == Routing::Routable,
        "streaming": metadata.streams(),
        "inputSchema": with_selectors(name, run_selection_schema(name, input)),
        "outputSchema": output_schema(name, metadata.streams()),
    })
}

fn output_schema(name: &str, streaming: bool) -> Value {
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
        }
        "file.transfer.cancel" => single_output("transfer.cancel"),
        _ if !streaming => single_output(name),
        "shell" => command_output(),
        _ => stream_output(),
    }
}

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

fn nullable_string() -> Value {
    json!({"type": ["string", "null"], "minLength": 1})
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

pub(super) fn unexpected_type(expected: &str, name: &str) -> CliFailure {
    CliFailure::protocol(format!("the daemon returned {name}, expected {expected}"))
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
        RpcError::Protocol(message) => CliFailure::protocol(message),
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
    use genehub_proto::TransportKind;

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
        let workspace_list = super::super::generic::command_metadata("workspace.list").unwrap();
        assert_eq!(workspace_list.alias_target(), Some("workspace-list"));
        assert_eq!(
            workspace_list.parse_alias("workspace.list", &[]).unwrap(),
            json!({})
        );
        assert_eq!(
            parse(&words(&["workspace", "show", "w_1"])).unwrap(),
            Query::WorkspaceShow {
                workspace_id: "w_1".into()
            }
        );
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
                "session.get",
                json!({"sessionId": "s_1", "summaryOnly": true}),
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
                "session.narrative",
                json!({"sessionId": "s_1", "throughRoundId": "r_2", "cursor": "before:20", "limit": 10}),
            ),
            (
                &["session", "trunk", "s_1", "--round", "r_2", "--index", "3"],
                "round.trunk.read",
                json!({"sessionId": "s_1", "roundId": "r_2", "trunkIndex": 3}),
            ),
            (
                &["session", "context", "s_1", "--budget-tokens", "12000"],
                "session.context",
                json!({"sessionId": "s_1", "tokenBudget": 12_000}),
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
            parse(&words(&["session", "list"])).unwrap(),
            Query::SessionList {
                workspace_id: None,
                labels: Vec::new(),
                source_kind: None,
                include_archived: false,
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
            let actual = command_schema(name);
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
                .filter(|name| target::routing(name) == Routing::Routable)
                .count(),
            61
        );
        for &name in command_names() {
            command_schema(name);
        }
    }

    #[test]
    fn schema_and_capabilities_are_complete_without_a_daemon() {
        let schema = schema_data(None);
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
        use super::super::rpc::tagged_data;
        assert!(tagged_data::<Vec<WorkspaceInfo>>(
            json!({"type": "workspaces", "data": []}),
            "workspaces"
        )
        .is_ok());
        let mismatch = rpc_error(
            tagged_data::<Vec<WorkspaceInfo>>(
                json!({"type": "sessions", "data": []}),
                "workspaces",
            )
            .unwrap_err(),
        );
        assert_eq!(mismatch.code, "protocolIncompatible");
        assert!(mismatch.message.contains("returned sessions"));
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
