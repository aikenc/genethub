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
    RawText,
    Description,
    WorkspaceHandle,
    MaybeText,
    Number,
    MaybeNumber,
    Count,
    Flag,
    InvertedFlag,
    Texts,
    RestTexts,
    RawTexts,
    Choices(&'static [&'static str]),
    LegacyLean,
}

impl FieldKind {
    fn schema(self) -> Value {
        match self {
            Self::Any => json!({}),
            Self::Text | Self::RawText | Self::Description | Self::WorkspaceHandle => {
                json!({"type": "string"})
            }
            Self::MaybeText => json!({"type": ["string", "null"]}),
            Self::Number | Self::Count => json!({"type": "integer"}),
            Self::MaybeNumber => json!({"type": ["integer", "null"]}),
            Self::Flag | Self::InvertedFlag => json!({"type": "boolean"}),
            Self::Texts | Self::RestTexts | Self::RawTexts => {
                json!({"type": "array", "items": {"type": "string"}})
            }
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
    Invite,
    DebugValue,
    PreviewReceipt,
    Revoked,
}

impl CallAlias {
    pub(super) fn parse(&self, words: &[String]) -> Result<Value, CliFailure> {
        let mut args = alias_args(self.command, words, self.fields, self.required)?;
        if self.command == "session.label" && args.len() == self.required.len() {
            return Err(CliFailure::invalid_args(command_input(self.command).0));
        }
        if self.name == "client.debug" {
            let verb = self.command.strip_prefix("client.").expect("client alias");
            return Ok(client_debug_args(verb, args));
        }
        if self.name == "provider.operation" {
            return super::provider::operation_args(self.command, args);
        }
        if self.name == "workspace.lifecycle" {
            let operation = self
                .command
                .strip_prefix("workspace.")
                .expect("workspace alias");
            args.insert("operation".into(), json!(operation));
        }
        if self.command == "preview.feedback" {
            return Ok(
                json!({"workspaceId": args["workspaceId"].as_str().unwrap_or_default(),
                "operation": {"kind": "read", "id": args["id"]}}),
            );
        }
        if self.command == "session.blob" {
            args.insert(
                "blob".into(),
                json!(query::decode_blob_ref(
                    args["ref"].as_str().expect("required blob reference")
                )?),
            );
            args.remove("ref");
        }
        if self.command == "access.request" {
            args.remove("all");
        }
        if self.command == "file-access.configure" {
            args.entry("additionalDirectories".to_string())
                .or_insert_with(|| json!([]));
        }
        if self.command == "device.invite" {
            return Ok(Value::Null);
        }
        if self.command == "session.archive" {
            args.entry("archived".to_string())
                .or_insert(Value::Bool(true));
        }
        Ok(args.into())
    }

    pub(super) async fn call(&self, rpc: &Rpc, args: Value) -> Result<Value, CliFailure> {
        let call = Call::from_arguments(self.name, args.clone()).map_err(invalid_json)?;
        let mut reply = rpc.call_envelope(&call).await.map_err(query::rpc_error)?;
        let tag = reply["type"].as_str().unwrap_or("unknown reply");
        match self.result {
            AliasResult::Data(expected, field) if tag == expected => {
                Ok(project_data(field, reply["data"].take()))
            }
            AliasResult::Data(expected, _) => Err(query::unexpected_type(expected, tag)),
            AliasResult::Echo => Ok(args),
            AliasResult::PreviewReceipt
                if tag == "previewFeedback" && reply["data"]["kind"] == "receipt" =>
            {
                Ok(json!({"feedback": reply["data"]["data"].take()}))
            }
            AliasResult::PreviewReceipt => {
                Err(query::unexpected_type("preview feedback receipt", tag))
            }
            AliasResult::DebugValue if tag == "client.debug" => Ok(reply["data"]["value"].take()),
            AliasResult::DebugValue => Err(query::unexpected_type("client.debug", tag)),
            AliasResult::Revoked => Ok(json!({"deviceId": args["deviceId"], "revoked": true})),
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
            AliasResult::Invite if tag == "invite" => {
                let ticket = &reply["data"];
                let next = ticket["rendezvousUrl"].as_str().map(|url| format!(
                    "on the other machine: genet machine pair {} --endpoint {url}",
                    ticket["code"].as_str().unwrap_or_default()
                )).unwrap_or_else(|| "this machine is not reachable from outside yet; run `genet hub …` or attach it to a relay before pairing".into());
                Ok(
                    json!({"code": ticket["code"], "expiresAt": ticket["expiresAt"], "endpoint": ticket["rendezvousUrl"], "next": next}),
                )
            }
            AliasResult::Invite => Err(query::unexpected_type("invite", tag)),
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
    async fn read(&self, rpc: &Rpc, args: Value) -> Result<Value, CliFailure> {
        let session = args["sessionId"].clone();
        let args = nonempty(args);
        if self.tag.is_empty() {
            return rpc
                .read_object(self.scope, args)
                .await
                .map(|data| project_data(self.field, data))
                .map_err(query::rpc_error);
        }
        let mut reply = rpc
            .read_view(self.scope, args)
            .await
            .map_err(query::rpc_error)?;
        if reply["type"] != self.tag {
            return Err(query::unexpected_type(
                self.tag,
                reply["type"].as_str().unwrap_or("unknown reply"),
            ));
        }
        let data = reply["data"].take();
        let mut output = match self.command {
            "session.trunk" => {
                let trunk = serde_json::from_value(data.clone()).map_err(invalid_json)?;
                json!({self.field: data, "blobRefs": query::encoded_blob_refs(&trunk)})
            }
            _ => project_data(self.field, data),
        };
        if self.command == "session.components" {
            output["sessionId"] = session;
        }
        Ok(output)
    }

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

fn client_debug_args(verb: &str, mut args: Map<String, Value>) -> Value {
    let op = match verb {
        "list" | "attach" | "status" | "result" => verb,
        "revoke" => {
            let key = args.remove("session").expect("required session");
            args.insert("key".into(), key);
            verb
        }
        _ => {
            let mut action = Map::from_iter([("kind".into(), json!(verb))]);
            for field in ["script", "selector", "value"] {
                if let Some(value) = args.remove(field) {
                    action.insert(field.into(), value);
                }
            }
            args.insert("action".into(), action.into());
            "execute"
        }
    };
    args.insert("op".into(), json!(op));
    args.into()
}

fn project_data(field: &str, data: Value) -> Value {
    if field.is_empty() {
        data
    } else {
        json!({field: data})
    }
}

fn nonempty(args: Value) -> Option<Value> {
    (!args.as_object().is_some_and(Map::is_empty)).then_some(args)
}

pub(super) async fn run_alias(name: &str, words: &[String], selection: &Selection) -> Option<i32> {
    let result = if let Some(alias) = call_alias(name) {
        match alias.parse(words) {
            Ok(args) => match query::connect_selected(selection).await {
                Ok(rpc) => alias.call(&rpc, args).await,
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        }
    } else {
        let alias = read_alias(name)?;
        match alias.parse(words) {
            Ok(args) => match query::connect_selected(selection).await {
                Ok(rpc) => alias.read(&rpc, args).await,
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        }
    };
    let kind = if name.starts_with("client.") {
        "client.debug"
    } else if name == "process.killAll" {
        "process.kill-all"
    } else {
        name
    };
    Some(match result {
        Ok(data) => super::output::succeed(kind, data),
        Err(error) => super::output::fail(error),
    })
}

fn alias_args(
    command: &str,
    words: &[String],
    fields: AliasFields,
    required: &[&str],
) -> Result<Map<String, Value>, CliFailure> {
    let usage = || CliFailure::invalid_args(command_input(command).0);
    let mut words = words.iter().peekable();
    let mut positionals = fields.iter().filter(|(field, kind, flag)| {
        flag.is_none() && (required.contains(field) || *kind == FieldKind::RestTexts)
    });
    let rest = fields
        .iter()
        .find(|(_, kind, _)| *kind == FieldKind::RestTexts);
    let mut args = Map::new();
    while let Some(word) = words.next() {
        let (name, inline) = word
            .split_once('=')
            .filter(|(name, _)| name.starts_with("--"))
            .map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
        let option = name.starts_with("--");
        let &(field, kind, _) = if option {
            fields
                .iter()
                .find(|(_, _, flag)| *flag == Some(name))
                .ok_or_else(|| CliFailure::invalid_args(format!("unknown argument: {name}")))?
        } else {
            positionals.next().or(rest).ok_or_else(usage)?
        };
        if matches!(
            kind,
            FieldKind::Texts | FieldKind::RestTexts | FieldKind::RawTexts
        ) {
            let value = if option {
                let raw = inline.or_else(|| words.next().map(String::as_str));
                if kind == FieldKind::RawTexts {
                    raw.filter(|word| !word.is_empty()).ok_or_else(usage)?
                } else {
                    alias_value(raw, name)?
                }
            } else {
                word
            };
            args.entry(field.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .expect("repeatable arguments have array values")
                .push(json!(value));
            continue;
        }
        if args.contains_key(field) {
            return Err(CliFailure::invalid_args(format!(
                "{name} may be supplied only once"
            )));
        }
        let value = match kind {
            FieldKind::Flag | FieldKind::InvertedFlag | FieldKind::LegacyLean => {
                if inline.is_some() {
                    return Err(usage());
                }
                Value::Bool(kind != FieldKind::InvertedFlag)
            }
            _ => {
                let raw = if option {
                    inline.or_else(|| words.next().map(String::as_str))
                } else {
                    Some(word.as_str())
                };
                let value = if kind == FieldKind::Description {
                    let text = raw.ok_or_else(usage)?;
                    crate::session::store::normalize_session_description(text)
                        .map_err(CliFailure::invalid_args)?;
                    text
                } else if kind == FieldKind::RawText {
                    raw.filter(|text| !required.contains(&field) || !text.is_empty())
                        .ok_or_else(usage)?
                } else {
                    alias_value(raw, field)?
                };
                match kind {
                    FieldKind::WorkspaceHandle if !value.starts_with("w_") => return Err(usage()),
                    FieldKind::Count => json!(number::<u64>(value, field)?),
                    FieldKind::Number | FieldKind::MaybeNumber => {
                        json!(number::<u32>(value, field)?)
                    }
                    FieldKind::Choices(choices) => {
                        let value = value.trim();
                        if !choices.contains(&value) {
                            return Err(CliFailure::invalid_args(format!(
                                "{name} takes {}",
                                choices.join(" or ")
                            )));
                        }
                        json!(value)
                    }
                    _ => json!(value),
                }
            }
        };
        args.insert(field.into(), value);
    }
    if required.iter().any(|key| !args.contains_key(*key)) {
        return Err(usage());
    }
    Ok(args)
}

fn alias_value<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, CliFailure> {
    value
        .filter(|word| !word.trim().is_empty() && !word.starts_with("--"))
        .ok_or_else(|| CliFailure::invalid_args(format!("{name} needs a value")))
}

fn number<T: std::str::FromStr>(value: &str, field: &str) -> Result<T, CliFailure> {
    value
        .parse()
        .map_err(|_| CliFailure::invalid_args(format!("{field} needs a non-negative integer")))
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

pub(super) fn take_value_options<'a>(
    name: &str,
    mut words: &'a [String],
) -> (&'a [String], &'a [String]) {
    let all = words;
    let (_, fields, _) = inputs(name);
    while let Some(word) = words.first() {
        let (flag, count) = word
            .split_once('=')
            .map_or((word.as_str(), 2), |(flag, _)| (flag, 1));
        if !fields
            .iter()
            .any(|(_, _, candidate)| *candidate == Some(flag))
        {
            break;
        }
        words = &words[count.min(words.len())..];
    }
    all.split_at(all.len() - words.len())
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
    "provider.list" (Routable, Read) => "genet provider list", {}, [] reads "providers" => ("", "providers");
    "provider.configure" (Routable, Write) => "genet provider configure <id> --session <id> --action <stable-id> --base-url <url> --dialect <openai|anthropic> --label <name> [--model <id>]", { providerId: Text, sessionId: Text = "--session", actionId: Text = "--action", baseUrl: Text = "--base-url", dialect: Choices(&["openai", "anthropic"]) = "--dialect", label: Text = "--label", models: Texts = "--model", capabilities: Texts = "--capability" }, [ providerId, sessionId, actionId, baseUrl, dialect, label ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "provider.get" (Routable, Read) => "genet provider get <action-id> --session <session-id>", { actionId: Text, sessionId: Text = "--session" }, [ actionId, sessionId ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "provider.verify" (Routable, Write) => "genet provider verify <action-id> --session <session-id>", { actionId: Text, sessionId: Text = "--session" }, [ actionId, sessionId ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "shell" (Routable, WriteStream, cwd) => "genet shell [--workspace <id> | --cwd <dir>] [--machine <id>] [--env NAME=VALUE]... \
             [--timeout <s>] [--max-output <bytes>] -- <command> [args...]", { argv: Texts, workspaceId: MaybeText = "--workspace", env: Texts = "--env", timeout: Count = "--timeout", maxOutput: Count = "--max-output", stdin: Text }, [];
    "file.download" (LocalOnly, WriteStream) => "genet file download --from <machineId> <source> <destination> [--overwrite] \
             [--no-wait] [--timeout <s>]", { from: Text = "--from", source: Text, destination: Text, overwrite: Flag = "--overwrite", wait: InvertedFlag = "--no-wait", wait: Flag = "--wait", timeout: Count = "--timeout" }, [ from, source, destination ];
    "file.transfer.status" (LocalOnly, Read) => "genet file transfer status [<transferId>]", { transferId: MaybeText }, [];
    "file.transfer.cancel" (LocalOnly, Write) => "genet file transfer cancel <transferId>", { transferId: Text }, [ transferId ];
    "process.list" (Routable, Read) => "genet process list [--machine <id>]", {}, [] reads "processes" => ("processes", "processes");
    "hook.list" (LocalOnly, Read) => "genet hook list [--workspace <id>]", { workspaceId: MaybeText }, [];
    "process.kill" (Routable, Write) => "genet process kill <pid> [--session <id>] [--machine <id>]", { pid: Number, sessionId: MaybeText = "--session" }, [ pid ] calls "process.stop" => { AliasResult::Echo };
    "process.killAll" (Routable, Write) => "genet process kill-all --session <id> [--machine <id>]", { sessionId: Text = "--session" }, [ sessionId ] calls "process.stop" => { AliasResult::Echo };
    "file-access.list" (Routable, Read) => "genet file-access list", {}, [] reads "file-access" => ("", "");
    "file-access.configure" (Routable, Read) => "genet file-access configure --expected-revision <revision> [--directory <path>]...", { expectedRevision: Text = "--expected-revision", additionalDirectories: Texts = "--directory" }, [ expectedRevision ] calls "fileAccess.configure" => { AliasResult::Data("fileAccess", "") };
    "access.status" (Routable, Read) => "genet access status", {}, [] reads "access" => ("", "");
    "access.request" (Routable, Read) => "genet access request [--all | <id>...]", { ids: RestTexts, all: Flag = "--all" }, [] calls "access.request" => { AliasResult::Data("accessSetup", "") };
    "workspace.open" (Routable, Read) => "genet workspace open <path>", { root: Text }, [ root ] calls "workspace.open" => { AliasResult::Data("workspace", "workspace") };
    "workspace.add-root" (Routable, Read) => "genet workspace add-root <id> <path>", { workspaceId: Text, root: Text }, [ workspaceId, root ] calls "workspace.addRoot" => { AliasResult::Data("workspace", "workspace") };
    "desktop.route" (LocalOnly, Write) => "genet desktop route", {}, [];
    "hub.login" (LocalOnly, Write) => "genet hub login [--hub <url>] [--name <display>] [--wait]", {
        hubUrl: Text = "--hub", name: Text = "--name", wait: Flag = "--wait"
    }, [];
    "workspace.list" (Routable, Read) => "genet workspace list", {}, [] reads "workspace-list" => ("workspaces", "workspaces");
    "workspace.show" (Routable, Read) => "genet workspace show <id>", { workspaceId: Text }, [ workspaceId ];
    "workspace.remove" (LocalOnly, Write) => "genet workspace remove <id> [--terminate]", { workspaceId: WorkspaceHandle, stop: Flag = "--terminate" }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("removed", true) };
    "workspace.terminate" (LocalOnly, Write) => "genet workspace terminate <id>", { workspaceId: WorkspaceHandle }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("terminated", true) };
    "workspace.resume" (LocalOnly, Write) => "genet workspace resume <id>", { workspaceId: WorkspaceHandle }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("terminated", false) };
    "space.open" (LocalOnly, Write) => "genet space open <root>", { root: Text }, [ root ];
    "space.inspect" (LocalOnly, Read) => "genet space inspect [--workspace <id>]", { workspace: Text = "--workspace" }, [];
    "space.children" (LocalOnly, Read) => "genet space children [--workspace <id>]", { workspace: Text = "--workspace" }, [];
    "space.component.set" (LocalOnly, Write) => "genet space component set --component <id> [--role <role>] [--disabled]", {
        workspace: Text = "--workspace", component: Text = "--component", role: Text = "--role", disabled: Flag = "--disabled",
        revision: Count = "--revision", plan: Flag = "--plan", planDigest: Text = "--plan-digest", actionId: Text = "--action-id"
    }, [ component ];
    "space.component.remove" (LocalOnly, Write) => "genet space component remove --component <id>", {
        workspace: Text = "--workspace", component: Text = "--component",
        revision: Count = "--revision", plan: Flag = "--plan", planDigest: Text = "--plan-digest", actionId: Text = "--action-id"
    }, [ component ];
    "space.parent.set" (LocalOnly, Write) => "genet space parent set --parent <id> | --detach", {
        workspace: Text = "--workspace", parent: Text = "--parent", detach: Flag = "--detach",
        revision: Count = "--revision", plan: Flag = "--plan", planDigest: Text = "--plan-digest", actionId: Text = "--action-id"
    }, [];
    "space.lifecycle.set" (LocalOnly, Write) => "genet space lifecycle set --lifecycle <persistent|pooled|ephemeral>", {
        workspace: Text = "--workspace", lifecycle: Text = "--lifecycle",
        revision: Count = "--revision", plan: Flag = "--plan", planDigest: Text = "--plan-digest", actionId: Text = "--action-id"
    }, [ lifecycle ];
    "preview.list" (LocalOnly, Read) => "genet preview list [--workspace <id>]", { workspaceId: Text = "--workspace" }, [];
    "preview.add" (LocalOnly, Write) => "genet preview add --title <title> --entry <relative-path>", {
        workspaceId: Text = "--workspace", title: Text = "--title", entry: Text = "--entry", id: Text = "--id",
        openMode: Choices(&["fullscreen", "float"]) = "--open", kind: Choices(&["file", "service"]) = "--kind"
    }, [ title, entry ];
    "preview.remove" (LocalOnly, Write) => "genet preview remove <id> [--workspace <id>]", {
        id: Text, workspaceId: Text = "--workspace", keepService: Flag = "--keep-service"
    }, [ id ];
    "preview.feedback" (Routable, Read) => "genet preview feedback show <id> [--workspace <workspace-id>]", { id: Text, workspaceId: Text = "--workspace" }, [ id ] calls "preview.feedback" => { AliasResult::PreviewReceipt };
    "session.list" (Routable, Read) => "genet session list [--limit <1..100>] [--cursor <nextCursor>] [--active] [--workspace <id>] [--include-archived] [--lean] | --since <start|cursor> --workspace <id>... [--include-archived] [--lean]", { workspaceIds: Texts = "--workspace", limit: MaybeNumber = "--limit", cursor: MaybeText = "--cursor", since: MaybeText = "--since", labels: Texts = "--label", sourceKind: Choices(&["human", "system"]) = "--source-kind", includeArchived: Flag = "--include-archived", lean: LegacyLean = "--lean", active: Flag = "--active" }, [];
    "session.get" (Routable, Read) => "genet session get <id> [--summary]", { sessionId: Text, summaryOnly: Flag = "--summary" }, [ sessionId ] reads "session.get" => ("session", "summary");
    "session.components" (LocalOnly, Read) => "genet session components <id>", { sessionId: Text }, [ sessionId ] reads "session.components" => ("sessionComponents", "components");
    "session.inspect" (Routable, Read) => "genet session inspect <id> [--through-round <round-id>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round" }, [ sessionId ] reads "session.inspect" => ("sessionInspection", "inspection");
    "session.narrative" (Routable, Read) => "genet session narrative <id> [--through-round <round-id>] [--item <item-id> | --cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", itemId: MaybeText = "--item", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.narrative" => ("sessionNarrative", "page");
    "session.rounds" (Routable, Read) => "genet session rounds <id> [--through-round <round-id>] [--cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.rounds" => ("sessionRounds", "page");
    "session.trunks" (Routable, Read) => "genet session trunks <id> --round <round-id> [--cursor <cursor>] [--limit <n>]", { sessionId: Text, roundId: Text = "--round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId, roundId ] reads "round.trunk.list" => ("roundLayer", "layer");
    "session.trunk" (Routable, Read) => "genet session trunk <id> --round <round-id> --index <n>", { sessionId: Text, roundId: Text = "--round", trunkIndex: Number = "--index" }, [ sessionId, roundId, trunkIndex ] reads "round.trunk.get" => ("roundTrunk", "trunk");
    "session.blob" (Routable, Read) => "genet session blob <id> --ref <opaque-ref>", { sessionId: Text, ref: Text = "--ref" }, [ sessionId, ref ] calls "blob.get" => { AliasResult::Data("blob", "blob") };
    "session.context" (Routable, Read) => "genet session context <id> [--through-round <round-id>] [--budget-tokens <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", tokenBudget: Count = "--budget-tokens" }, [ sessionId ] reads "session.context" => ("sessionContext", "context");
    "agent.list" (Routable, Read) => "genet agent list [--routes] [--tag <tier>]... [--media image|video]", { routes: Flag = "--routes", tags: Texts = "--tag", media: Texts = "--media" }, [];
    "agent.run" (Routable, WriteStream, cwd) => "genet agent run (--agent <id> | --tag <tier>... [--media image|video]) \"<prompt>\" [--cwd <dir> | --workspace <id>] \
             [--session <id>] [--model <id>] [--mode <id>] [--effort <id>] [--title <t>] \
             [--label <label>]... [--description <text>] [--system] [--creation-id <id>] [--prepare-only] [--message-id <id>] [--wait|--no-wait] [--since-seq <n>] \
             [--auto-approve] [--timeout <s>] [--open-workspace]", { agentId: Text = "--agent", tags: Texts = "--tag", media: Texts = "--media", prompt: RestTexts = "--message", system: Flag = "--system", messageId: Text = "--message-id", creationId: Text = "--creation-id", prepareOnly: Flag = "--prepare-only", taskRunId: Text = "--task-run", sessionId: MaybeText = "--session", workspaceId: MaybeText = "--workspace", modelId: MaybeText = "--model", modeId: MaybeText = "--mode", effortId: MaybeText = "--effort", title: MaybeText = "--title", labels: Texts = "--label", description: Description = "--description", wait: Flag = "--wait", wait: InvertedFlag = "--no-wait", sinceSeq: Count = "--since-seq", autoApprove: Flag = "--auto-approve", timeout: Count = "--timeout", openWorkspace: Flag = "--open-workspace", queue: Flag = "--queue" }, [];
    "agent.show" (Routable, Read) => "genet agent show <id>", { agentId: Text }, [ agentId ];
    "agent.action" (Routable, Write) => "genet agent action <id> <action>", { agentId: Text, actionId: Text }, [ agentId, actionId ] calls "agent.action" => { AliasResult::Agent };
    "agent.reload" (Routable, Write) => "genet agent reload <id>", { agentId: Text }, [ agentId ] calls "agent.reload" => { AliasResult::Agent };
    "agent.reset" (Routable, Write) => "genet agent reset <id>", { agentId: Text }, [ agentId ] calls "agent.reset" => { AliasResult::Agent };
    "agent.test" (Routable, Read) => "genet agent test <id> [--live]", { agentId: Text, live: Flag = "--live" }, [ agentId ];
    "agent.logs" (Routable, Read) => "genet agent logs <id> [--lines <1-500>]", { agentId: Text, lines: MaybeNumber = "--lines" }, [ agentId ];
    "session.send" (Routable, WriteStream) => "genet session send <id> \"<text>\" [--system] [--message-id <id> [--task-run <run>]] [--wait|--no-wait] [--timeout <s>]", { sessionId: Text, prompt: Text, system: Flag, messageId: Text, taskRunId: Text, wait: Flag, timeout: MaybeNumber }, [ sessionId, prompt ];
    "session.ask" (Routable, Write) => "genet session ask <id> --question <text> [--choice <label>]... [--request-id <id>] [--title <text>] [--no-text]", { sessionId: Text, question: Text = "--question", choices: Texts = "--choice", requestId: Text = "--request-id", title: Text = "--title", freeform: InvertedFlag = "--no-text" }, [ sessionId, question ];
    "session.respond" (Routable, Write) => "genet session respond <id> --request <rid> (--choose <optionId> | --text \"...\" [--question <qid>])", { sessionId: Text, requestId: Text = "--request", optionId: Text = "--choose", text: Text = "--text", questionId: Text = "--question" }, [ sessionId, requestId ];
    "session.interrupt" (Routable, Write) => "genet session interrupt <id>", { sessionId: Text }, [ sessionId ] calls "session.interrupt" => { AliasResult::Echo };
    "session.close" (Routable, Write) => "genet session close <id>", { sessionId: Text }, [ sessionId ] calls "session.close" => { AliasResult::Echo };
    "session.archive" (Routable, Write) => "genet session archive <id> [--unarchive]", { sessionId: Text, archived: InvertedFlag = "--unarchive" }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.label" (Routable, Write) => "genet session label <id> [--add <label>]... [--remove <label>]...", { sessionId: Text, add: Texts = "--add", remove: Texts = "--remove" }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.describe" (Routable, Write) => "genet session describe <id> \"<text>\"", { sessionId: Text, text: Description }, [ sessionId, text ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.model" (Routable, Write) => "genet session model <id> (--model <id> [--effort <level>] | --effort <level> | --tag <tier>... [--media image|video])", { sessionId: Text, modelId: MaybeText = "--model", effortId: MaybeText = "--effort", tags: Texts = "--tag", media: Texts = "--media" }, [ sessionId ];
    "machine.list" (LocalOnly, Read) => "genet machine list [--paired | --reachable]", { reachable: Flag, paired: Flag }, [];
    "machine.show" (LocalOnly, Read) => "genet machine show <machineId> [--paired]", { machineId: Text, paired: Flag }, [ machineId ];
    "machine.pair" (LocalOnly, Write) => "genet machine pair <code> --endpoint <url> [--name <label>]", { code: Text, endpoint: Text = "--endpoint", name: MaybeText = "--name" }, [ code, endpoint ];
    "machine.forget" (LocalOnly, Write) => "genet machine forget <machineId>", { machineId: Text }, [ machineId ];
    "device.list" (Routable, Read) => "genet device list", {}, [] reads "devices" => ("devices", "");
    "device.invite" (Routable, Write) => "genet device invite", {}, [] calls "device.invite" => { AliasResult::Invite };
    "device.revoke" (Routable, Write) => "genet device revoke <deviceId>", { deviceId: Text }, [ deviceId ] calls "device.revoke" => { AliasResult::Revoked };
    "client.list" (Routable, Read) => "genet client list [--machine <coordinator>]", {}, [] calls "client.debug" => { AliasResult::DebugValue };
    "client.attach" (Routable, Write) => "genet client attach <clientId> --label <operator> [--machine <coordinator>]", { clientId: Text, label: Text = "--label" }, [ clientId, label ] calls "client.debug" => { AliasResult::DebugValue };
    "client.status" (Routable, Read) => "genet client status <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.result" (Routable, Write) => "genet client result <clientId> --session <capability> --command <commandId> [--machine <coordinator>]", { clientId: Text, session: Text = "--session", commandId: Text = "--command" }, [ clientId, session, commandId ] calls "client.debug" => { AliasResult::DebugValue };
    "client.inspect" (Routable, Write) => "genet client inspect <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.eval" (Routable, Write) => "genet client eval <clientId> --session <capability> --script <js> [--machine <coordinator>]", { clientId: Text, session: Text = "--session", script: RawText = "--script" }, [ clientId, session, script ] calls "client.debug" => { AliasResult::DebugValue };
    "client.act" (Routable, Write) => "genet client act <clientId> --session <capability> --selector <css> [--value <text>] [--machine <coordinator>]", { clientId: Text, session: Text = "--session", selector: Text = "--selector", value: RawText = "--value" }, [ clientId, session, selector ] calls "client.debug" => { AliasResult::DebugValue };
    "client.events" (Routable, Write) => "genet client events <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.screenshot" (Routable, Write) => "genet client screenshot <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.reload" (Routable, Write) => "genet client reload <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.revoke" (Routable, Write) => "genet client revoke <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "speech.runtime.status" (LocalOnly, Read) => "genet speech runtime status", {}, [] reads "speech-capabilities" => ("", "");
    "speech.runtime.probe" (LocalOnly, Read) => "genet speech runtime probe", {}, [] reads "speech.runtime.probe" => ("", "");
    "speech.runtime.register" (LocalOnly, Write) => "genet speech runtime register --command <absolute-path> [--arg <value>...]", { command: Text = "--command", args: RawTexts = "--arg" }, [ command ] calls "speech.runtime.configure" => { AliasResult::Data("speechCapabilities", "") };
    "speech.runtime.unregister" (LocalOnly, Write) => "genet speech runtime unregister", {}, [] calls "speech.runtime.configure" => { AliasResult::Data("speechCapabilities", "") };
    "sync" (Routable, ReadStream) => "genet sync <scope> [--query JSON] [--watch]", { scope: Text, query: Any, watch: Flag }, [ scope ];
    "call" (Routable, Write) => "genet call <name> [--args JSON] [--op-id ID] [--if-token TOKEN]", { name: Text, args: Any, opId: Text, ifToken: Any }, [ name ];
    "stream" (Routable, WriteStream) => "genet stream <method> [--args JSON]", { method: Choices(&["live", "shell.run", "file.read", "pty"]), args: Any }, [ method ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kill_arguments(args: &[String]) -> Result<(u32, Option<String>), CliFailure> {
        let arguments = call_alias("process.kill").unwrap().parse(args)?;
        let pid = serde_json::from_value(arguments["pid"].clone()).unwrap();
        let session = serde_json::from_value(arguments["sessionId"].clone()).unwrap();
        Ok((pid, session))
    }

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn a_pid_is_enough_and_a_session_may_be_named_as_well() {
        assert_eq!(kill_arguments(&words(&["4123"])).unwrap(), (4123, None));
        for args in [
            words(&["4123", "--session", "s_1"]),
            words(&["--session", "s_1", "4123"]),
            words(&["--session=s_1", "4123"]),
        ] {
            assert_eq!(
                kill_arguments(&args).unwrap(),
                (4123, Some("s_1".to_string()))
            );
        }
    }

    #[test]
    fn something_that_is_not_a_pid_is_a_usage_error_rather_than_a_wrong_kill() {
        // A pid is the whole of what is being named, so a typo must not be
        // rounded off to a number that happens to parse.
        for args in [words(&["node"]), words(&["4123abc"]), words(&["-1"])] {
            assert_eq!(
                kill_arguments(&args).unwrap_err().code,
                "invalidArgs",
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_kill_needs_something_to_kill() {
        assert_eq!(
            kill_arguments(&words(&["--session", "s_1"]))
                .unwrap_err()
                .code,
            "invalidArgs"
        );
        assert_eq!(
            kill_arguments(&words(&["1", "2"])).unwrap_err().code,
            "invalidArgs"
        );
    }
    fn parse_register(words: &[String]) -> Result<(String, Vec<String>), CliFailure> {
        let args = call_alias("speech.runtime.register")
            .unwrap()
            .parse(words)?;
        Ok((
            args["command"].as_str().unwrap().into(),
            serde_json::from_value(args["args"].clone()).unwrap(),
        ))
    }

    #[test]
    fn register_preserves_repeated_runtime_arguments() {
        let (command, args) = parse_register(&[
            "--command".into(),
            "/opt/speech/adapter".into(),
            "--arg".into(),
            "--model".into(),
            "--arg".into(),
            "Qwen/Qwen3-ASR-1.7B".into(),
        ])
        .unwrap();
        assert_eq!(command, "/opt/speech/adapter");
        assert_eq!(args, ["--model", "Qwen/Qwen3-ASR-1.7B"]);
    }

    #[test]
    fn register_requires_one_command() {
        assert!(parse_register(&[]).is_err());
        assert!(parse_register(&[
            "--command".into(),
            "/one".into(),
            "--command".into(),
            "/two".into(),
        ])
        .is_err());
    }
}
