//! Domain argument mapping for registered AgentSpace changes.
use genehub_proto::AgentSpaceOperation;
use serde_json::{json, Map, Value};

use super::output::CliFailure;

#[derive(Clone, Copy)]
pub(super) enum Change {
    SetComponent,
    RemoveComponent,
    Parent,
    Lifecycle,
}

impl Change {
    pub(super) fn arguments(self, mut args: Map<String, Value>) -> Result<Value, CliFailure> {
        let (plan, digest, action) = ("plan", "planDigest", "actionId");
        let (has_digest, has_action) = (args.contains_key(digest), args.contains_key(action));
        super::generic::validate([
            (
                args.contains_key(plan) && (has_digest || has_action),
                "--plan 不接受 --plan-digest 或 --action-id",
            ),
            (
                has_digest != has_action,
                "AgentSpace apply 必须同时提供 --plan-digest 与 --action-id",
            ),
        ])?;
        let mut text = |field| match args.remove(field) {
            Some(Value::String(value)) => Some(value),
            _ => None,
        };
        let operation = match self {
            Self::SetComponent => AgentSpaceOperation::SetComponent {
                component_id: text("component").expect("registered component argument"),
                role: text("role"),
                enabled: !args.contains_key("disabled"),
            },
            Self::RemoveComponent => AgentSpaceOperation::RemoveComponent {
                component_id: text("component").expect("registered component argument"),
            },
            Self::Parent => {
                let parent_workspace_id = text("parent");
                let detach = args.remove("detach").is_some();
                if parent_workspace_id.is_some() == detach {
                    return Err(CliFailure::invalid_args(if detach {
                        "space parent set 不能同时使用 --parent 与 --detach"
                    } else {
                        "space parent set 需要 --parent <id> 或 --detach"
                    }));
                }
                AgentSpaceOperation::SetParent {
                    parent_workspace_id,
                }
            }
            Self::Lifecycle => AgentSpaceOperation::SetLifecycle {
                lifecycle: text("lifecycle").expect("registered lifecycle argument"),
            },
        };
        if let Some(revision) = args.remove("revision") {
            args.insert("expectedRevision".into(), revision);
        }
        args.remove("disabled");
        args.insert("operation".into(), json!(operation));
        Ok(args.into())
    }
}

#[cfg(test)]
mod tests {
    use super::super::generic::command_metadata;
    use super::*;
    fn parse(args: &[String]) -> Result<Value, CliFailure> {
        let name = super::super::target::canonical(&[&["space".to_owned()], args].concat())
            .ok_or_else(|| CliFailure::invalid_args("usage: genet space"))?;
        command_metadata(&name)
            .ok_or_else(|| CliFailure::invalid_args("usage: genet space"))?
            .parse_alias(&name, &args[2..])
    }

    #[test]
    fn mounting_a_worker_carries_its_role_and_stays_enabled_by_default() {
        let command = parse(&[
            "component".into(),
            "set".into(),
            "--component".into(),
            "worker".into(),
            "--role".into(),
            "coder".into(),
        ])
        .unwrap();

        let operation: AgentSpaceOperation =
            serde_json::from_value(command["operation"].clone()).unwrap();
        assert!(command["expectedRevision"].is_null());
        assert_eq!(
            operation,
            AgentSpaceOperation::SetComponent {
                component_id: "worker".into(),
                enabled: true,
                role: Some("coder".into()),
            }
        );
    }

    #[test]
    fn disabling_a_component_is_stated_rather_than_implied_by_removal() {
        let command = parse(&[
            "component".into(),
            "set".into(),
            "--component".into(),
            "reviewer".into(),
            "--disabled".into(),
            "--revision".into(),
            "4".into(),
        ])
        .unwrap();

        let operation: AgentSpaceOperation =
            serde_json::from_value(command["operation"].clone()).unwrap();
        assert_eq!(command["expectedRevision"], 4);
        assert_eq!(
            operation,
            AgentSpaceOperation::SetComponent {
                component_id: "reviewer".into(),
                enabled: false,
                role: None,
            }
        );
    }

    #[test]
    fn detaching_and_attaching_are_the_same_verb_with_one_answer() {
        let command = parse(&["parent".into(), "set".into(), "--detach".into()]).unwrap();
        let operation: AgentSpaceOperation =
            serde_json::from_value(command["operation"].clone()).unwrap();
        assert_eq!(
            operation,
            AgentSpaceOperation::SetParent {
                parent_workspace_id: None,
            }
        );

        assert!(
            parse(&["parent".into(), "set".into()])
                .unwrap_err()
                .message
                .contains("--parent"),
            "silence must not be read as a request to detach"
        );
        assert!(parse(&[
            "parent".into(),
            "set".into(),
            "--detach".into(),
            "--parent".into(),
            "ws_a".into(),
        ])
        .unwrap_err()
        .message
        .contains("不能同时使用"));
    }

    #[test]
    fn a_component_verb_names_the_component_it_acts_on() {
        assert!(parse(&["component".into(), "set".into()])
            .unwrap_err()
            .message
            .contains("--component"));
        assert!(parse(&["component".into(), "remove".into()])
            .unwrap_err()
            .message
            .contains("--component"));
        assert!(parse(&["component".into()])
            .unwrap_err()
            .message
            .contains("usage:"));
    }

    #[test]
    fn lifecycle_is_never_guessed() {
        assert!(parse(&["lifecycle".into(), "set".into()])
            .unwrap_err()
            .message
            .contains("--lifecycle"));
        let command = parse(&[
            "lifecycle".into(),
            "set".into(),
            "--lifecycle".into(),
            "pooled".into(),
        ])
        .unwrap();
        let operation: AgentSpaceOperation =
            serde_json::from_value(command["operation"].clone()).unwrap();
        assert_eq!(
            operation,
            AgentSpaceOperation::SetLifecycle {
                lifecycle: "pooled".into(),
            }
        );
    }
}
