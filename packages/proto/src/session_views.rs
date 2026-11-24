//! The business projection of persisted session content onto generic Sync objects.

use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::Reply;

#[derive(serde::Deserialize)]
struct ViewRoutes {
    reads: BTreeMap<String, String>,
    history: Vec<String>,
    call: CallFields,
}

#[derive(serde::Deserialize)]
pub(crate) struct CallFields {
    pub subjects: Vec<(String, String)>,
    pub guards: Vec<String>,
    pub receipts: BTreeMap<String, String>,
}

pub(crate) fn call_fields() -> &'static CallFields {
    &ROUTES.call
}

static ROUTES: std::sync::LazyLock<ViewRoutes> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("view-routes.json")).expect("valid protocol view routes")
});

pub fn is_session_view(scope: &str) -> bool {
    ROUTES.history.iter().any(|name| name == scope)
}

pub fn view_scope(name: &str) -> Option<&str> {
    ROUTES.reads.get(name).map(String::as_str).or_else(|| {
        ROUTES
            .history
            .iter()
            .find(|scope| scope.as_str() == name)
            .map(String::as_str)
    })
}

pub fn is_view_scope(scope: &str) -> bool {
    is_session_view(scope) || ROUTES.reads.values().any(|value| value == scope)
}

pub fn read_request(scope: &str, query: Option<Value>) -> serde_json::Result<crate::Request> {
    let name = if is_session_view(scope) {
        scope
    } else if scope == "processes" && query.is_some() {
        "process.workspaceList"
    } else {
        ROUTES
            .reads
            .iter()
            .find(|(_, view)| view.as_str() == scope)
            .map(|(name, _)| name.as_str())
            .ok_or_else(invalid_layout)?
    };
    let mut arguments = json!({ "type": name });
    if let Some(query) = &query {
        arguments["payload"] = query.clone();
    }
    let request = serde_json::from_value(arguments)?;
    // The plain query structs rejected extra keys. Use the typed request's
    // serialized fields to keep that check without a second argument schema.
    if !is_session_view(scope) {
        if let Some(query) = query {
            let typed = serde_json::to_value(&request)?;
            let allowed = typed["payload"].as_object().ok_or_else(invalid_layout)?;
            if !query
                .as_object()
                .is_some_and(|fields| fields.keys().all(|key| allowed.contains_key(key)))
            {
                return Err(invalid_layout());
            }
        }
    }
    Ok(request)
}

pub fn project_reply(reply: Reply) -> serde_json::Result<BTreeMap<String, Value>> {
    let collections: &[(&str, &[&str])] = match &reply {
        Reply::Snapshot(_) => &[("items", &["/id"]), ("rounds", &["/roundId"])],
        Reply::SessionNarrative(_) => &[("items", &["/id"])],
        Reply::SessionRounds(_) => &[("rounds", &["/roundId"])],
        Reply::RoundLayer(_) => &[("trunks", &["/index"])],
        Reply::SessionDrafts(_) | Reply::Agents(_) => &[("", &["/id"])],
        Reply::AgentRequests(_) => &[("", &["/agentId", "/id"])],
        Reply::Processes(_) => &[(
            "",
            &[
                "/workspaceId",
                "/sessionId",
                "/pid",
                "/service/runId",
                "/service/entryPath",
            ],
        )],
        Reply::Devices { .. } => &[("devices", &["/id"])],
        Reply::GitStatus(_) => &[("changes", &["/path", "/staged"])],
        Reply::PreviewAnnotations(_) => &[("annotations", &["/id"])],
        _ => &[],
    };
    let mut result = serde_json::to_value(reply)?;
    let mut rows = BTreeMap::new();
    let mut layout = serde_json::Map::new();
    for (field, identity) in collections {
        let values = if field.is_empty() {
            Some(result["data"].take())
        } else {
            result["data"]
                .as_object_mut()
                .and_then(|data| data.remove(*field))
        };
        let Some(Value::Array(values)) = values else {
            continue;
        };
        let mut order = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let token = if identity.len() == 1 {
                value.pointer(identity[0]).cloned().unwrap_or(Value::Null)
            } else {
                Value::Array(
                    identity
                        .iter()
                        .map(|path| value.pointer(path).cloned().unwrap_or(Value::Null))
                        .collect(),
                )
            };
            // Keep historical payloads intact even when IDs are absent or repeated.
            let key = json!([field, token]).to_string();
            let key = if token.is_null() || rows.contains_key(&key) {
                json!([field, token, index]).to_string()
            } else {
                key
            };
            order.push(Value::String(key.clone()));
            rows.insert(key, value);
        }
        layout.insert((*field).into(), Value::Array(order));
    }
    if !layout.is_empty() {
        rows.insert("layout".into(), Value::Object(layout));
    }
    rows.insert("result".into(), result);
    Ok(rows)
}

pub fn restore_reply(
    mut objects: std::collections::HashMap<String, Value>,
) -> serde_json::Result<Reply> {
    let mut reply = objects.remove("result").ok_or_else(invalid_layout)?;
    if let Some(layout) = objects.remove("layout") {
        let layout: BTreeMap<String, Vec<String>> = serde_json::from_value(layout)?;
        for (field, ids) in layout {
            let values = ids
                .iter()
                .map(|key| objects.remove(key).ok_or_else(invalid_layout))
                .collect::<Result<Vec<_>, _>>()?;
            let data = reply.get_mut("data").ok_or_else(invalid_layout)?;
            if field.is_empty() {
                *data = Value::Array(values);
            } else {
                data.as_object_mut()
                    .ok_or_else(invalid_layout)?
                    .insert(field, Value::Array(values));
            }
        }
    }
    serde_json::from_value(reply)
}

fn invalid_layout() -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom("invalid session view layout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reads_are_not_calls() {
        let call = crate::Call::encode(crate::Request::SessionGet {
            session_id: "s1".into(),
            summary_only: None,
            recent_rounds: Some(8),
            before_item_id: None,
        })
        .unwrap();
        assert!(is_session_view(&call.name));
        assert!(call.decode().is_err());
    }

    #[test]
    fn round_pages_keep_items_order_and_pagination_metadata() {
        let round = |id: &str| crate::RoundSummary {
            round_id: id.into(),
            user_item_id: None,
            started_at_ms: 4,
            ended_at_ms: 8,
            outcome: crate::RoundLayerOutcome::Completed,
            trunk_count: 1,
        };
        let reply = Reply::SessionRounds(crate::SessionRoundPage {
            source: crate::SessionReadSource {
                session_id: "s1".into(),
                through_round_id: None,
                digest: "body-revision".into(),
                untrusted: false,
            },
            rounds: vec![round("r2"), round("r10")],
            next_cursor: Some("previous".into()),
        });
        let objects = project_reply(reply.clone()).unwrap();
        assert_eq!(objects.len(), 4);
        assert_eq!(
            objects["layout"]["rounds"],
            json!([r#"["rounds","r2"]"#, r#"["rounds","r10"]"#])
        );
        assert_eq!(restore_reply(objects.into_iter().collect()).unwrap(), reply);
    }
}
