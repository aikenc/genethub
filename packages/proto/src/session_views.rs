//! The business projection of persisted session content onto generic Sync objects.

use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::Reply;

pub fn is_session_view(scope: &str) -> bool {
    matches!(
        scope,
        "session.get"
            | "session.drafts"
            | "session.previewAnnotations.get"
            | "session.components"
            | "session.inspect"
            | "session.narrative"
            | "session.rounds"
            | "session.context"
            | "round.trunk.list"
            | "round.trunk.get"
            | "round.trunk.batchGet"
    )
}

pub fn session_view_reply(reply: Reply) -> serde_json::Result<BTreeMap<String, Value>> {
    let collections: &[(&str, &str)] = match &reply {
        Reply::Snapshot(_) => &[("items", "id"), ("rounds", "roundId")],
        Reply::SessionNarrative(_) => &[("items", "id")],
        Reply::SessionRounds(_) => &[("rounds", "roundId")],
        Reply::RoundLayer(_) => &[("trunks", "index")],
        Reply::SessionDrafts(_) => &[("drafts", "id")],
        Reply::PreviewAnnotations(_) => &[("annotations", "id")],
        _ => &[],
    };
    let drafts = matches!(reply, Reply::SessionDrafts(_));
    let mut result = serde_json::to_value(reply)?;
    if drafts {
        let values = result["data"].take();
        result["data"] = json!({ "drafts": values });
    }
    let mut rows = BTreeMap::new();
    let mut layout = serde_json::Map::new();
    for (field, identity) in collections {
        let Some(Value::Array(values)) = result["data"]
            .as_object_mut()
            .and_then(|data| data.remove(*field))
        else {
            continue;
        };
        let mut order = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let key = json!([field, value[identity]]).to_string();
            // Keep historical payloads intact even if legacy input used duplicate
            // or missing IDs, while retaining stable keys for normal objects.
            let key = if value[identity].is_null() || rows.contains_key(&key) {
                json!([field, value[identity], index]).to_string()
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

pub fn decode_session_view(
    mut objects: std::collections::HashMap<String, Value>,
) -> serde_json::Result<Reply> {
    let mut reply = objects.remove("result").ok_or_else(invalid_layout)?;
    if let Some(layout) = objects.remove("layout") {
        let layout: BTreeMap<String, Vec<String>> = serde_json::from_value(layout)?;
        let data = reply
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or_else(invalid_layout)?;
        for (field, ids) in layout {
            let values = ids
                .iter()
                .map(|key| objects.remove(key).ok_or_else(invalid_layout))
                .collect::<Result<Vec<_>, _>>()?;
            data.insert(field, Value::Array(values));
        }
    }
    if reply["type"] == "sessionDrafts" {
        reply["data"] = reply["data"]["drafts"].take();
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
        let objects = session_view_reply(reply.clone()).unwrap();
        assert_eq!(objects.len(), 4);
        assert_eq!(
            objects["layout"]["rounds"],
            json!([r#"["rounds","r2"]"#, r#"["rounds","r10"]"#])
        );
        assert_eq!(
            decode_session_view(objects.into_iter().collect()).unwrap(),
            reply
        );
    }
}
