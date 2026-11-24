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
    synopsis: &'static str,
    fields: &'static [Argument],
    required: &'static [&'static str],
    documented: &'static [&'static str],
    alias: Option<Alias>,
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
}

impl FieldKind {
    fn schema(self) -> Value {
        match self {
            Self::Any => json!({}),
            Self::Text | Self::WorkspaceHandle => json!({"type": "string", "minLength": 1}),
            Self::RawText | Self::Description => json!({"type": "string"}),
            Self::MaybeText => json!({"type": ["string", "null"], "minLength": 1}),
            Self::Number | Self::Count => json!({"type": "integer", "minimum": 0}),
            Self::MaybeNumber => json!({"type": ["integer", "null"], "minimum": 0}),
            Self::Flag | Self::InvertedFlag => json!({"type": "boolean"}),
            Self::Texts | Self::RestTexts | Self::RawTexts => {
                json!({"type": "array", "items": {"type": "string"}})
            }
            Self::Choices(values) => json!({"enum": values}),
        }
    }
}

struct Argument {
    name: &'static str,
    kind: FieldKind,
    flag: Option<&'static str>,
    published: &'static str,
    rules: Option<fn() -> Value>,
}

impl Argument {
    fn schema(&self) -> Value {
        let mut value = self.kind.schema();
        if let Some(rules) = self.rules {
            let mut rules = rules();
            let rules = rules.as_object_mut().expect("field rules");
            let fields = value.as_object_mut().expect("field schema");
            if rules
                .get("type")
                .is_some_and(|kind| fields.get("type") != Some(kind))
            {
                fields.remove("items");
            }
            fields.append(rules);
        }
        value
    }
}

#[derive(Clone, Copy)]
enum Alias {
    Call(&'static str, AliasResult),
    Read(&'static str, &'static str, &'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasResult {
    Data(&'static str, &'static str),
    First(&'static str, &'static str),
    Echo,
    WorkspaceStatus(&'static str, bool),
    Agent,
    AgentTest,
    Accepted,
    Invite,
    DebugValue,
    PreviewReceipt,
    Revoked,
}

fn call_arguments(
    command: &str,
    name: &str,
    mut args: Map<String, Value>,
    required: &[&str],
) -> Result<Value, CliFailure> {
    match (name, command) {
        (_, "session.label") if args.len() == required.len() => {
            return Err(CliFailure::invalid_args(command_input(command).0));
        }
        ("client.debug", _) => return Ok(client_debug_args(&command["client.".len()..], args)),
        ("agent.restart", _) => {
            args.insert("reset".into(), json!(command == "agent.reset"));
        }
        ("provider.operation", _) => return super::provider::operation_args(command, args),
        ("workspace.lifecycle", _) => {
            args.insert("operation".into(), json!(&command["workspace.".len()..]));
        }
        (_, "preview.feedback") => {
            return Ok(json!({
                "workspaceId": args["workspaceId"].as_str().unwrap_or_default(),
                "operation": {"kind": "read", "id": args["id"]},
            }))
        }
        (_, "session.blob") => {
            let reference = args.remove("ref").expect("required blob reference");
            let blob = query::decode_blob_ref(reference.as_str().expect("blob reference text"))?;
            args.insert("blobs".into(), json!([blob]));
        }
        ("session.ask", _) => {
            let choices = args
                .remove("choices")
                .and_then(|choices| choices.as_array().cloned())
                .unwrap_or_default();
            let freeform = args
                .remove("freeform")
                .and_then(|flag| flag.as_bool())
                .unwrap_or(true);
            if choices.len() > 8 || (!freeform && choices.is_empty()) {
                return Err(CliFailure::invalid_args(
                    "a question needs free text or up to eight choices",
                ));
            }
            let options: Vec<_> = choices
                .into_iter()
                .enumerate()
                .map(|(i, label)| json!({"id": format!("choice-{i}"), "label": label}))
                .collect();
            let request = args.remove("requestId").unwrap_or_else(|| {
                json!(format!("cli-question-{}", uuid::Uuid::new_v4().simple()))
            });
            let title = args
                .remove("title")
                .unwrap_or_else(|| json!("需要你的回答"));
            return Ok(json!({
                "sessionId": args["sessionId"], "requestId": request, "title": title,
                "questions": [{
                    "id": "question", "prompt": args["question"], "allowMultiple": false,
                    "allowFreeform": freeform, "options": options,
                }],
            }));
        }
        (_, "access.request") => {
            args.remove("all");
        }
        (_, "file-access.configure") => {
            args.entry("additionalDirectories")
                .or_insert_with(|| json!([]));
        }
        (_, "device.invite") => return Ok(Value::Null),
        (_, "session.archive") => {
            args.entry("archived").or_insert(Value::Bool(true));
        }
        _ => {}
    }
    Ok(args.into())
}

async fn call_alias(
    rpc: &Rpc,
    name: &str,
    result: AliasResult,
    args: Value,
) -> Result<Value, CliFailure> {
    let call = Call::from_arguments(name, args.clone()).map_err(invalid_json)?;
    let mut reply = rpc.call_envelope(&call).await.map_err(query::rpc_error)?;
    let tag = reply["type"].as_str().unwrap_or("unknown reply");
    match result {
        AliasResult::Data(expected, field) if tag == expected => {
            Ok(project_data(field, reply["data"].take()))
        }
        AliasResult::First(expected, field) if tag == expected => {
            let item = reply["data"]
                .get_mut(0)
                .ok_or_else(|| CliFailure::protocol("the daemon returned an empty result"))?;
            Ok(project_data(field, item.take()))
        }
        AliasResult::Data(expected, _) | AliasResult::First(expected, _) => {
            Err(query::unexpected_type(expected, tag))
        }
        AliasResult::Echo => Ok(args),
        AliasResult::Accepted if tag == "ack" => Ok(json!({
            "sessionId": args["sessionId"], "requestId": args["requestId"], "accepted": true,
        })),
        AliasResult::Accepted => Err(query::unexpected_type("ack", tag)),
        AliasResult::PreviewReceipt
            if tag == "previewFeedback" && reply["data"]["kind"] == "receipt" =>
        {
            Ok(json!({"feedback": reply["data"]["data"].take()}))
        }
        AliasResult::PreviewReceipt => Err(query::unexpected_type("preview feedback receipt", tag)),
        AliasResult::DebugValue if tag == "client.debug" => Ok(reply["data"]["value"].take()),
        AliasResult::DebugValue => Err(query::unexpected_type("client.debug", tag)),
        AliasResult::Revoked => Ok(json!({"deviceId": args["deviceId"], "revoked": true})),
        AliasResult::WorkspaceStatus(field, value) => {
            Ok(json!({"workspaceId": args["workspaceId"], field: value}))
        }
        AliasResult::Agent if tag == "ack" => {
            let mut output = args;
            output["agent"] = agent_row(rpc, &output["agentId"]).await?;
            if output.get("actionId").is_some() {
                output["note"] = json!("如果这个动作需要人确认或输入，请在 GeneHub 工作台里完成");
            }
            Ok(output)
        }
        AliasResult::Agent => Err(query::unexpected_type("ack", tag)),
        AliasResult::AgentTest => {
            let AgentTestResult { passed, output } =
                super::rpc::tagged_data(reply, "agentTestResult").map_err(query::rpc_error)?;
            Ok(json!({"agentId": args["agentId"], "passed": passed, "output": output}))
        }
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

#[derive(serde::Deserialize)]
struct AgentTestResult {
    passed: bool,
    output: String,
}

async fn agent_row(rpc: &Rpc, id: &Value) -> Result<Value, CliFailure> {
    let mut agents = rpc
        .read_object("agents", None)
        .await
        .map_err(query::rpc_error)?;
    Ok(agents
        .as_array_mut()
        .and_then(|agents| agents.iter_mut().find(|agent| agent["id"] == *id))
        .map_or(Value::Null, |agent| {
            let mut agent = agent.take();
            if let Some(fields) = agent.as_object_mut() {
                fields.remove("icon");
            }
            agent
        }))
}

async fn read_alias(
    rpc: &Rpc,
    command: &str,
    scope: &str,
    expected: &str,
    field: &str,
    args: Value,
) -> Result<Value, CliFailure> {
    if command == "agent.show" {
        let id = &args["agentId"];
        let agent = agent_row(rpc, id).await?;
        if agent.is_null() {
            let id = id.as_str().expect("required Agent id");
            return Err(CliFailure::business(
                "targetNotFound",
                format!("没有名为 {id} 的 Agent"),
                None,
            ));
        }
        return Ok(json!({"agent": agent}));
    }
    let echo = match command {
        "session.components" => Some("sessionId"),
        "agent.logs" => Some("agentId"),
        _ => None,
    }
    .map(|field| (field, args[field].clone()));
    let trunk = command == "session.trunk";
    let args = if trunk {
        Some(json!({
            "sessionId": args["sessionId"],
            "refs": [{"roundId": args["roundId"], "trunkIndex": args["trunkIndex"]}],
        }))
    } else {
        nonempty(args)
    };
    let mut data = if expected.is_empty() {
        rpc.read_object(scope, args).await
    } else {
        let reply = rpc.read_view(scope, args).await.map_err(query::rpc_error)?;
        super::rpc::tagged_data(reply, expected)
    }
    .map_err(query::rpc_error)?;
    let refs = if trunk {
        data = data
            .get_mut(0)
            .ok_or_else(|| CliFailure::protocol("the daemon returned an empty result"))?
            .take();
        let trunk = serde_json::from_value(data.clone()).map_err(invalid_json)?;
        Some(query::encoded_blob_refs(&trunk))
    } else {
        None
    };
    let mut output = project_data(field, data);
    if let Some(refs) = refs {
        output["blobRefs"] = json!(refs);
    }
    if let Some((field, value)) = echo {
        output[field] = value;
    }
    Ok(output)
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

impl CommandMetadata {
    pub(super) fn parse_alias(&self, name: &str, words: &[String]) -> Result<Value, CliFailure> {
        if name == "session.ask"
            && words
                .first()
                .is_none_or(|id| id.trim().is_empty() || id.starts_with('-'))
        {
            return Err(CliFailure::invalid_args(
                "genet session ask needs a session id",
            ));
        }
        let mut args = alias_args(name, words, self.fields, self.required)?;
        match self.alias {
            Some(Alias::Call(action, _)) => call_arguments(name, action, args, self.required),
            Some(Alias::Read(scope, _, _)) => {
                if args.contains_key("itemId") && args.contains_key("cursor") {
                    return Err(CliFailure::invalid_args(
                        "--item and --cursor are mutually exclusive",
                    ));
                }
                if scope == "session.get" {
                    args.insert("summaryOnly".into(), Value::Bool(true));
                }
                Ok(args.into())
            }
            None => Ok(args.into()),
        }
    }

    #[cfg(test)]
    pub(super) fn alias_target(&self) -> Option<&'static str> {
        self.alias.map(|alias| match alias {
            Alias::Call(name, _) | Alias::Read(name, _, _) => name,
        })
    }
}

pub(super) async fn run_alias(name: &str, words: &[String], selection: &Selection) -> Option<i32> {
    let command = command_metadata(name)?;
    let alias = command.alias?;
    let result = async {
        let args = command.parse_alias(name, words)?;
        let rpc = query::connect_selected(selection).await?;
        match alias {
            Alias::Call(action, result) => call_alias(&rpc, action, result, args).await,
            Alias::Read(scope, tag, field) => read_alias(&rpc, name, scope, tag, field, args).await,
        }
    }
    .await;
    let kind = if name.starts_with("client.") {
        "client.debug"
    } else if name == "process.killAll" {
        "process.kill-all"
    } else {
        name
    };
    Some(match result {
        Ok(data) => {
            let failed_test = kind == "agent.test" && data["passed"] == false;
            let exit = super::output::succeed(kind, data);
            if failed_test {
                super::EXIT_FAILED
            } else {
                exit
            }
        }
        Err(error) => super::output::fail(error),
    })
}

fn alias_args(
    command: &str,
    words: &[String],
    fields: &[Argument],
    required: &[&str],
) -> Result<Map<String, Value>, CliFailure> {
    let usage = || {
        CliFailure::invalid_args(
            command_metadata(command)
                .expect("cataloged command")
                .synopsis,
        )
    };
    let mut words = words.iter().peekable();
    let mut positionals = fields.iter().filter(|field| {
        field.flag.is_none()
            && (required.contains(&field.name) || field.kind == FieldKind::RestTexts)
    });
    let rest = fields
        .iter()
        .find(|field| field.kind == FieldKind::RestTexts);
    let mut args = Map::new();
    while let Some(word) = words.next() {
        let (name, inline) = word
            .split_once('=')
            .filter(|(name, _)| name.starts_with("--"))
            .map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
        let option = name.starts_with("--");
        let &Argument {
            name: field, kind, ..
        } = if option {
            fields
                .iter()
                .find(|field| field.flag == Some(name))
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
            FieldKind::Flag | FieldKind::InvertedFlag => {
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
    ($($($command:literal)|+ ($routing:ident, $behavior:ident $(, $flag:ident)?)
        => $synopsis:literal, { $($field:ident: $kind:ident $(($choices:expr))? $(= $argument:literal)? $(as $published:ident)? $(@ [$($key:literal => $constraint:expr),*])?),* $(,)? },
        [$($required:ident),*] $(documents [$($documented:ident),*])? $(calls $action:literal => {$output:expr})? $(reads $scope:literal => ($tag:literal, $result:literal))?;)*) => {
        pub(super) fn command_names() -> &'static [&'static str] {
            &[$($($command,)+)*]
        }

        pub(super) fn command_metadata(name: &str) -> Option<CommandMetadata> {
            match name {
                $($($command)|+ => Some(CommandMetadata {
                    routing: Routing::$routing,
                    cwd: command_flag!(cwd; $($flag)?),
                    requires_daemon: !command_flag!(offline; $($flag)?),
                    behavior: CommandBehavior::$behavior,
                    synopsis: $synopsis,
                    fields: &[$(Argument {
                        name: stringify!($field),
                        kind: FieldKind::$kind $(($choices))?,
                        flag: optional!($($argument)?),
                        published: field_name!($field $(as $published)?),
                        rules: optional!($((|| json!({ $($key: $constraint),* })) as fn() -> Value)?),
                    },)*],
                    required: &[$(stringify!($required)),*],
                    documented: required_fields!([$($required),*] $([$($documented),*])?),
                    alias: optional!($(Alias::Call($action, $output))? $(Alias::Read($scope, $tag, $result))?),
                }),)*
                _ => None,
            }
        }
    };
}

macro_rules! optional {
    () => {
        None
    };
    ($value:expr) => {
        Some($value)
    };
}

pub(super) fn command_input(name: &str) -> (&'static str, Value) {
    let command = command_metadata(name).expect("cataloged command");
    let properties = command
        .fields
        .iter()
        .map(|field| (field.published.into(), field.schema()))
        .collect();
    let required: Vec<_> = command
        .documented
        .iter()
        .map(|name| {
            command
                .fields
                .iter()
                .find(|field| field.name == *name)
                .map_or(*name, |field| field.published)
        })
        .collect();
    (
        command.synopsis,
        query::object_input(Value::Object(properties), &required),
    )
}

macro_rules! field_name {
    ($field:ident as $published:ident) => {
        stringify!($published)
    };
    ($field:ident) => {
        stringify!($field)
    };
}

macro_rules! required_fields {
    ($fields:tt [$($documented:ident),*]) => { &[$(stringify!($documented)),*] as &[&str] };
    ([$($required:ident),*]) => { &[$(stringify!($required)),*] as &[&str] };
}

pub(super) fn command_arguments<T: serde::de::DeserializeOwned>(
    name: &str,
    words: &[String],
) -> Result<T, CliFailure> {
    let command = command_metadata(name).expect("cataloged command");
    let args = alias_args(name, words, command.fields, command.required)?;
    serde_json::from_value(args.into()).map_err(invalid_json)
}

pub(super) fn take_value_options<'a>(
    name: &str,
    mut words: &'a [String],
) -> (&'a [String], &'a [String]) {
    let all = words;
    let fields = command_metadata(name).expect("cataloged command").fields;
    while let Some(word) = words.first() {
        let (flag, count) = word
            .split_once('=')
            .map_or((word.as_str(), 2), |(flag, _)| (flag, 1));
        if !fields.iter().any(|field| field.flag == Some(flag)) {
            break;
        }
        words = &words[count.min(words.len())..];
    }
    all.split_at(all.len() - words.len())
}

commands! {
    "schema" (Static, Read, offline) => "genet schema [command]", { command: Text }, [];
    "status" (LocalOnly, Read, offline) => "genet status", {}, [];
    "daemon.status" (LocalOnly, Read, offline) => "genet daemon status", {}, [];
    "context" (Routable, Read) => "genet context", {}, [];
    "capabilities" (Static, Read, offline) => "genet capabilities", {}, [];
    "update.check" (LocalOnly, Read) => "genet update check", {}, [];
    "update.live" | "update.app" (LocalOnly, Write) => "genet update live|app [--request-id <id>] [--resume-session <id>] [--wait]", { requestId: Text, resumeSession: Text, wait: Flag }, [];
    "update.status" (LocalOnly, Read, offline) => "genet update status --request-id <id> [--wait]", { requestId: Text, wait: Flag }, [ requestId ];
    "provider.list" (Routable, Read) => "genet provider list", {}, [] reads "providers" => ("", "providers");
    "provider.configure" (Routable, Write) => "genet provider configure <id> --session <id> --action <stable-id> --base-url <url> --dialect <openai|anthropic> --label <name> [--model <id>]", { providerId: Text, sessionId: Text = "--session", actionId: Text = "--action", baseUrl: Text = "--base-url", dialect: Choices(&["openai", "anthropic"]) = "--dialect", label: Text = "--label", models: Texts = "--model", capabilities: Texts = "--capability" }, [ providerId, sessionId, actionId, baseUrl, dialect, label ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "provider.get" (Routable, Read) => "genet provider get <action-id> --session <session-id>", { actionId: Text, sessionId: Text = "--session" }, [ actionId, sessionId ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "provider.verify" (Routable, Write) => "genet provider verify <action-id> --session <session-id>", { actionId: Text, sessionId: Text = "--session" }, [ actionId, sessionId ] calls "provider.operation" => { AliasResult::Data("providerOperation", "operation") };
    "shell" (Routable, WriteStream, cwd) => "genet shell [--workspace <id> | --cwd <dir>] [--machine <id>] [--env NAME=VALUE]... \
             [--timeout <s>] [--max-output <bytes>] -- <command> [args...]", {
        argv: Texts @ ["$comment" => "a list, never a command line: it is not parsed by a shell, so nothing in it can become a second command", "minItems" => 1],
        workspaceId: MaybeText = "--workspace",
        env: Texts = "--env" @ ["$comment" => "added to the machine's environment, overriding it name by name; there is no way to ask for a cleared one", "additionalProperties" => json!({"type": "string"}), "type" => "object"],
        timeout: Count = "--timeout" @ ["$comment" => "seconds; absent means the command may run indefinitely, so a caller that cannot interrupt it should say a number", "minimum" => 1, "type" => json!(["integer", "null"])],
        maxOutput: Count = "--max-output" @ ["$comment" => "bytes of output to repeat; past it the middle is dropped and a shell.truncated record says how much, 0 means all of it", "default" => 1048576],
        stdin: Text @ ["$comment" => "not an option: whatever is piped into this process is sent as the command's standard input, and a terminal is not read from. Input that has to depend on the command's output is a terminal's job, not this one's"],
    }, [] documents [argv];
    "file.download" (LocalOnly, WriteStream) => "genet file download --from <machineId> <source> <destination> [--overwrite] \
             [--no-wait] [--timeout <s>]", {
        from: Text = "--from" @ ["$comment" => "the machine the file is on, from `machine list --reachable`; the file lands on the machine running this command, so to receive elsewhere run it there (e.g. through `--machine <id> shell`)"],
        source: Text @ ["$comment" => "absolute path on the source machine"],
        destination: Text @ ["$comment" => "file path on this machine; relative paths resolve against the caller's directory; an existing file is refused unless overwrite"],
        overwrite: Flag = "--overwrite",
        wait: InvertedFlag = "--no-wait" @ ["$comment" => "default true; --no-wait returns transfer.started at once"],
        wait: Flag = "--wait" @ ["$comment" => "default true; --no-wait returns transfer.started at once"],
        timeout: Count = "--timeout" @ ["$comment" => "seconds to wait; the transfer itself keeps running after the wait ends, and asking for the same download again resumes it rather than starting over", "minimum" => 1, "type" => json!(["integer", "null"])],
    }, [ from, source, destination ];
    "file.transfer.status" (LocalOnly, Read) => "genet file transfer status [<transferId>]", { transferId: MaybeText }, [];
    "file.transfer.cancel" (LocalOnly, Write) => "genet file transfer cancel <transferId>", { transferId: Text }, [ transferId ];
    "process.list" (Routable, Read) => "genet process list [--machine <id>]", {}, [] reads "processes" => ("", "processes");
    "hook.list" (LocalOnly, Read) => "genet hook list [--workspace <id>]", {
        workspaceId: MaybeText @ ["description" => "--workspace; defaults to the project the working directory is in"],
    }, [];
    "process.kill" (Routable, Write) => "genet process kill <pid> [--session <id>] [--machine <id>]", {
        pid: Number @ ["minimum" => 1],
        sessionId: MaybeText = "--session" @ ["$comment" => "looked up from the list when absent; the machine will only end a process the named session is answerable for"],
    }, [ pid ] calls "process.stop" => { AliasResult::Echo };
    "process.killAll" (Routable, Write) => "genet process kill-all --session <id> [--machine <id>]", { sessionId: Text = "--session" }, [ sessionId ] calls "process.stop" => { AliasResult::Echo };
    "file-access.list" (Routable, Read) => "genet file-access list", {}, [] reads "file-access" => ("", "");
    "file-access.configure" (Routable, Read) => "genet file-access configure --expected-revision <revision> [--directory <path>]...", { expectedRevision: Text = "--expected-revision", additionalDirectories: Texts = "--directory" as directories }, [ expectedRevision ] calls "fileAccess.configure" => { AliasResult::Data("fileAccess", "") };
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
    "workspace.remove" (LocalOnly, Write) => "genet workspace remove <id> [--terminate]", {
        workspaceId: WorkspaceHandle,
        stop: Flag = "--terminate" as terminate @ ["description" => "--terminate; first terminate running or waiting sessions, as workspace.terminate does"],
    }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("removed", true) };
    "workspace.terminate" (LocalOnly, Write) => "genet workspace terminate <id>", {
        workspaceId: WorkspaceHandle @ ["description" => "stops every session of the project and its members; nothing starts there again until workspace.resume"],
    }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("terminated", true) };
    "workspace.resume" (LocalOnly, Write) => "genet workspace resume <id>", {
        workspaceId: WorkspaceHandle @ ["description" => "lifts workspace.terminate; restarts nothing by itself"],
    }, [ workspaceId ] calls "workspace.lifecycle" => { AliasResult::WorkspaceStatus("terminated", false) };
    "space.open" (LocalOnly, Write) => "genet space open <root>", {
        root: Text @ ["description" => "Space directory or agent-space.genet.json on this machine"],
    }, [ root ];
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
    "session.list" (Routable, Read) => "genet session list [--limit <1..100>] [--cursor <nextCursor>] [--active] [--workspace <id>] [--include-archived] [--lean] | --since <start|cursor> --workspace <id>... [--include-archived] [--lean]", {
        workspaceIds: Texts = "--workspace" as workspaceId @ ["description" => "--workspace; scope to a project; ordinary discovery defaults to one page of 50; repeat only with --since to sync several projects", "minLength" => 1, "type" => json!(["string", "null"])],
        limit: MaybeNumber = "--limit" @ ["description" => "--limit; one summary page, default 50; does not auto-follow nextCursor; excludes label/source filters", "maximum" => 100, "minimum" => 1],
        cursor: MaybeText = "--cursor" @ ["description" => "--cursor; opaque nextCursor from the same machine and query; page size defaults to 50"],
        since: MaybeText = "--since" @ ["description" => "--since start|<cursor>; with one or more --workspace, returns sessions changed since the cursor plus removed, cursor, complete and reset; repeat with the returned cursor until complete; reset means the reply restarts the whole scope"],
        labels: Texts = "--label" @ ["description" => "--label, repeatable; AND filter on complete --active queries only, without --limit/--cursor; for history filter each page locally", "items" => json!({"minLength": 1, "type": "string"})],
        sourceKind: Choices(&["human", "system"]) = "--source-kind" @ ["description" => "--source-kind; human/system filter on complete --active queries only, without --limit/--cursor; for history filter each page locally", "enum" => json!(["human", "system", null])],
        includeArchived: Flag = "--include-archived" @ ["description" => "--include-archived; include archived sessions"],
        lean: Flag = "--lean" @ ["description" => "--lean; legacy field projection, not a query scope; use with explicit --limit, --active or --since; bare --lean is refused to prevent old scripts mistaking one page for all history"],
        active: Flag = "--active" @ ["description" => "--active; complete current work; combine --include-archived for archived obligations"],
    }, [];
    "session.get" (Routable, Read) => "genet session get <id> [--summary]", {
        sessionId: Text,
        summaryOnly: Flag = "--summary" @ ["description" => "Compatibility alias; session get always returns data.summary from metadata/current state, without history"],
    }, [ sessionId ] reads "session.get" => ("session", "summary");
    "session.components" (LocalOnly, Read) => "genet session components <id>", { sessionId: Text }, [ sessionId ] reads "session.components" => ("", "components");
    "session.inspect" (Routable, Read) => "genet session inspect <id> [--through-round <round-id>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round" }, [ sessionId ] reads "session.inspect" => ("", "inspection");
    "session.narrative" (Routable, Read) => "genet session narrative <id> [--through-round <round-id>] [--item <item-id> | --cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", itemId: MaybeText = "--item", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.narrative" => ("", "page");
    "session.rounds" (Routable, Read) => "genet session rounds <id> [--through-round <round-id>] [--cursor <cursor>] [--limit <n>]", { sessionId: Text, throughRoundId: MaybeText = "--through-round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId ] reads "session.rounds" => ("", "page");
    "session.trunks" (Routable, Read) => "genet session trunks <id> --round <round-id> [--cursor <cursor>] [--limit <n>]", { sessionId: Text, roundId: Text = "--round", cursor: MaybeText = "--cursor", limit: MaybeNumber = "--limit" }, [ sessionId, roundId ] reads "round.trunk.list" => ("roundLayer", "layer");
    "session.trunk" (Routable, Read) => "genet session trunk <id> --round <round-id> --index <n>", { sessionId: Text, roundId: Text = "--round", trunkIndex: Number = "--index" as index }, [ sessionId, roundId, trunkIndex ] reads "round.trunk.read" => ("", "trunk");
    "session.blob" (Routable, Read) => "genet session blob <id> --ref <opaque-ref>", { sessionId: Text, ref: Text = "--ref" }, [ sessionId, ref ] calls "blob.read" => { AliasResult::First("blobs", "blob") };
    "session.context" (Routable, Read) => "genet session context <id> [--through-round <round-id>] [--budget-tokens <n>]", {
        sessionId: Text,
        throughRoundId: MaybeText = "--through-round",
        tokenBudget: Count = "--budget-tokens" @ ["type" => json!(["integer", "null"])],
    }, [ sessionId ] reads "session.context" => ("", "context");
    "agent.list" (Routable, Read) => "genet agent list [--routes] [--tag <tier>]... [--media image|video]", {
        routes: Flag = "--routes" @ ["default" => false, "description" => "--routes; print only the routable Agent/model pairs, one per line: agentId, modelId, tags, cost, default. This is what `agent run --tag` chooses from"],
        tags: Texts = "--tag" @ ["description" => "--tag, repeatable; implies --routes; keep routes whose tags contain every one (Ultra, Max, Pro, Flash, Mini, 图片理解, 视频理解, or a Human-defined tag)", "items" => json!({"maxLength": 40, "minLength": 1, "type": "string"}), "maxItems" => 4],
        media: Texts = "--media" @ ["description" => "--media; implies --routes; keep routes that understand the medium", "items" => json!({"enum": ["image", "video"]}), "maxItems" => 2],
    }, [];
    "agent.run" (Routable, WriteStream, cwd) => "genet agent run (--agent <id> | --tag <tier>... [--media image|video]) \"<prompt>\" [--cwd <dir> | --workspace <id>] \
             [--session <id>] [--model <id>] [--mode <id>] [--effort <id>] [--title <t>] \
             [--label <label>]... [--description <text>] [--system] [--creation-id <id>] [--prepare-only] [--message-id <id>] [--wait|--no-wait] [--since-seq <n>] \
             [--auto-approve] [--timeout <s>] [--open-workspace]", {
        agentId: Text = "--agent" @ ["description" => "required unless --tag is given; with --tag routing chooses the Agent and model"],
        tags: Texts = "--tag" @ ["description" => "--tag, repeatable; resolve the Agent and model from machine routing at creation (cheapest live route whose tags contain every one: Ultra, Max, Pro, Flash, Mini, 图片理解, 视频理解). Exclusive with --agent, --model, --mode, --session. Fails with agentTagRouteUnavailable and creates nothing when no route matches", "items" => json!({"maxLength": 40, "minLength": 1, "type": "string"}), "maxItems" => 4, "minItems" => 0],
        media: Texts = "--media" @ ["description" => "--media, only with --tag; the task contains images or video, so the route must understand them", "items" => json!({"enum": ["image", "video"]}), "maxItems" => 2],
        prompt: RestTexts = "--message" @ ["minLength" => 1, "type" => "string"],
        system: Flag = "--system" @ ["description" => "--system; script-created input, never a Human decision"],
        messageId: Text = "--message-id" @ ["description" => "--message-id; durable acceptance with stable input identity", "maxLength" => 128],
        creationId: Text = "--creation-id" @ ["description" => "--creation-id; opt-in durable creation identity; same intent returns original SID; conflicts/deletion refuse; requires session.create-id.v1", "pattern" => "^[A-Za-z0-9._-]{1,128}$"],
        prepareOnly: Flag = "--prepare-only" @ ["description" => "--prepare-only; requires creationId and session.prepare.v1; return SID without sending the prompt; persist relationships before explicit session send"],
        taskRunId: Text = "--task-run",
        sessionId: MaybeText = "--session",
        workspaceId: MaybeText = "--workspace",
        modelId: MaybeText = "--model",
        modeId: MaybeText = "--mode",
        effortId: MaybeText = "--effort",
        title: MaybeText = "--title",
        labels: Texts = "--label" @ ["description" => "--label, repeatable; added to the session before the prompt is sent", "items" => json!({"maxLength": 10, "minLength": 1, "type": "string"})],
        description: Description = "--description" @ ["description" => "--description; one line, like a Skill description: what this session does and when to ask it. Set before the prompt is sent, at most 300 bytes", "maxLength" => 300, "minLength" => 1, "type" => json!(["string", "null"])],
        wait: Flag = "--wait" @ ["description" => "defaults to false with messageId, true otherwise; --wait is incompatible with messageId"],
        wait: InvertedFlag = "--no-wait" @ ["description" => "defaults to false with messageId, true otherwise; --wait is incompatible with messageId"],
        sinceSeq: Count = "--since-seq" @ ["type" => json!(["integer", "null"])],
        autoApprove: Flag = "--auto-approve" @ ["default" => false],
        timeout: Count = "--timeout" @ ["minimum" => 1, "type" => json!(["integer", "null"])],
        openWorkspace: Flag = "--open-workspace" @ ["default" => false],
        queue: Flag = "--queue",
    }, [] documents [prompt];
    "agent.show" (Routable, Read) => "genet agent show <id>", { agentId: Text }, [ agentId ] reads "agents" => ("", "agent");
    "agent.action" (Routable, Write) => "genet agent action <id> <action>", {
        agentId: Text,
        actionId: Text @ ["$comment" => "one of the ids in the Agent's `actions`; needs the settings grant"],
    }, [ agentId, actionId ] calls "agent.action" => { AliasResult::Agent };
    "agent.reload" (Routable, Write) => "genet agent reload <id>", { agentId: Text }, [ agentId ] calls "agent.restart" => { AliasResult::Agent };
    "agent.reset" (Routable, Write) => "genet agent reset <id>", { agentId: Text }, [ agentId ] calls "agent.restart" => { AliasResult::Agent };
    "agent.test" (Routable, Read) => "genet agent test <id> [--live]", {
        agentId: Text,
        live: Flag = "--live" @ ["default" => false],
    }, [ agentId ] calls "agent.test" => { AliasResult::AgentTest };
    "agent.logs" (Routable, Read) => "genet agent logs <id> [--lines <1-500>]", {
        agentId: Text,
        lines: MaybeNumber = "--lines" @ ["maximum" => 500, "minimum" => 1],
    }, [ agentId ] reads "agent-logs" => ("", "lines");
    "session.send" (Routable, WriteStream) => "genet session send <id> \"<text>\" [--system] [--message-id <id> [--task-run <run>]] [--wait|--no-wait] [--timeout <s>]", {
        sessionId: Text,
        prompt: Text,
        system: Flag @ ["description" => "--system; explicitly attributed script notice; requires stable messageId and never lifts a pause"],
        messageId: Text @ ["description" => "--message-id; stable receipt ID, requires session.input.v1; returns acceptance", "maxLength" => 128],
        taskRunId: Text @ ["description" => "--task-run; optional related Run owned by this PM; requires messageId"],
        wait: Flag @ ["description" => "defaults to false with messageId, true otherwise; --wait is incompatible with messageId"],
        timeout: MaybeNumber @ ["minimum" => 1],
    }, [ sessionId, prompt ];
    "session.ask" (Routable, Write) => "genet session ask <id> --question <text> [--choice <label>]... [--request-id <id>] [--title <text>] [--no-text]", {
        sessionId: Text,
        question: Text = "--question" @ ["maxLength" => 2048],
        choices: Texts = "--choice" @ ["items" => json!({"maxLength": 200, "minLength": 1, "type": "string"}), "maxItems" => 8],
        requestId: Text = "--request-id" @ ["description" => "stable question identity; reuse only for the identical question"],
        title: Text = "--title" @ ["maxLength" => 200],
        freeform: InvertedFlag = "--no-text" @ ["default" => true],
    }, [ sessionId, question ] calls "session.ask" => { AliasResult::Accepted };
    "session.respond" (Routable, Write) => "genet session respond <id> --request <rid> (--choose <optionId> | --text \"...\" [--question <qid>])", {
        sessionId: Text,
        requestId: Text = "--request",
        optionId: Text = "--choose" @ ["description" => "--choose: one of the offered options"],
        text: Text = "--text" @ ["description" => "--text: your own answer, with no option picked; mutually exclusive with optionId"],
        questionId: Text = "--question" @ ["description" => "--question: which question --text answers, when the request asks more than one"],
    }, [ sessionId, requestId ];
    "session.interrupt" (Routable, Write) => "genet session interrupt <id>", { sessionId: Text }, [ sessionId ] calls "session.interrupt" => { AliasResult::Echo };
    "session.close" (Routable, Write) => "genet session close <id>", { sessionId: Text }, [ sessionId ] calls "session.close" => { AliasResult::Echo };
    "session.archive" (Routable, Write) => "genet session archive <id> [--unarchive]", {
        sessionId: Text,
        archived: InvertedFlag = "--unarchive" @ ["default" => true, "description" => "--unarchive sets archived=false"],
    }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.label" (Routable, Write) => "genet session label <id> [--add <label>]... [--remove <label>]...", {
        sessionId: Text,
        add: Texts = "--add" @ ["description" => "--add, repeatable; trimmed, at most 10 characters, at most 16 labels per session", "items" => json!({"maxLength": 10, "minLength": 1, "type": "string"})],
        remove: Texts = "--remove" @ ["description" => "--remove, repeatable; applied before --add, so --remove old --add new renames atomically", "items" => json!({"minLength": 1, "type": "string"})],
    }, [ sessionId ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.describe" (Routable, Write) => "genet session describe <id> \"<text>\"", {
        sessionId: Text,
        text: Description @ ["description" => "one line, like a Skill description: what this session does and when to ask it; at most 300 bytes; an empty string clears it", "maxLength" => 300],
    }, [ sessionId, text ] calls "session.updateMeta" => { AliasResult::Data("session", "session") };
    "session.model" (Routable, Write) => "genet session model <id> (--model <id> [--effort <level>] | --effort <level> | --tag <tier>... [--media image|video])", {
        sessionId: Text,
        modelId: MaybeText = "--model" @ ["description" => "--model; pin a model the session's own Agent offers. Refused with sessionRouted when the session follows tag routing"],
        effortId: MaybeText = "--effort" @ ["description" => "--effort; the thinking level, a level the current model offers"],
        tags: Texts = "--tag" @ ["description" => "--tag, repeatable; move the session to the cheapest live route with every tier. The session then follows routing at each send; an Agent change keeps the visible history and starts a new native thread. Exclusive with --model and --effort", "items" => json!({"maxLength": 40, "minLength": 1, "type": "string"}), "maxItems" => 4],
        media: Texts = "--media" @ ["description" => "--media, only with --tag", "items" => json!({"enum": ["image", "video"]}), "maxItems" => 2],
    }, [ sessionId ];
    "machine.list" (LocalOnly, Read) => "genet machine list [--paired | --reachable]", {
        reachable: Flag @ ["default" => false, "description" => "Compatibility alias for the default: this machine, direct records and the current identity's Hub directory; no target connection probes"],
        paired: Flag @ ["default" => false, "description" => "Only direct pairing records; does not query the Hub. Mutually exclusive with reachable. The thin CLI still requires the local daemon"],
    }, [];
    "machine.show" (LocalOnly, Read) => "genet machine show <machineId> [--paired]", {
        machineId: Text,
        paired: Flag @ ["default" => false, "description" => "Only inspect a direct pairing record; default resolves through the same directory as machine list"],
    }, [ machineId ];
    "machine.pair" (LocalOnly, Write) => "genet machine pair <code> --endpoint <url> [--name <label>]", { code: Text, endpoint: Text = "--endpoint", name: MaybeText = "--name" }, [ code, endpoint ];
    "machine.forget" (LocalOnly, Write) => "genet machine forget <machineId>", { machineId: Text }, [ machineId ];
    "device.list" (Routable, Read) => "genet device list", {}, [] reads "devices" => ("", "");
    "device.invite" (Routable, Write) => "genet device invite", {}, [] calls "device.invite" => { AliasResult::Invite };
    "device.revoke" (Routable, Write) => "genet device revoke <deviceId>", { deviceId: Text }, [ deviceId ] calls "device.revoke" => { AliasResult::Revoked };
    "client.list" (Routable, Read) => "genet client list [--machine <coordinator>]", {}, [] calls "client.debug" => { AliasResult::DebugValue };
    "client.attach" (Routable, Write) => "genet client attach <clientId> --label <operator> [--machine <coordinator>]", { clientId: Text, label: Text = "--label" }, [ clientId, label ] calls "client.debug" => { AliasResult::DebugValue };
    "client.status" (Routable, Read) => "genet client status <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.result" (Routable, Write) => "genet client result <clientId> --session <capability> --command <commandId> [--machine <coordinator>]", { clientId: Text, session: Text = "--session", commandId: Text = "--command" as command }, [ clientId, session, commandId ] calls "client.debug" => { AliasResult::DebugValue };
    "client.inspect" (Routable, Write) => "genet client inspect <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.eval" (Routable, Write) => "genet client eval <clientId> --session <capability> --script <js> [--machine <coordinator>]", { clientId: Text, session: Text = "--session", script: RawText = "--script" }, [ clientId, session, script ] calls "client.debug" => { AliasResult::DebugValue };
    "client.act" (Routable, Write) => "genet client act <clientId> --session <capability> --selector <css> [--value <text>] [--machine <coordinator>]", { clientId: Text, session: Text = "--session", selector: Text = "--selector", value: RawText = "--value" }, [ clientId, session, selector ] calls "client.debug" => { AliasResult::DebugValue };
    "client.events" (Routable, Write) => "genet client events <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.screenshot" (Routable, Write) => "genet client screenshot <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.reload" (Routable, Write) => "genet client reload <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "client.revoke" (Routable, Write) => "genet client revoke <clientId> --session <capability>", { clientId: Text, session: Text = "--session" }, [ clientId, session ] calls "client.debug" => { AliasResult::DebugValue };
    "speech.runtime.status" (LocalOnly, Read) => "genet speech runtime status", {}, [] reads "speech-capabilities" => ("", "");
    "speech.runtime.probe" (LocalOnly, Read) => "genet speech runtime probe", {}, [] reads "speech.runtime.probe" => ("", "");
    "speech.runtime.register" (LocalOnly, Write) => "genet speech runtime register --command <absolute-path> [--arg <value>...]", {
        command: Text = "--command" @ ["$comment" => "an absolute executable path; never resolved through PATH or a shell"],
        args: RawTexts = "--arg" @ ["maxItems" => 32],
    }, [ command ] calls "speech.runtime.configure" => { AliasResult::Data("speechCapabilities", "") };
    "speech.runtime.unregister" (LocalOnly, Write) => "genet speech runtime unregister", {}, [] calls "speech.runtime.configure" => { AliasResult::Data("speechCapabilities", "") };
    "sync" (Routable, ReadStream) => "genet sync <scope> [--query JSON] [--watch]", { scope: Text, query: Any, watch: Flag }, [ scope ];
    "call" (Routable, Write) => "genet call <name> [--args JSON] [--op-id ID] [--if-token TOKEN]", { name: Text, args: Any, opId: Text, ifToken: Any }, [ name ];
    "stream" (Routable, WriteStream) => "genet stream <method> [--args JSON]", { method: Choices(&["live", "shell.run", "file.read", "pty"]), args: Any }, [ method ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kill_arguments(args: &[String]) -> Result<(u32, Option<String>), CliFailure> {
        let arguments = command_metadata("process.kill")
            .unwrap()
            .parse_alias("process.kill", args)?;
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
        let args = command_metadata("speech.runtime.register")
            .unwrap()
            .parse_alias("speech.runtime.register", words)?;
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
