use genehub_proto::{Call, SyncRead, SYNC_METHOD};
use serde_json::{json, Map, Value};

use super::{
    output, query,
    rpc::Rpc,
    target::{Routing, Selection},
    EXIT_OK,
};
use output::CliFailure;

pub(super) async fn run(verb: &str, args: &[String], selection: &Selection) -> i32 {
    match execute(verb, args, selection).await {
        Ok(exit) => exit,
        Err(error) => output::fail(error),
    }
}

async fn execute(verb: &str, args: &[String], selection: &Selection) -> Result<i32, CliFailure> {
    let (name, flags) = args
        .split_first()
        .filter(|(name, _)| !name.starts_with('-'))
        .ok_or_else(|| CliFailure::invalid_args(format!("{verb} needs a name")))?;
    let (watch, mut fields) = parse_flags(flags, verb == "sync")?;
    let payload = fields.remove(if verb == "sync" { "query" } else { "args" });
    let if_token = (verb == "call")
        .then(|| fields.remove("if-token"))
        .flatten();
    let op_id = if verb == "call" {
        fields
            .remove("op-id")
            .map(|id| id.as_str().unwrap_or("").to_owned())
    } else {
        None
    };
    let payload = match (payload, fields.is_empty()) {
        (None, false) => Some(Value::Object(fields)),
        (value, true) => value,
        _ => {
            return Err(CliFailure::invalid_args(
                "use JSON or individual argument flags",
            ))
        }
    };
    let rpc = if watch || verb == "stream" {
        query::connect_selected_dedicated(selection).await?
    } else {
        query::connect_selected(selection).await?
    };
    match verb {
        "call" => execute_call(&rpc, name, payload, if_token, op_id).await,
        "sync" => {
            let read = SyncRead {
                scope: name.clone(),
                query: payload,
                watch,
                known: None,
                known_items: None,
            };
            if watch {
                let body = serde_json::to_vec(&read).map_err(invalid_json)?;
                frames(&rpc, SYNC_METHOD, Value::Null, body).await
            } else {
                let objects = rpc.read_scope(&read).await.map_err(query::rpc_error)?;
                Ok(output::succeed("sync", json!(objects)))
            }
        }
        _ => {
            let (meta, body) = match name.as_str() {
                "live" => (
                    Value::Null,
                    serde_json::to_vec(&payload).map_err(invalid_json)?,
                ),
                "shell.run" => (payload.unwrap_or(Value::Null), super::caller_stdin()),
                "pty" => (payload.unwrap_or(Value::Null), terminal_input()?),
                "file.read" => (payload.unwrap_or(Value::Null), Vec::new()),
                _ => {
                    return Err(CliFailure::invalid_args(
                        "stream needs live, shell.run, file.read or pty",
                    ))
                }
            };
            frames(&rpc, name, meta, body).await
        }
    }
}

async fn execute_call(
    rpc: &Rpc,
    name: &str,
    args: Option<Value>,
    if_token: Option<Value>,
    op_id: Option<String>,
) -> Result<i32, CliFailure> {
    // These exchanges issue transport credentials. Their dedicated commands
    // keep the credentials inside the pairing and account clients.
    if matches!(
        name,
        "connection.identity" | "device.claim" | "hub.connect" | "hub.trial" | "hub.claimLink"
    ) {
        return Err(CliFailure::invalid_args(
            "use the dedicated connection command",
        ));
    }
    let call = Call::new(name.into(), args, if_token, op_id);
    let retry = call.op_id.clone();
    let reply = rpc.call_envelope(&call).await.map_err(|error| {
        let mut failure = query::rpc_error(error);
        if failure.exit == super::EXIT_UNREACHABLE {
            if let Some(id) = retry {
                failure.message.push_str(&format!(
                    "; result unknown, retry with the same --op-id {id}"
                ));
            }
        }
        failure
    })?;
    super::emit_stdout(reply.to_string());
    Ok(EXIT_OK)
}

fn invalid_json(error: serde_json::Error) -> CliFailure {
    CliFailure::invalid_args(error.to_string())
}

fn parse_flags(
    args: &[String],
    supports_watch: bool,
) -> Result<(bool, Map<String, Value>), CliFailure> {
    let mut args = args.iter();
    let mut values = Map::new();
    let mut watch = false;
    while let Some(raw) = args.next() {
        let key = raw
            .strip_prefix("--")
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                CliFailure::invalid_args(format!("expected a named argument, got {raw}"))
            })?;
        if supports_watch && key == "watch" {
            if watch {
                return Err(CliFailure::invalid_args(
                    "--watch may be supplied only once",
                ));
            }
            watch = true;
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| CliFailure::invalid_args(format!("{raw} needs a value")))?;
        let datum = match key {
            "args" | "query" => serde_json::from_str(value).map_err(invalid_json)?,
            "op-id" => Value::String(value.clone()),
            _ => serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.clone())),
        };
        if values.insert(key.into(), datum).is_some() {
            return Err(CliFailure::invalid_args(format!(
                "{raw} may be supplied only once"
            )));
        }
    }
    Ok((watch, values))
}

fn terminal_input() -> Result<Vec<u8>, CliFailure> {
    let input = super::caller_stdin();
    let messages =
        serde_json::Deserializer::from_slice(&input).into_iter::<genehub_proto::PtyInput>();
    let mut body = Vec::new();
    for message in messages {
        let message = serde_json::to_vec(&message.map_err(invalid_json)?).map_err(invalid_json)?;
        if message.len() > genehub_proto::MAX_PTY_MESSAGE_BYTES {
            return Err(CliFailure::invalid_args(
                "terminal control frame is too large",
            ));
        }
        body.extend_from_slice(&(message.len() as u32).to_be_bytes());
        body.extend(message);
    }
    Ok(body)
}

async fn frames(
    rpc: &Rpc,
    method: &str,
    metadata: Value,
    body: Vec<u8>,
) -> Result<i32, CliFailure> {
    use base64::Engine;

    let (head, stream) = rpc
        .open_exchange(method, metadata, body)
        .await
        .map_err(query::rpc_error)?;
    let mut stream = super::rpc::JsonFrames::new(stream);
    let framed = head.metadata["codec"] == "json-u32be";
    let sink = super::flow_output()?;
    if method != SYNC_METHOD
        && !super::write_flow(
            &sink,
            json!({
                "type": "stream.head", "metadata": head.metadata
            })
            .to_string(),
        )
        .await
    {
        return Ok(EXIT_OK);
    }
    loop {
        let line = tokio::select! {
            _ = sink.closed() => return Ok(EXIT_OK),
            line = async {
                if framed {
                    stream.next::<Value>().await.map(|frame| frame.map(|frame| frame.to_string()))
                } else {
                    stream.chunk().await.map(|chunk| chunk.map(|chunk| {
                        json!({"type": "bytes", "base64": base64::engine::general_purpose::STANDARD.encode(chunk)}).to_string()
                    }))
                }
            } => line,
        }.map_err(|error| CliFailure::protocol(error.to_string()))?;
        let Some(line) = line else { return Ok(EXIT_OK) };
        if !super::write_flow(&sink, line).await {
            return Ok(EXIT_OK);
        }
    }
}

#[derive(Clone, Copy)]
enum CommandBehavior {
    Read,
    Write,
    ReadStream,
    WriteStream,
}

pub(super) struct CommandMetadata {
    pub routing: Routing,
    pub cwd: bool,
    pub requires_daemon: bool,
    behavior: CommandBehavior,
}

impl CommandMetadata {
    pub(super) fn mutates(&self) -> bool {
        matches!(
            self.behavior,
            CommandBehavior::Write | CommandBehavior::WriteStream
        )
    }

    pub(super) fn streams(&self) -> bool {
        matches!(
            self.behavior,
            CommandBehavior::ReadStream | CommandBehavior::WriteStream
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Any,
    Text,
    Description,
    WorkspaceHandle,
    MaybeText,
    Number,
    MaybeNumber,
    Count,
    Flag,
    InvertedFlag,
    Object,
    List,
    Texts,
    Choices(&'static [&'static str]),
    LegacyLean,
}

impl FieldKind {
    fn schema(self) -> Value {
        match self {
            Self::Any => json!({}),
            Self::Text | Self::Description | Self::WorkspaceHandle => json!({"type": "string"}),
            Self::MaybeText => json!({"type": ["string", "null"]}),
            Self::Number | Self::Count => json!({"type": "integer"}),
            Self::MaybeNumber => json!({"type": ["integer", "null"]}),
            Self::Flag | Self::InvertedFlag => json!({"type": "boolean"}),
            Self::Object => json!({"type": "object"}),
            Self::List => json!({"type": "array"}),
            Self::Texts => json!({"type": "array", "items": {"type": "string"}}),
            Self::Choices(values) => json!({"enum": values}),
            Self::LegacyLean => {
                json!({"type": "boolean", "description": "--lean; legacy field projection, not a query scope"})
            }
        }
    }
}

type AliasFields = &'static [(&'static str, FieldKind, Option<&'static str>)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallAlias {
    pub command: &'static str,
    pub name: &'static str,
    fields: AliasFields,
    required: &'static [&'static str],
    result: AliasResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasResult {
    Data(&'static str, &'static str),
    Echo,
    WorkspaceStatus(&'static str, bool),
    Agent,
}

impl CallAlias {
    pub(super) fn parse(&self, words: &[String]) -> Result<Value, CliFailure> {
        let mut args = alias_args(self.command, words, self.fields, self.required)?;
        if self.command == "session.label" && args.len() == self.required.len() {
            return Err(CliFailure::invalid_args(command_input(self.command).0));
        }
        if self.command == "session.archive" {
            args.entry("archived".to_string())
                .or_insert(Value::Bool(true));
        }
        Ok(args.into())
    }

    pub(super) async fn call(&self, rpc: &Rpc, args: Value) -> Result<Value, CliFailure> {
        let call = Call::new(self.name.into(), Some(args), None, None);
        let mut reply = rpc.call_envelope(&call).await.map_err(query::rpc_error)?;
        let tag = reply["type"].as_str().unwrap_or("unknown reply");
        let args = call.args.unwrap_or_default();
        match self.result {
            AliasResult::Data(expected, field) if tag == expected => {
                Ok(json!({field: reply["data"].take()}))
            }
            AliasResult::Data(expected, _) => Err(query::unexpected_type(expected, tag)),
            AliasResult::Echo => Ok(args),
            AliasResult::WorkspaceStatus(field, value) => {
                Ok(json!({"workspaceId": args["workspaceId"], field: value}))
            }
            AliasResult::Agent if tag == "agents" => {
                let mut output = args;
                let agent = reply["data"].as_array_mut().and_then(|agents| {
                    agents
                        .iter_mut()
                        .find(|agent| agent["id"] == output["agentId"])
                });
                output["agent"] = agent
                    .map(|agent| {
                        let mut agent = agent.take();
                        if let Some(fields) = agent.as_object_mut() {
                            fields.remove("icon");
                        }
                        agent
                    })
                    .unwrap_or(Value::Null);
                if output.get("actionId").is_some() {
                    output["note"] =
                        json!("如果这个动作需要人确认或输入，请在 GeneHub 工作台里完成");
                }
                Ok(output)
            }
            AliasResult::Agent => Err(query::unexpected_type("agents", tag)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadAlias {
    pub command: &'static str,
    pub scope: &'static str,
    pub tag: &'static str,
    pub field: &'static str,
    fields: AliasFields,
    required: &'static [&'static str],
}

impl ReadAlias {
    pub(super) fn parse(&self, words: &[String]) -> Result<Value, CliFailure> {
        let mut args = alias_args(self.command, words, self.fields, self.required)?;
        if args.contains_key("itemId") && args.contains_key("cursor") {
            return Err(CliFailure::invalid_args(
                "--item and --cursor are mutually exclusive",
            ));
        }
        if self.scope == "session.get" {
            args.insert("summaryOnly".into(), Value::Bool(true));
        }
        Ok(args.into())
    }
}

fn alias_args(
    command: &str,
    words: &[String],
    fields: AliasFields,
    required: &[&str],
) -> Result<Map<String, Value>, CliFailure> {
    let usage = || CliFailure::invalid_args(command_input(command).0);
    let mut words = words.iter();
    let mut args = Map::new();
    for (field, kind, _) in fields
        .iter()
        .filter(|(field, _, flag)| flag.is_none() && required.contains(field))
    {
        let value = match kind {
            FieldKind::Description => {
                let value = words.next().ok_or_else(usage)?;
                crate::session::store::normalize_session_description(value)
                    .map_err(CliFailure::invalid_args)?;
                value
            }
            FieldKind::WorkspaceHandle => words
                .next()
                .filter(|id| id.starts_with("w_"))
                .ok_or_else(usage)?,
            _ => alias_value(words.next(), field)?,
        };
        args.insert((*field).into(), json!(value));
    }
    while let Some(flag) = words.next() {
        let &(field, kind, _) = fields
            .iter()
            .find(|(_, _, name)| *name == Some(flag.as_str()))
            .ok_or_else(|| CliFailure::invalid_args(format!("unknown argument: {flag}")))?;
        if kind == FieldKind::Texts {
            let word = alias_value(words.next(), flag)?;
            let list = args
                .entry(field.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            list.as_array_mut()
                .expect("repeatable arguments have array values")
                .push(json!(word));
            continue;
        }
        if args.contains_key(field) {
            return Err(CliFailure::invalid_args(format!(
                "{flag} may be supplied only once"
            )));
        }
        let value = match kind {
            FieldKind::Flag | FieldKind::LegacyLean => Value::Bool(true),
            FieldKind::InvertedFlag => Value::Bool(false),
            FieldKind::Count => json!(alias_integer::<u64>(words.next(), flag)?),
            FieldKind::Number | FieldKind::MaybeNumber => {
                json!(alias_integer::<u32>(words.next(), flag)?)
            }
            FieldKind::Choices(choices) => {
                let option = alias_value(words.next(), flag)?.trim();
                if !choices.contains(&option) {
                    return Err(CliFailure::invalid_args(format!(
                        "{flag} takes {}",
                        choices.join(" or ")
                    )));
                }
                json!(option)
            }
            _ => json!(alias_value(words.next(), flag)?),
        };
        args.insert(field.into(), value);
    }
    if required.iter().any(|key| !args.contains_key(*key)) {
        return Err(usage());
    }
    Ok(args)
}

fn alias_value<'a>(value: Option<&'a String>, name: &str) -> Result<&'a str, CliFailure> {
    value
        .map(String::as_str)
        .filter(|word| !word.trim().is_empty() && !word.starts_with("--"))
        .ok_or_else(|| CliFailure::invalid_args(format!("{name} needs a value")))
}

fn alias_integer<T: std::str::FromStr>(
    value: Option<&String>,
    flag: &str,
) -> Result<T, CliFailure> {
    alias_value(value, flag)?
        .parse()
        .map_err(|_| CliFailure::invalid_args(format!("{flag} needs a non-negative integer")))
}

macro_rules! command_flag {
    (cwd; cwd) => {
        true
    };
    (offline; offline) => {
        true
    };
    ($expected:ident; $($flag:ident)?) => {
        false
    };
}

macro_rules! commands {
    ($($($command:literal ($routing:ident, $behavior:ident $(, $flag:ident)?))|+
        => $synopsis:literal, { $($field:ident: $kind:ident $(($choices:expr))? $(= $argument:literal)?),* },
        [$($required:ident),*] $(calls $action:literal => {$output:expr})? $(reads $scope:literal => ($tag:literal, $result:literal))?;)*) => {
        pub(super) fn command_names() -> &'static [&'static str] {
            &[$($($command,)+)*]
        }

        pub(super) fn command_metadata(name: &str) -> Option<CommandMetadata> {
            match name {
                $($($command => Some(CommandMetadata {
                    routing: super::target::Routing::$routing,
                    cwd: command_flag!(cwd; $($flag)?),
                    requires_daemon: !command_flag!(offline; $($flag)?),
                    behavior: CommandBehavior::$behavior,
                }),)+)*
                _ => None,
            }
        }

        pub(super) fn call_alias(name: &str) -> Option<CallAlias> {
            match name {
                $($($command)|+ => call_alias!($($command)|+; [$($required),*];
                    [$($field: $kind $(($choices))? $(= $argument)?),*]; $($action => $output)?),)*
                _ => None,
            }
        }

        pub(super) fn read_alias(name: &str) -> Option<ReadAlias> {
            match name {
                $($($command)|+ => read_alias!($($command)|+; [$($required),*];
                    [$($field: $kind $(($choices))? $(= $argument)?),*];
                    $($scope => ($tag, $result))?),)*
                _ => None,
            }
        }

        fn inputs(name: &str) -> (&'static str, AliasFields, &'static [&'static str]) {
            match name {
                $($($command)|+ => ($synopsis,
                    alias_fields!($($field: $kind $(($choices))? $(= $argument)?),*),
                    &[$(stringify!($required)),*]),)*
                _ => unreachable!("schema names are validated before lookup"),
            }
        }

    };
}

pub(super) fn command_input(name: &str) -> (&'static str, Value) {
    let (synopsis, fields, required) = inputs(name);
    let properties = fields
        .iter()
        .map(|(field, kind, _)| ((*field).into(), kind.schema()))
        .collect();
    (
        synopsis,
        query::object_input(Value::Object(properties), required),
    )
}

pub(super) fn command_arguments<T: serde::de::DeserializeOwned>(
    name: &str,
    words: &[String],
) -> Result<T, CliFailure> {
    let (_, fields, required) = inputs(name);
    serde_json::from_value(alias_args(name, words, fields, required)?.into()).map_err(invalid_json)
}

macro_rules! call_alias {
    ($($command:literal)|+; $required:tt; $fields:tt; ) => { None };
    ($command:literal; [$($required:ident),*];
        [$($field:ident: $kind:ident $(($choices:expr))? $(= $flag:literal)?),*];
        $action:literal => $output:expr) => {
        Some(CallAlias {
            command: $command,
            name: $action,
            fields: alias_fields!($($field: $kind $(($choices))? $(= $flag)?),*),
            required: &[$(stringify!($required)),*],
            result: $output,
        })
    };
}

macro_rules! alias_fields {
    ($($field:ident: $kind:ident $(($choices:expr))? $(= $flag:literal)?),*) => {
        &[$((stringify!($field), FieldKind::$kind $(($choices))?, alias_flag!($($flag)?)),)*]
    };
}

macro_rules! alias_flag {
    () => {
        None
    };
    ($flag:literal) => {
        Some($flag)
    };
}

macro_rules! read_alias {
    ($($command:literal)|+; $required:tt; $fields:tt; ) => { None };
    ($command:literal; [$($required:ident),*];
        [$($field:ident: $kind:ident $(($choices:expr))? $(= $flag:literal)?),*];
        $scope:literal => ($tag:literal, $result:literal)) => {
        Some(ReadAlias {
            command: $command,
            scope: $scope,
            tag: $tag,
            field: $result,
            fields: alias_fields!($($field: $kind $(($choices))? $(= $flag)?),*),
            required: &[$(stringify!($required)),*],
        })
    };
}

commands! {
    "schema" (Static, Read, offline) => "genet schema [command]", { command: Text }, [];
    "status" (LocalOnly, Read, offline) => "genet status", {}, [];
    "daemon.status" (LocalOnly, Read, offline) => "genet daemon status", {}, [];
    "context" (Routable, Read) => "genet context", {}, [];
    "capabilities" (Static, Read, offline) => "genet capabilities", {}, [];
    "update.check" (LocalOnly, Read) => "genet update check", {}, [];
    "update.live" (LocalOnly, Write) | "update.app" (LocalOnly, Write) => "genet update live|app [--request-id <id>] [--resume-session <id>] [--wait]", { requestId: Text, resumeSession: Text, wait: Flag }, [];
    "update.status" (LocalOnly, Read, offline) => "genet update status --request-id <id> [--wait]", { requestId: Text, wait: Flag }, [ requestId ];
    "provider.list" (Routable, Read) => "genet provider list", {}, [];
    "provider.configure" (Routable, Write) => "genet provider configure <id> --session <id> --action <stable-id> --base-url <url> --dialect <openai|anthropic> --label <name> [--model <id>]", { providerId: Text, sessionId: Text, actionId: Text, baseUrl: Text, dialect: Choices(&["openai", "anthropic"]), label: Text, models: Texts }, [ providerId, sessionId, actionId, baseUrl, dialect, label ];
    "provider.get" (Routable, Read) | "provider.verify" (Routable, Write) => "genet provider <get|verify> <action-id> --session <session-id>", { actionId: Text, sessionId: Text }, [ actionId, sessionId ];
    "shell" (Routable, WriteStream, cwd) => "genet shell [--workspace <id> | --cwd <dir>] [--machine <id>] [--env NAME=VALUE]... \
             [--timeout <s>] [--max-output <bytes>] -- <command> [args...]", { argv: Texts, workspaceId: MaybeText, env: Object, timeout: MaybeNumber, maxOutput: Number, stdin: Text }, [ argv ];
    "file.download" (LocalOnly, WriteStream) => "genet file download --from <machineId> <source> <destination> [--overwrite] \
             [--no-wait] [--timeout <s>]", { from: Text, source: Text, destination: Text, overwrite: Flag, wait: Flag, timeout: MaybeNumber }, [ from, source, destination ];
    "file.transfer.status" (LocalOnly, Read) => "genet file transfer status [<transferId>]", { transferId: MaybeText }, [];
    "file.transfer.cancel" (LocalOnly, Write) => "genet file transfer cancel <transferId>", { transferId: Text }, [ transferId ];
    "process.list" (Routable, Read) => "genet process list [--machine <id>]", {}, [];
    "hook.list" (LocalOnly, Read) => "genet hook list [--workspace <id>]", { workspaceId: MaybeText }, [];
    "process.kill" (Routable, Write) => "genet process kill <pid> [--session <id>] [--machine <id>]", { pid: Number, sessionId: MaybeText }, [ pid ];
    "process.killAll" (Routable, Write) => "genet process kill-all --session <id> [--machine <id>]", { sessionId: Text }, [ sessionId ];
    "file-access.list" (Routable, Read) => "genet file-access list", {}, [];
    "file-access.configure" (Routable, Read) => "genet file-access configure --expected-revision <revision> [--directory <path>]...", { expectedRevision: Text, directories: Texts }, [ expectedRevision ];
    "access.status" (Routable, Read) => "genet access status", {}, [];
    "access.request" (Routable, Read) => "genet access request [--all | <id>...]", { ids: Texts }, [];
    "workspace.open" (Routable, Read) => "genet workspace open <path>", { root: Text }, [ root ] calls "workspace.open" => { AliasResult::Data("workspace", "workspace") };
    "workspace.add-root" (Routable, Read) => "genet workspace add-root <id> <path>", { workspaceId: Text, root: Text }, [ workspaceId, root ] calls "workspace.addRoot" => { AliasResult::Data("workspace", "workspace") };
    "workspace.list" (Routable, Read) => "genet workspace list", {}, [];
    "workspace.show" (Routable, Read) => "genet workspace show <id>", { workspaceId: Text }, [ workspaceId ];
    "workspace.remove" (LocalOnly, Write) => "genet workspace remove <id> [--terminate]", { workspaceId: WorkspaceHandle, terminate: Flag = "--terminate" }, [ workspaceId ] calls "workspace.remove" => { AliasResult::WorkspaceStatus("removed", true) };
    "workspace.terminate" (LocalOnly, Write) => "genet workspace terminate <id>", { workspaceId: WorkspaceHandle }, [ workspaceId ] calls "workspace.terminate" => { AliasResult::WorkspaceStatus("terminated", true) };
    "workspace.resume" (LocalOnly, Write) => "genet workspace resume <id>", { workspaceId: WorkspaceHandle }, [ workspaceId ] calls "workspace.resume" => { AliasResult::WorkspaceStatus("terminated", false) };
    "space.open" (LocalOnly, Write) => "genet space open <root>", { root: Text }, [ root ];
    "preview.feedback" (Routable, Read) => "genet preview feedback show <id> [--workspace <workspace-id>]", { id: Text, workspaceId: Text }, [ id ];
    "session.list" (Routable, Read) => "genet session list [--limit <1..100>] [--cursor <nextCursor>] [--active] [--workspace <id>] [--include-archived] [--lean] | --since <start|cursor> --workspace <id>... [--include-archived] [--lean]", { workspaceIds: Texts = "--workspace", limit: MaybeNumber = "--limit", cursor: MaybeText = "--cursor", since: MaybeText = "--since", labels: Texts = "--label", sourceKind: Choices(&["human", "system"]) = "--source-kind", includeArchived: Flag = "--include-archived", lean: LegacyLean = "--lean", active: Flag = "--active" }, [];
    "session.get" (Routable, Read) => "genet session get <id> [--summary]", { sessionId: Text, summaryOnly: Flag = "--summary" }, [ sessionId ] reads "session.get" => ("session", "summary");
    "session.components" (LocalOnly, Read) => "genet session components <id>", { sessionId: Text }, [ sessionId ] reads "session.components" => ("sessionComponents", "components");
    "session.inspect" (Routable, Read) => "genet session inspect <id> [--through-round <round-id>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round" }, [ sessionId ] reads "session.inspect" => ("sessionInspection", "inspection");
    "session.narrative" (Routable, Read) => "genet session narrative <id> [--through-round <round-id>] [--item <item-id> | --cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", itemId: MaybeText = "--item", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.narrative" => ("sessionNarrative", "page");
    "session.rounds" (Routable, Read) => "genet session rounds <id> [--through-round <round-id>] [--cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.rounds" => ("sessionRounds", "page");
    "session.trunks" (Routable, Read) => "genet session trunks <id> --round <round-id> [--cursor <cursor>] [--limit <n>]", { sessionId: Text, roundId: Text = "--round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId, roundId ] reads "round.trunk.list" => ("roundLayer", "layer");
    "session.trunk" (Routable, Read) => "genet session trunk <id> --round <round-id> --index <n>", { sessionId: Text, roundId: Text = "--round", trunkIndex: Number = "--index" }, [ sessionId, roundId, trunkIndex ] reads "round.trunk.get" => ("roundTrunk", "trunk");
    "session.blob" (Routable, Read) => "genet session blob <id> --ref <opaque-ref>", { sessionId: Text, ref: Text }, [ sessionId, ref ];
    "session.context" (Routable, Read) => "genet session context <id> [--through-round <round-id>] [--budget-tokens <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", tokenBudget: Count = "--budget-tokens" }, [ sessionId ] reads "session.context" => ("sessionContext", "context");
    "agent.list" (Routable, Read) => "genet agent list [--routes] [--tag <tier>]... [--media image|video]", { routes: Flag, tags: Texts, media: List }, [];
    "agent.run" (Routable, WriteStream, cwd) => "genet agent run (--agent <id> | --tag <tier>... [--media image|video]) \"<prompt>\" [--cwd <dir> | --workspace <id>] \
             [--session <id>] [--model <id>] [--mode <id>] [--effort <id>] [--title <t>] \
             [--label <label>]... [--description <text>] [--system] [--creation-id <id>] [--prepare-only] [--message-id <id>] [--wait|--no-wait] [--since-seq <n>] \
             [--auto-approve] [--timeout <s>] [--open-workspace]", { agentId: Text, tags: Texts, media: List, prompt: Text, system: Flag, messageId: Text, creationId: Text, prepareOnly: Flag, sessionId: MaybeText, workspaceId: MaybeText, modelId: MaybeText, modeId: MaybeText, effortId: MaybeText, title: MaybeText, labels: Texts, description: MaybeText, wait: Flag, sinceSeq: MaybeNumber, autoApprove: Flag, timeout: MaybeNumber, openWorkspace: Flag }, [ prompt ];
    "agent.show" (Routable, Read) => "genet agent show <id>", { agentId: Text }, [ agentId ];
    "agent.action" (Routable, Write) => "genet agent action <id> <action>", { agentId: Text, actionId: Text }, [ agentId, actionId ] calls "agent.action" => { AliasResult::Agent };
    "agent.reload" (Routable, Write) => "genet agent reload <id>", { agentId: Text }, [ agentId ] calls "agent.reload" => { AliasResult::Agent };
    "agent.reset" (Routable, Write) => "genet agent reset <id>", { agentId: Text }, [ agentId ] calls "agent.reset" => { AliasResult::Agent };
    "agent.test" (Routable, Read) => "genet agent test <id> [--live]", { agentId: Text, live: Flag }, [ agentId ];
    "agent.logs" (Routable, Read) => "genet agent logs <id> [--lines <1-500>]", { agentId: Text, lines: MaybeNumber }, [ agentId ];
    "session.send" (Routable, WriteStream) => "genet session send <id> \"<text>\" [--system] [--message-id <id> [--task-run <run>]] [--wait|--no-wait] [--timeout <s>]", { sessionId: Text, prompt: Text, system: Flag, messageId: Text, taskRunId: Text, wait: Flag, timeout: MaybeNumber }, [ sessionId, prompt ];
    "session.ask" (Routable, Write) => "genet session ask <id> --question <text> [--choice <label>]... [--request-id <id>] [--title <text>] [--no-text]", { sessionId: Text, question: Text, choices: Texts, requestId: Text, title: Text, freeform: Flag }, [ sessionId, question ];
    "session.respond" (Routable, Write) => "genet session respond <id> --request <rid> (--choose <optionId> | --text \"...\" [--question <qid>])", { sessionId: Text, requestId: Text, optionId: Text, text: Text, questionId: Text }, [ sessionId, requestId ];
    "session.interrupt" (Routable, Write) => "genet session interrupt <id>", { sessionId: Text }, [ sessionId ] calls "session.interrupt" => { AliasResult::Echo };
    "session.close" (Routable, Write) => "genet session close <id>", { sessionId: Text }, [ sessionId ] calls "session.close" => { AliasResult::Echo };
    "session.archive" (Routable, Write) => "genet session archive <id> [--unarchive]", { sessionId: Text, archived: InvertedFlag = "--unarchive" }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.label" (Routable, Write) => "genet session label <id> [--add <label>]... [--remove <label>]...", { sessionId: Text, add: Texts = "--add", remove: Texts = "--remove" }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.describe" (Routable, Write) => "genet session describe <id> \"<text>\"", { sessionId: Text, text: Description }, [ sessionId, text ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.model" (Routable, Write) => "genet session model <id> (--model <id> [--effort <level>] | --effort <level> | --tag <tier>... [--media image|video])", { sessionId: Text, modelId: MaybeText, effortId: MaybeText, tags: Texts, media: List }, [ sessionId ];
    "machine.list" (LocalOnly, Read) => "genet machine list [--paired | --reachable]", { reachable: Flag, paired: Flag }, [];
    "machine.show" (LocalOnly, Read) => "genet machine show <machineId> [--paired]", { machineId: Text, paired: Flag }, [ machineId ];
    "machine.pair" (LocalOnly, Write) => "genet machine pair <code> --endpoint <url> [--name <label>]", { code: Text, endpoint: Text, name: MaybeText }, [ code, endpoint ];
    "machine.forget" (LocalOnly, Write) => "genet machine forget <machineId>", { machineId: Text }, [ machineId ];
    "device.list" (Routable, Read) => "genet device list", {}, [];
    "device.invite" (Routable, Write) => "genet device invite", {}, [];
    "device.revoke" (Routable, Write) => "genet device revoke <deviceId>", { deviceId: Text }, [ deviceId ];
    "client.list" (Routable, Read) => "genet client list [--machine <coordinator>]", {}, [];
    "client.attach" (Routable, Write) => "genet client attach <clientId> --label <operator> [--machine <coordinator>]", { clientId: Text, label: Text }, [ clientId, label ];
    "client.status" (Routable, Read) => "genet client status <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "client.result" (Routable, Write) => "genet client result <clientId> --session <capability> --command <commandId> [--machine <coordinator>]", { clientId: Text, session: Text, command: Text }, [ clientId, session, command ];
    "client.inspect" (Routable, Write) => "genet client inspect <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "client.eval" (Routable, Write) => "genet client eval <clientId> --session <capability> --script <js> [--machine <coordinator>]", { clientId: Text, session: Text, script: Text }, [ clientId, session, script ];
    "client.act" (Routable, Write) => "genet client act <clientId> --session <capability> --selector <css> [--value <text>] [--machine <coordinator>]", { clientId: Text, session: Text, selector: Text, value: Text }, [ clientId, session, selector ];
    "client.events" (Routable, Write) => "genet client events <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "client.screenshot" (Routable, Write) => "genet client screenshot <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "client.reload" (Routable, Write) => "genet client reload <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "client.revoke" (Routable, Write) => "genet client revoke <clientId> --session <capability>", { clientId: Text, session: Text }, [ clientId, session ];
    "speech.runtime.status" (LocalOnly, Read) => "genet speech runtime status", {}, [];
    "speech.runtime.probe" (LocalOnly, Read) => "genet speech runtime probe", {}, [];
    "speech.runtime.register" (LocalOnly, Write) => "genet speech runtime register --command <absolute-path> [--arg <value>...]", { command: Text, args: Texts }, [ command ];
    "speech.runtime.unregister" (LocalOnly, Write) => "genet speech runtime unregister", {}, [];
    "sync" (Routable, ReadStream) => "genet sync <scope> [--query JSON] [--watch]", { scope: Text, query: Any, watch: Flag }, [ scope ];
    "call" (Routable, Write) => "genet call <name> [--args JSON] [--op-id ID] [--if-token TOKEN]", { name: Text, args: Any, opId: Text, ifToken: Any }, [ name ];
    "stream" (Routable, WriteStream) => "genet stream <method> [--args JSON]", { method: Choices(&["live", "shell.run", "file.read", "pty"]), args: Any }, [ method ];
}
