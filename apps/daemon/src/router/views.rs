use std::path::Path;

use genehub_proto::{
    CallerAuthority, DirectoryListing, ErrorCode, LogEntry, LogTail, ProtocolError,
    SpeechContextPack, SupportDiagnostics,
};
use serde::Deserialize;
use serde_json::Value;

use super::{agent_error, error_code_name, hub_status, protocol_failure, remote_status};
use crate::{authz::Principal, state::Shared};
use std::collections::BTreeMap;

macro_rules! handlers {
    ($($scope:literal => ($query:ty, $handler:ident, $key:literal, $bulk:literal);)+) => {
        pub(crate) async fn snapshot(
            state: &Shared, caller: &Principal, scope: &str, query: Option<Value>,
        ) -> Result<BTreeMap<String, Value>, ProtocolError> {
            let query = query.unwrap_or_default();
            let (key, result) = match scope {
                $($scope => {
                    let query: $query = serde_json::from_value(query).map_err(|_| ProtocolError {
                        code: ErrorCode::BadRequest,
                        message: "invalid view query".into(),
                    })?;
                    ($key, serde_json::to_value($handler(state, caller, query).await?))
                },)+
                _ => unreachable!("native views use the same registration for lookup and dispatch"),
            };
            Ok(BTreeMap::from([(key.into(), result.map_err(|error| ProtocolError {
                code: ErrorCode::Internal, message: error.to_string(),
            })?)]))
        }
    };
}
genehub_proto::native_sync_views!(handlers);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentLogQuery {
    agent_id: String,
    lines: Option<u32>,
}

async fn agent_logs(
    state: &Shared,
    _caller: &Principal,
    query: AgentLogQuery,
) -> Result<Vec<String>, ProtocolError> {
    state
        .registry
        .logs(
            &query.agent_id,
            query.lines.unwrap_or(200).clamp(1, 500) as usize,
        )
        .map_err(|error| agent_error(state, &query.agent_id, error))
}

async fn caller_authority(
    _state: &Shared,
    caller: &Principal,
    (): (),
) -> Result<CallerAuthority, ProtocolError> {
    Ok(caller.authority())
}

async fn diagnostics(
    state: &Shared,
    _caller: &Principal,
    (): (),
) -> Result<SupportDiagnostics, ProtocolError> {
    Ok(state.diagnostics.snapshot(
        &state.version,
        &hub_status(state).await,
        &remote_status(state).await,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogQuery {
    name: Option<String>,
}

async fn log_tail(
    state: &Shared,
    _caller: &Principal,
    query: LogQuery,
) -> Result<LogTail, ProtocolError> {
    let dir = state.paths.logs_dir();
    let name = query.name.unwrap_or_else(|| "daemon.log".to_string());
    let text = crate::logs::tail(&dir, &name, crate::logs::DEFAULT_TAIL_BYTES)
        .map_err(protocol_failure)?;
    Ok(LogTail {
        path: dir.join(&name).display().to_string(),
        name,
        text,
        files: crate::logs::list(&dir)
            .into_iter()
            .map(|(name, bytes)| LogEntry { name, bytes })
            .collect(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryQuery {
    path: Option<String>,
}

async fn directory_list(
    state: &Shared,
    _caller: &Principal,
    query: DirectoryQuery,
) -> Result<DirectoryListing, ProtocolError> {
    let result = crate::workspace::list_directory(query.path.as_deref().map(Path::new))
        .map_err(protocol_failure);
    let (outcome, code) = match &result {
        Ok(_) => ("ok", None),
        Err(error) => ("error", Some(error_code_name(error.code))),
    };
    state
        .diagnostics
        .record("rpc", "directory.list", outcome, code);
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpeechContextQuery {
    workspace_id: String,
    session_id: Option<String>,
    draft: Option<String>,
}

async fn speech_context(
    state: &Shared,
    _caller: &Principal,
    query: SpeechContextQuery,
) -> Result<SpeechContextPack, ProtocolError> {
    crate::speech::compile_context_for_state(
        state,
        &query.workspace_id,
        query.session_id.as_deref(),
        query.draft.as_deref(),
    )
    .await
    .map_err(protocol_failure)
}
