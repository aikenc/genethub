use super::{output::CliFailure, query, rpc::Rpc};
use genehub_proto::WorkspaceInfo;
use serde_json::json;

pub(super) fn list_hooks(
    workspace: &WorkspaceInfo,
    _: serde_json::Value,
) -> Result<serde_json::Value, CliFailure> {
    let state = super::local_state().map_err(CliFailure::daemon_unavailable)?;
    Ok(json!(state.hooks.list(
        &workspace.id,
        std::path::Path::new(&workspace.root)
    )))
}

pub(super) async fn resolve_workspace(
    rpc: &Rpc,
    explicit: Option<&str>,
) -> Result<WorkspaceInfo, CliFailure> {
    if let Some(workspace_id) = explicit {
        return query::require_workspace(rpc, workspace_id).await;
    }
    // A Session's AgentSpace identity is stronger than cwd containment. A
    // Coder/Reviewer Space normally mounts the project root as an additional
    // folder, so cwd alone can match several siblings and accidentally choose
    // a child as the project. Walk the caller's ownership tree instead.
    if let crate::authz::Principal::SessionController { session_id, .. } = super::caller_principal()
    {
        let state = super::local_state()
            .map_err(|message| CliFailure::business("projectBindingUnavailable", message, None))?;
        let workspace = state
            .sessions
            .workspace_of(&session_id)
            .await
            .ok_or_else(|| crate::session::manager::SessionMissing(session_id))
            .map_err(|error| {
                CliFailure::business(
                    "projectBindingUnavailable",
                    format!("无法读取当前会话：{error:#}"),
                    None,
                )
            })?;
        let root = state
            .workspaces
            .project_root(&workspace)
            .await
            .map_err(|error| {
                CliFailure::business(
                    "projectBindingUnavailable",
                    format!("无法解析所属项目：{error:#}"),
                    None,
                )
            })?;
        return query::require_workspace(rpc, &root).await;
    }
    let cwd = super::caller_cwd();
    let known = query::list_workspaces(rpc).await?;
    super::place::deepest_containing(&known, &cwd, true)
        .cloned()
        .ok_or_else(|| {
            CliFailure::business(
                "targetNotFound",
                format!(
                    "当前目录 {} 不属于已打开的 Workspace；先在 GeneHub 打开该目录",
                    cwd.display()
                ),
                Some(json!({"cwd": cwd})),
            )
        })
}
