//! AgentSpace composition commands exposed through the same production
//! `genet` CLI every Agent session receives.
//!
//! These are the typed verbs a PM's Skill calls. Deliberately mechanical:
//! the daemon owns the invariants, and the methodology for *when* to mount a
//! component or grow a subteam belongs in the project's own Skill assets, not
//! in this parser.

use genehub_proto::{AgentSpaceOperation, WorkspaceInfo};
use serde_json::json;

use super::generic::command_arguments;
use super::output::{self, CliFailure};
use super::project::resolve_workspace;
use super::rpc::Rpc;
use super::target::Selection;
use super::{query, EXIT_OK};

#[derive(Debug)]
enum Command {
    Open {
        root: String,
    },
    Inspect {
        workspace_id: Option<String>,
    },
    Children {
        workspace_id: Option<String>,
    },
    Configure {
        workspace_id: Option<String>,
        revision: Option<u64>,
        operation: AgentSpaceOperation,
        plan: bool,
        plan_digest: Option<String>,
        action_id: Option<String>,
    },
}

pub async fn space(args: &[String], selection: &Selection) -> i32 {
    if selection.machine.is_some() {
        return output::fail(CliFailure::invalid_args(
            "space 命令只在当前根会话所在机器执行，不能使用 --machine",
        ));
    }
    let command = match parse(args) {
        Ok(command) => command,
        Err(error) => return output::fail(error),
    };
    let rpc = match query::connect_selected(selection).await {
        Ok(rpc) => rpc,
        Err(error) => return output::fail(error),
    };
    match execute(&rpc, command).await {
        Ok(code) => code,
        Err(error) => output::fail(error),
    }
}

async fn execute(rpc: &Rpc, command: Command) -> Result<i32, CliFailure> {
    match command {
        Command::Open { root } => {
            let workspace =
                query::open_workspace(rpc, &root, "workspace.open returned the wrong reply")
                    .await?;
            output::succeed("space.open", json!({"workspace": workspace}));
            Ok(EXIT_OK)
        }
        Command::Inspect { workspace_id } => {
            let workspace_id = resolve_workspace(rpc, workspace_id).await?;
            let space = query::require_workspace(rpc, &workspace_id).await?;
            output::succeed(
                "space.inspect",
                json!({
                    "workspaceId": space.id,
                    "name": space.name,
                    // Absent rather than empty: a folder that was never
                    // registered is a neutral filesystem fact, and saying
                    // "revision 0, no components" would read like a decision.
                    "agentSpace": space.agent_space,
                }),
            );
            Ok(EXIT_OK)
        }
        Command::Children { workspace_id } => {
            let workspace_id = resolve_workspace(rpc, workspace_id).await?;
            let children = rpc
                .read_data::<Vec<genehub_proto::WorkspaceInfo>>(
                    "space-children",
                    Some(json!({"workspaceId": workspace_id})),
                )
                .await
                .map_err(query::rpc_error)?;
            output::succeed(
                "space.children",
                json!({
                    "workspaceId": workspace_id,
                    "children": children.iter().map(|child| json!({
                        "workspaceId": child.id,
                        "name": child.name,
                        "agentSpace": child.agent_space,
                    })).collect::<Vec<_>>(),
                }),
            );
            Ok(EXIT_OK)
        }
        Command::Configure {
            workspace_id,
            revision,
            operation,
            plan,
            plan_digest,
            action_id,
        } => {
            let workspace_id = resolve_workspace(rpc, workspace_id).await?;
            let expected_revision = match revision {
                Some(revision) => revision,
                None => query::require_workspace(rpc, &workspace_id)
                    .await?
                    .agent_space
                    .map_or(0, |space| space.revision),
            };
            let mut args = json!({"workspaceId": workspace_id, "expectedRevision": expected_revision, "operation": operation});
            if plan {
                let plan = rpc
                    .read_object("agentSpace.changePlan", Some(args))
                    .await
                    .map_err(query::rpc_error)?;
                return Ok(output::succeed("space.change-plan", plan));
            }
            args["planDigest"] = json!(plan_digest);
            args["actionId"] = json!(action_id);
            let updated: WorkspaceInfo = rpc
                .action("agentSpace.configure", args, "workspace")
                .await
                .map_err(query::rpc_error)?;
            output::succeed(
                "space.configured",
                json!({"workspaceId": updated.id, "agentSpace": updated.agent_space}),
            );
            Ok(EXIT_OK)
        }
    }
}

fn parse(args: &[String]) -> Result<Command, CliFailure> {
    let verb = args.first().map(String::as_str).unwrap_or_default();
    let sub = args.get(1).map(String::as_str).unwrap_or_default();
    let rest = |from: usize| -> &[String] { args.get(from..).unwrap_or_default() };
    match (verb, sub) {
        ("open", root) if args.len() == 2 => {
            let root = crate::guest_paths::inbound_absolute(root)
                .ok_or_else(|| CliFailure::invalid_args("space open requires an absolute directory or code-workspace path"))?;
            Ok(Command::Open { root: root.to_string_lossy().into_owned() })
        }
        ("open", _) => Err(CliFailure::invalid_args("usage: genet space open <absolute-directory-or-code-workspace>")),
        ("inspect" | "children", _) => {
            let values: Values = command_arguments(&format!("space.{verb}"), rest(1))?;
            Ok(if verb == "inspect" {
                Command::Inspect { workspace_id: values.workspace }
            } else {
                Command::Children { workspace_id: values.workspace }
            })
        }
        ("component", "set" | "remove") | ("parent" | "lifecycle", "set") => {
            let name = format!("space.{verb}.{sub}");
            let values: Values = command_arguments(&name, rest(2))?;
            values.validate_change_mode()?;
            let required = |value: Option<String>, field| {
                value.ok_or_else(|| CliFailure::invalid_args(format!("{name} 需要 {field}")))
            };
            let operation = match verb {
                "component" => {
                    let component_id = required(values.component, "--component")?;
                    if sub == "set" {
                        AgentSpaceOperation::SetComponent {
                            component_id, enabled: !values.disabled, role: values.role,
                        }
                    } else {
                        AgentSpaceOperation::RemoveComponent { component_id }
                    }
                }
                "parent" => {
                    if values.parent.is_some() == values.detach {
                        return Err(CliFailure::invalid_args(if values.detach {
                            "space parent set 不能同时使用 --parent 与 --detach"
                        } else {
                            "space parent set 需要 --parent <id> 或 --detach"
                        }));
                    }
                    AgentSpaceOperation::SetParent { parent_workspace_id: values.parent }
                }
                _ => AgentSpaceOperation::SetLifecycle {
                    lifecycle: required(values.lifecycle, "--lifecycle <persistent|pooled|ephemeral>")?,
                },
            };
            Ok(Command::Configure {
                workspace_id: values.workspace,
                revision: values.revision,
                plan: values.plan,
                plan_digest: values.plan_digest,
                action_id: values.action_id,
                operation,
            })
        }
        _ => Err(CliFailure::invalid_args(
            "usage: genet space open <dir>|inspect|children|component set|component remove|parent set|lifecycle set",
        )),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Values {
    workspace: Option<String>,
    component: Option<String>,
    role: Option<String>,
    parent: Option<String>,
    lifecycle: Option<String>,
    plan_digest: Option<String>,
    action_id: Option<String>,
    plan: bool,
    revision: Option<u64>,
    disabled: bool,
    detach: bool,
}

impl Values {
    fn validate_change_mode(&self) -> Result<(), CliFailure> {
        if self.plan && (self.plan_digest.is_some() || self.action_id.is_some()) {
            return Err(CliFailure::invalid_args(
                "--plan 不接受 --plan-digest 或 --action-id",
            ));
        }
        if self.plan_digest.is_some() != self.action_id.is_some() {
            return Err(CliFailure::invalid_args(
                "AgentSpace apply 必须同时提供 --plan-digest 与 --action-id",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let Command::Configure {
            revision,
            operation,
            ..
        } = command
        else {
            panic!("wrong command")
        };
        assert_eq!(revision, None);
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

        let Command::Configure {
            revision,
            operation,
            ..
        } = command
        else {
            panic!("wrong command")
        };
        assert_eq!(revision, Some(4));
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
        let Command::Configure { operation, .. } =
            parse(&["parent".into(), "set".into(), "--detach".into()]).unwrap()
        else {
            panic!("wrong command")
        };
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
        let Command::Configure { operation, .. } = parse(&[
            "lifecycle".into(),
            "set".into(),
            "--lifecycle".into(),
            "pooled".into(),
        ])
        .unwrap() else {
            panic!("wrong command")
        };
        assert_eq!(
            operation,
            AgentSpaceOperation::SetLifecycle {
                lifecycle: "pooled".into(),
            }
        );
    }
}
