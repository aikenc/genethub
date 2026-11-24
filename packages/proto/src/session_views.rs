//! The business projection of persisted session content onto generic Sync objects.

use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn project_rows(data: &mut Value, collections: &[(&str, &[&str])]) -> BTreeMap<String, Value> {
    let mut rows = BTreeMap::new();
    let mut layout = serde_json::Map::new();
    for (field, identity) in collections {
        let values = if field.is_empty() {
            Some(data.take())
        } else {
            data.as_object_mut().and_then(|data| data.remove(*field))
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
    rows
}

pub fn restore_rows(
    mut data: Value,
    mut objects: std::collections::HashMap<String, Value>,
) -> serde_json::Result<Value> {
    let Some(layout) = objects.remove("layout") else {
        return Ok(data);
    };
    let layout: BTreeMap<String, Vec<String>> = serde_json::from_value(layout)?;
    for (field, ids) in layout {
        let values = ids
            .iter()
            .map(|key| objects.remove(key).ok_or_else(invalid_layout))
            .collect::<Result<Vec<_>, _>>()?;
        if field.is_empty() {
            return Ok(Value::Array(values));
        }
        data.as_object_mut()
            .ok_or_else(invalid_layout)?
            .insert(field, Value::Array(values));
    }
    Ok(data)
}

fn invalid_layout() -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom("invalid session view layout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reads_are_not_calls() {
        let args = json!({"sessionId": "s1", "recentRounds": 8});
        for name in [
            "session.get",
            "session.history",
            "session.summary",
            "workspace.list",
            "workspace-list",
        ] {
            assert!(crate::Call::from_arguments(name, args.clone())
                .unwrap()
                .decode()
                .is_err());
        }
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
        let page = crate::SessionRoundPage {
            source: crate::SessionReadSource {
                session_id: "s1".into(),
                through_round_id: None,
                digest: "body-revision".into(),
                untrusted: false,
            },
            rounds: vec![round("r2"), round("r10")],
            next_cursor: Some("previous".into()),
        };
        let expected = serde_json::to_value(page).unwrap();
        let mut metadata = expected.clone();
        let objects = project_rows(&mut metadata, &[("rounds", &["/roundId"])]);
        assert_eq!(objects.len(), 3);
        assert_eq!(
            objects["layout"]["rounds"],
            json!([r#"["rounds","r2"]"#, r#"["rounds","r10"]"#])
        );
        assert_eq!(
            restore_rows(metadata, objects.into_iter().collect()).unwrap(),
            expected
        );
    }
}
