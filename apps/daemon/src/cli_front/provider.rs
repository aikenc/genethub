//! Provider configuration metadata is kept separate from human-entered keys.
use super::output::CliFailure;
use serde_json::{json, Map, Value};

pub(super) fn operation_args(
    command: &str,
    mut fields: Map<String, Value>,
) -> Result<Value, CliFailure> {
    let session = fields.remove("sessionId").expect("required sessionId");
    let action_id = fields.remove("actionId").expect("required actionId");
    let operation = match command {
        "provider.configure" => {
            let mut capabilities =
                std::collections::BTreeMap::<String, genehub_proto::ModelCapabilities>::new();
            if let Some(Value::Array(values)) = fields.remove("capabilities") {
                for value in values {
                    let (model, spec) = parse_capability(value.as_str().expect("text option"))?;
                    capabilities.entry(model).or_default().overlay(&spec);
                }
            }
            fields
                .entry("models".to_owned())
                .or_insert_with(|| json!([]));
            if !capabilities.is_empty() {
                fields.insert("modelCapabilities".into(), json!(capabilities));
            }
            json!({"sessionId": session, "type":"prepare", "actionId": action_id, "draft": fields})
        }
        "provider.verify" => json!({"sessionId": session, "type":"verify", "actionId": action_id}),
        _ => json!({"sessionId": session, "type":"get", "actionId": action_id}),
    };
    Ok(operation)
}

/// `<model>:<field>=<value>`, e.g. `claude-opus-5-5:thinking=adaptive`. The
/// model id may itself contain `:` (OpenRouter's `:free`), so the field is
/// whatever follows the last `:` before the `=`.
fn parse_capability(spec: &str) -> Result<(String, genehub_proto::ModelCapabilities), CliFailure> {
    let invalid = |why: &str| {
        CliFailure::invalid_args(format!(
            "--capability {spec}: {why}; expected <model>:<thinking|context-window|max-tokens|reasoning|efforts|inputs>=<value>"
        ))
    };
    let (head, value) = spec.split_once('=').ok_or_else(|| invalid("missing ="))?;
    let (model, field) = head
        .rsplit_once(':')
        .ok_or_else(|| invalid("missing <model>:"))?;
    if model.is_empty() {
        return Err(invalid("empty model"));
    }
    let number = || value.parse::<u64>().map_err(|_| invalid("not a number"));
    let list = || -> Vec<String> {
        value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty() && *item != "text")
            .map(str::to_string)
            .collect()
    };
    let mut caps = genehub_proto::ModelCapabilities::default();
    match field {
        "thinking" => caps.thinking = Some(value.to_string()),
        "context-window" | "contextWindow" => caps.context_window = Some(number()?),
        "max-tokens" | "maxTokens" => caps.max_tokens = Some(number()?),
        "reasoning" => caps.reasoning = Some(value.parse().map_err(|_| invalid("not true/false"))?),
        "efforts" => caps.efforts = Some(list()),
        "inputs" => caps.inputs = Some(list()),
        _ => return Err(invalid("unknown field")),
    }
    Ok((model.to_string(), caps))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn capability_flags_become_one_entry_per_model() {
        let alias = super::super::generic::command_metadata("provider.configure").unwrap();
        let request = alias
            .parse_alias(
                "provider.configure",
                &args(&[
                    "aiclick",
                    "--session",
                    "s",
                    "--action",
                    "a",
                    "--base-url",
                    "https://gateway.example",
                    "--dialect",
                    "anthropic",
                    "--label",
                    "AI",
                    "--capability",
                    "claude-opus-5-5:thinking=adaptive",
                    "--capability",
                    "claude-opus-5-5:context-window=200000",
                    "--capability",
                    "vendor/model:free:inputs=text,image",
                ]),
            )
            .unwrap();
        let caps: std::collections::BTreeMap<String, genehub_proto::ModelCapabilities> =
            serde_json::from_value(request["draft"]["modelCapabilities"].clone())
                .unwrap();
        assert_eq!(
            caps["claude-opus-5-5"].thinking.as_deref(),
            Some("adaptive")
        );
        assert_eq!(caps["claude-opus-5-5"].context_window, Some(200_000));
        assert_eq!(
            caps["vendor/model:free"].inputs,
            Some(vec!["image".to_string()])
        );
    }

    #[test]
    fn a_malformed_capability_is_an_argument_error() {
        for bad in [
            "opus",
            "opus:thinking",
            "opus:colour=red",
            "opus:max-tokens=lots",
            ":thinking=none",
        ] {
            assert!(parse_capability(bad).is_err(), "{bad} accepted");
        }
    }
}
