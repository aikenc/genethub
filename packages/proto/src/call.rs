use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use ts_rs::TS;

use crate::Request;

pub const CALL_METHOD: &str = "call";

/// A call names the subject on the selected source and carries its arguments.
/// Conditional guards and durable operation ids are interpreted by the
/// existing authoritative handler for the named operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export, export_to = "index.ts")]
pub struct Call {
    pub key: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(type = "unknown", optional)]
    pub args: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "unknown", optional)]
    pub if_token: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub op_id: Option<String>,
}

impl Call {
    pub fn new(
        name: String,
        args: Option<Value>,
        if_token: Option<Value>,
        op_id: Option<String>,
    ) -> Self {
        Self {
            key: subject(args.as_ref()),
            name,
            args,
            if_token,
            op_id,
        }
    }

    pub fn encode(request: Request) -> serde_json::Result<Self> {
        let Value::Object(mut encoded) = serde_json::to_value(request)? else {
            return Err(invalid("expected a typed operation"));
        };
        let Some(Value::String(name)) = encoded.remove("type") else {
            return Err(invalid("typed operation has no name"));
        };
        Self::from_payload(&name, encoded.remove("payload"))
    }

    pub fn from_arguments(name: &str, args: Value) -> serde_json::Result<Self> {
        Self::from_payload(name, Some(args))
    }

    fn from_payload(name: &str, mut args: Option<Value>) -> serde_json::Result<Self> {
        let if_token = guard_field(name)
            .and_then(|field| args.as_mut()?.as_object_mut()?.remove(field))
            .filter(|token| !token.is_null());
        let op_id = id_field(name)
            .and_then(|field| args.as_mut()?.as_object_mut()?.remove(field))
            .filter(|id| !id.is_null())
            .map(serde_json::from_value)
            .transpose()?;
        Ok(Self::new(name.into(), args, if_token, op_id))
    }

    pub fn decode(self) -> serde_json::Result<Request> {
        if crate::session_views::view_scope(&self.name).is_some() {
            return Err(invalid("state views use sync"));
        }
        if self.key != subject(self.args.as_ref()) {
            return Err(invalid("call subject does not match its arguments"));
        }
        let mut args = self.args;
        restore(&mut args, guard_field(&self.name), self.if_token)?;
        restore(
            &mut args,
            id_field(&self.name),
            self.op_id.map(Value::String),
        )?;
        decode_request(self.name, args)
    }
}

pub(crate) fn decode_request(name: String, args: Option<Value>) -> serde_json::Result<Request> {
    let mut request = Map::from_iter([("type".into(), Value::String(name))]);
    if let Some(args) = args {
        request.insert("payload".into(), args);
    }
    serde_json::from_value(Value::Object(request))
}

fn subject(args: Option<&Value>) -> String {
    for &(field, kind) in crate::registry::CALL_SUBJECTS {
        if let Some(id) = args
            .and_then(|args| args.get(field))
            .and_then(Value::as_str)
        {
            return json!([kind, id]).to_string();
        }
    }
    "machine".into()
}

fn guard_field(operation: &str) -> Option<&'static str> {
    crate::registry::CALL_GUARDS
        .contains(&operation)
        .then_some("expectedRevision")
}

fn id_field(operation: &str) -> Option<&'static str> {
    crate::registry::CALL_RECEIPTS
        .iter()
        .find_map(|&(name, field)| (name == operation).then_some(field))
}

fn restore(
    args: &mut Option<Value>,
    field: Option<&str>,
    value: Option<Value>,
) -> serde_json::Result<()> {
    let Some((args, field)) = args.as_mut().and_then(Value::as_object_mut).zip(field) else {
        return match (field, value) {
            (_, None) => Ok(()),
            (None, Some(_)) => Err(invalid("operation has no such guard or receipt id")),
            _ => Err(invalid("operation arguments must be an object")),
        };
    };
    if args.contains_key(field) {
        return Err(invalid(
            "operation guard and receipt id belong in the call envelope",
        ));
    }
    if let Some(value) = value {
        args.insert(field.into(), value);
    }
    Ok(())
}

fn invalid(message: &str) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_preserve_bootstrap_null_guards_and_durable_send_ids() {
        for (typed, key) in [
            (json!({"type": "device.invite", "payload": null}), "machine"),
            (json!({"type": "connection.identity"}), "machine"),
            (
                json!({"type": "fileAccess.configure", "payload": {"expectedRevision": "abc", "additionalDirectories": ["/data"]}}),
                "machine",
            ),
            (
                json!({"type": "session.send", "payload": {"sessionId": "s_1", "text": "hello", "messageId": "durable"}}),
                r#"["session","s_1"]"#,
            ),
        ] {
            let request: Request = serde_json::from_value(typed).unwrap();
            let call = Call::encode(request.clone()).unwrap();
            assert_eq!(call.key, key);
            let encoded = serde_json::to_vec(&call).unwrap();
            let decoded = serde_json::from_slice::<Call>(&encoded)
                .unwrap()
                .decode()
                .unwrap();
            assert_eq!(
                serde_json::to_value(decoded).unwrap(),
                serde_json::to_value(request).unwrap()
            );
        }
    }

    #[test]
    fn creation_ids_are_operation_ids_for_both_creation_requests() {
        for payload in [
            json!({"type":"session.create","payload":{"workspaceId":"w","creationId":"once","agentId":"genet"}}),
            json!({"type":"session.create","payload":{"workspaceId":"w","creationId":"once","tags":["code"]}}),
        ] {
            let request: Request = serde_json::from_value(payload).unwrap();
            let call = Call::encode(request.clone()).unwrap();
            assert_eq!(call.op_id.as_deref(), Some("once"));
            assert!(call.args.as_ref().unwrap().get("creationId").is_none());
            assert_eq!(
                serde_json::to_value(call.decode().unwrap()).unwrap(),
                serde_json::to_value(request).unwrap()
            );
        }
    }

    #[test]
    fn subject_mismatch_and_guards_in_the_arguments_are_rejected() {
        for call in [
            json!({"key": "machine", "name": "workspace.rename", "args": {"workspaceId": "other", "name": "new"}}),
            json!({"key": "machine", "name": "fileAccess.configure", "ifToken": "valid", "args": {"expectedRevision": "other", "additionalDirectories": []}}),
        ] {
            assert!(serde_json::from_value::<Call>(call)
                .unwrap()
                .decode()
                .is_err());
        }
    }
}
