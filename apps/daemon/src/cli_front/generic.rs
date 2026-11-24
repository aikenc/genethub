use genehub_proto::{Call, SyncRead, SYNC_METHOD};
use serde_json::{json, Map, Value};

use super::{output, query, rpc::Rpc, target::Selection, EXIT_OK};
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
    let mut stream = super::rpc_wire::JsonFrames::new(stream);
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
