//! A provider-specific transaction, not a grant of machine Settings to Agents.
//! Session records contain plans and receipts only. Credentials stay in config.
use std::path::Path;

use anyhow::{anyhow, bail, ensure, Context, Result};
use genehub_proto::{
    PermissionOption, PermissionOptionKind, PermissionOutcome, PermissionRequest,
    PermissionRequestKind, ProviderDraft, ProviderOperationCommand, ProviderOperationReceipt,
    ProviderValidation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::ProviderConfig;
use crate::state::Shared;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    receipt: ProviderOperationReceipt,
    machine: String,
    baseline: String,
    expected: Option<String>,
    decision: Option<bool>,
    #[serde(default)]
    credential_fingerprint: Option<String>,
    presented: bool,
}

fn operation_lock(state: &Shared, path: &Path) -> Result<std::sync::Arc<tokio::sync::Mutex<()>>> {
    let mut locks = state
        .provider_operations
        .lock()
        .map_err(|_| anyhow!("provider operation lock unavailable"))?;
    if locks.len() >= 1024 {
        locks.retain(|_, lock| lock.strong_count() > 0);
        ensure!(
            locks.len() < 1024 || locks.contains_key(path),
            "too many simultaneous provider operations"
        );
    }
    Ok(crate::blocking::shared_entry(
        &mut locks,
        path.to_path_buf(),
    ))
}
fn digest(value: &Option<ProviderConfig>) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}
fn save(path: &Path, record: &Record) -> Result<()> {
    crate::dataplane::file_table::FileTableAdapter(path).replace(record, false)
}
fn load(path: &Path) -> Result<Option<Record>> {
    crate::dataplane::file_table::FileTableAdapter(path).read_bounded(64 * 1024)
}
fn action_id(command: &ProviderOperationCommand) -> &str {
    match command {
        ProviderOperationCommand::Prepare { action_id, .. }
        | ProviderOperationCommand::Submit { action_id, .. }
        | ProviderOperationCommand::Verify { action_id } => action_id,
    }
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn validate(draft: &ProviderDraft) -> Result<()> {
    ensure!(
        valid_id(&draft.provider_id),
        "providerId must be a bounded identifier"
    );
    ensure!(
        !draft.label.trim().is_empty()
            && draft.label.chars().count() <= 120
            && !draft.label.chars().any(char::is_control),
        "provider label is invalid"
    );
    ensure!(draft.base_url.len() <= 2048, "provider address is too long");
    crate::provider::validate_credential_url(&draft.base_url)?;
    ensure!(
        matches!(draft.dialect.as_str(), "openai" | "anthropic"),
        "dialect must be openai or anthropic"
    );
    ensure!(
        draft.models.len() <= 64
            && draft.models.iter().all(|m| !m.trim().is_empty()
                && m.len() <= 200
                && !m.chars().any(char::is_control)),
        "model list is invalid"
    );
    let dialect = if draft.dialect == "anthropic" {
        crate::provider::Dialect::Anthropic
    } else {
        crate::provider::Dialect::OpenAi
    };
    if let Some(capabilities) = &draft.model_capabilities {
        ensure!(
            capabilities.len() <= 64,
            "too many model capability entries"
        );
        for (model, caps) in capabilities {
            ensure!(!caps.is_empty(), "capability entry for {model} is empty");
            crate::capabilities::validate(model, caps, dialect)?;
        }
    }
    Ok(())
}

/// One line per proposed capability, for the Human to read before approving.
fn describe_capabilities(draft: &ProviderDraft) -> String {
    let Some(capabilities) = draft.model_capabilities.as_ref().filter(|c| !c.is_empty()) else {
        return String::new();
    };
    let mut lines = vec!["模型能力（批准后按用户配置保存）：".to_string()];
    for (model, caps) in capabilities {
        let mut parts = Vec::new();
        if let Some(thinking) = &caps.thinking {
            parts.push(format!("思考方式={thinking}"));
        }
        if let Some(window) = caps.context_window {
            parts.push(format!("上下文窗口={window}"));
        }
        if let Some(max) = caps.max_tokens {
            parts.push(format!("最大输出={max}"));
        }
        if let Some(reasoning) = caps.reasoning {
            parts.push(format!("推理={reasoning}"));
        }
        if let Some(efforts) = &caps.efforts {
            parts.push(format!("档位={}", efforts.join("/")));
        }
        if let Some(inputs) = &caps.inputs {
            parts.push(format!(
                "输入={}",
                if inputs.is_empty() {
                    "仅文本".to_string()
                } else {
                    inputs.join("/")
                }
            ));
        }
        if caps.compat.is_some() {
            parts.push("compat".into());
        }
        lines.push(format!("- {model}：{}", parts.join("，")));
    }
    format!("\n{}", lines.join("\n"))
}
fn request(record: &Record) -> PermissionRequest {
    let r = &record.receipt;
    PermissionRequest {
        id: format!("provider-{}", r.action_id),
        kind: PermissionRequestKind::ProviderConfiguration,
        title: format!("配置模型服务：{}", r.draft.label),
        detail: Some(format!(
            "目标：当前连接的机器\nProvider：{}\n协议：{}\n地址：{}\n模型：{}{}\n{}",
            r.draft.provider_id,
            r.draft.dialect,
            r.draft.base_url,
            if r.draft.models.is_empty() {
                "由服务商发现".into()
            } else {
                r.draft.models.join(", ")
            },
            describe_capabilities(&r.draft),
            if r.replaces_endpoint {
                "将更换地址或协议，需要输入新密钥；原密钥不会发送到新地址。"
            } else if r.key_required {
                "需要你输入密钥；密钥直接保存到机器，不进入对话。"
            } else {
                "可沿用当前地址已保存的密钥，或输入新密钥。"
            }
        )),
        tool_call_id: None,
        questions: None,
        options: vec![
            PermissionOption {
                id: "approve".into(),
                label: "保存并验证".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                id: "reject".into(),
                label: "取消配置".into(),
                kind: PermissionOptionKind::Reject,
            },
        ],
    }
}
fn check_owner(state: &Shared, record: &Record, session_id: &str, id: &str) -> Result<()> {
    ensure!(
        record.machine == state.machine.fingerprint(),
        "provider operation belongs to another machine"
    );
    ensure!(
        record.receipt.session_id == session_id && record.receipt.action_id == id,
        "provider operation identity mismatch"
    );
    validate(&record.receipt.draft)
}
async fn configured_provider(state: &Shared, provider: &str) -> Option<ProviderConfig> {
    state
        .config
        .read()
        .await
        .agents
        .providers
        .get(provider)
        .cloned()
}

async fn reconcile(state: &Shared, path: &Path, record: &mut Record) -> Result<()> {
    let interrupted = record.receipt.validation.status == "verifying";
    let applying = record.receipt.state == "applying";
    if applying {
        let current = configured_provider(state, &record.receipt.draft.provider_id).await;
        record.receipt.state = if record.expected.as_deref() == Some(digest(&current)?.as_str()) {
            "saved"
        } else {
            "unknown"
        }
        .into();
        record.receipt.updated_at_ms = crate::session::store::now_ms();
    }
    if interrupted {
        record.receipt.validation.status = "interrupted".into();
        record.receipt.validation.detail = "验证被中断；请显式重新验证，配置不会重复保存".into();
    }
    if applying || interrupted {
        save(path, record)?;
    }
    Ok(())
}
async fn continue_session(state: &Shared, record: &Record) -> Result<()> {
    if !matches!(record.receipt.state.as_str(), "saved" | "rejected") {
        return Ok(());
    }
    let id = format!("provider-{}", record.receipt.action_id);
    // Active stop/close removes the card: it must not recreate the obligation.
    if !state
        .sessions
        .has_provider_request(&record.receipt.session_id, &id)
        .await?
    {
        return Ok(());
    }
    state
        .sessions
        .respond_permission(
            &record.receipt.session_id,
            &id,
            PermissionOutcome::Selected {
                option_id: if record.receipt.state == "saved" {
                    "approve"
                } else {
                    "reject"
                }
                .into(),
            },
            &state.providers().await,
        )
        .await
}

async fn verify_record(state: &Shared, path: &Path, record: &mut Record) -> Result<()> {
    let config = configured_provider(state, &record.receipt.draft.provider_id).await;
    ensure!(
        Some(digest(&config)?) == record.expected,
        "provider changed after this receipt; prepare a fresh operation"
    );
    if record.receipt.validation.status == "ready" {
        return Ok(());
    }
    record.receipt.validation.status = "verifying".into();
    save(path, record)?;
    record.receipt.validation = crate::provider::verify(
        &record.receipt.draft.provider_id,
        &config.unwrap_or_default(),
    )
    .await;
    let current = configured_provider(state, &record.receipt.draft.provider_id).await;
    if Some(digest(&current)?) != record.expected {
        record.receipt.validation = ProviderValidation {
            status: "stale".into(),
            detail: "验证期间配置已改变，请重新准备配置请求".into(),
            model: None,
        };
    }
    record.receipt.updated_at_ms = crate::session::store::now_ms();
    save(path, record)?;
    Ok(())
}

pub(crate) async fn execute(
    state: &Shared,
    session_id: &str,
    command: ProviderOperationCommand,
) -> Result<ProviderOperationReceipt> {
    let id = action_id(&command).to_owned();
    validate_action_id(&id)?;
    advance(state, session_id, &id, Some(command))
        .await?
        .context("provider operation not found")
}

pub(crate) async fn receipt(
    state: &Shared,
    session_id: &str,
    id: &str,
) -> Result<ProviderOperationReceipt> {
    validate_action_id(id)?;
    let path = state
        .sessions
        .provider_operation_path(session_id, id)
        .await?;
    // Atomic replacement makes each saved receipt a complete read, even
    // while a separate operation is verifying or recovering it.
    let record = load(&path)?.context("provider operation not found")?;
    check_owner(state, &record, session_id, id)?;
    Ok(record.receipt)
}

fn validate_action_id(id: &str) -> Result<()> {
    ensure!(
        valid_id(id),
        "actionId must be a stable identifier of at most 96 characters"
    );
    Ok(())
}

// Explicit commands and independently scheduled restart reconciliation
// advance the same durable receipt.
async fn advance(
    state: &Shared,
    session_id: &str,
    id: &str,
    command: Option<ProviderOperationCommand>,
) -> Result<Option<ProviderOperationReceipt>> {
    let path = state
        .sessions
        .provider_operation_path(session_id, id)
        .await?;
    let lock = operation_lock(state, &path)?;
    let _operation = if command.is_some() {
        lock.lock().await
    } else if let Ok(guard) = lock.try_lock() {
        guard
    } else {
        return Ok(None);
    };
    let lock_path = path.with_extension("lock");
    let _writer = crate::locked_file::LockedFile::try_exclusive(&lock_path)?.context(
        "provider operation is active on another daemon; inspect its receipt before retrying",
    )?;
    crate::config::restrict_to_owner(&lock_path)?;
    let mut record = load(&path)?;
    if let Some(record) = &mut record {
        check_owner(state, record, session_id, id)?;
        reconcile(state, &path, record).await?;
    }
    match command {
        Some(ProviderOperationCommand::Prepare { draft, .. }) => {
            validate(&draft)?;
            if let Some(existing) = &record {
                ensure!(
                    existing.receipt.draft == draft,
                    "same actionId cannot change its configuration"
                );
            } else {
                if let Some(parent) = path.parent() {
                    let count = match std::fs::read_dir(parent) {
                        Ok(entries) => entries
                            .filter_map(Result::ok)
                            .filter(|entry| {
                                entry.path().extension().is_some_and(|ext| ext == "json")
                            })
                            .count(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                        Err(e) => return Err(e.into()),
                    };
                    ensure!(
                        count < 64,
                        "this Session already has 64 provider operations"
                    );
                }
                let original = configured_provider(state, &draft.provider_id).await;
                let old = original.clone().unwrap_or_default();
                let resolved = crate::provider::resolve(&draft.provider_id, &old);
                let replaces_endpoint = original.is_some()
                    && (resolved.base_url.as_deref() != Some(draft.base_url.as_str())
                        || resolved.dialect.as_str() != draft.dialect);
                record = Some(Record {
                    receipt: ProviderOperationReceipt {
                        action_id: id.into(),
                        session_id: session_id.into(),
                        draft,
                        state: "pending".into(),
                        key_required: replaces_endpoint
                            || old.api_key.as_deref().is_none_or(str::is_empty),
                        replaces_endpoint,
                        validation: ProviderValidation {
                            status: "unverified".into(),
                            detail: "尚未验证".into(),
                            model: None,
                        },
                        updated_at_ms: crate::session::store::now_ms(),
                    },
                    machine: state.machine.fingerprint(),
                    baseline: digest(&original)?,
                    expected: None,
                    decision: None,
                    credential_fingerprint: None,
                    presented: false,
                });
                save(&path, record.as_ref().expect("created"))?;
            }
            let record = record.as_mut().expect("created");
            if record.receipt.state == "pending" {
                let pending = state
                    .sessions
                    .has_provider_request(session_id, &format!("provider-{id}"))
                    .await?;
                if record.presented && !pending {
                    record.receipt.state = "rejected".into();
                    record.decision = Some(false);
                    save(&path, record)?;
                } else {
                    state
                        .sessions
                        .request_provider_configuration(session_id, request(record))
                        .await?;
                    record.presented = true;
                    save(&path, record)?;
                }
            }
        }
        Some(ProviderOperationCommand::Submit {
            approved, api_key, ..
        }) => {
            ensure!(
                api_key
                    .as_ref()
                    .is_none_or(|key| key.len() <= 16 * 1024 && !key.chars().any(char::is_control)),
                "credential input is invalid"
            );
            let record = record
                .as_mut()
                .ok_or_else(|| anyhow!("provider operation not found"))?;
            if let Some(decision) = record.decision {
                ensure!(
                    decision == approved,
                    "operation already has a different Human decision"
                );
                if let Some(key) = api_key.as_deref().filter(|key| !key.is_empty()) {
                    let offered = format!("{:x}", Sha256::digest(key.as_bytes()));
                    ensure!(record.credential_fingerprint.as_deref() == Some(offered.as_str()), "operation already accepted a different credential; use a fresh actionId for a credential change");
                }

                ensure!(
                    matches!(record.receipt.state.as_str(), "saved" | "rejected"),
                    "operation outcome is uncertain; inspect it, do not repeat the mutation"
                );
            } else {
                ensure!(
                    record.receipt.state == "pending"
                        || (!approved && record.receipt.state == "stale"),
                    "operation is not awaiting confirmation"
                );
                state.sessions.apply_provider_confirmation(session_id, &format!("provider-{id}"), async {
                if !approved {
                    record.decision = Some(false);
                    record.receipt.state = "rejected".into();
                    save(&path, record)?;
                } else {
                    let mut config = state.config.write().await;
                    let original = config
                        .agents
                        .providers
                        .get(&record.receipt.draft.provider_id)
                        .cloned();
                    if digest(&original)? != record.baseline {
                        record.receipt.state = "stale".into();
                        save(&path, record)?;
                        bail!("provider changed after preparation; cancel this request and prepare a fresh actionId");
                    }
                    let mut entry = original.unwrap_or_default();
                    let draft = &record.receipt.draft;
                    if record.receipt.replaces_endpoint {
                        crate::capabilities::retarget(&mut entry);
                    }
                    if let Some(key) = api_key {
                        entry.api_key = (!key.is_empty()).then_some(key);
                    }
                    ensure!(
                        entry.api_key.as_deref().is_some_and(|key| !key.is_empty()),
                        "enter a credential in the workbench to save this configuration"
                    );
                    entry.base_url = Some(draft.base_url.clone());
                    entry.label = Some(draft.label.clone());
                    entry.dialect = Some(draft.dialect.clone());
                    entry.models = draft.models.clone();
                    // Approved by the Human, so these are the user's values now;
                    // fields the draft does not name keep what was there.
                    for (model, caps) in draft.model_capabilities.iter().flatten() {
                        entry
                            .model_capabilities
                            .entry(model.clone())
                            .or_default()
                            .overlay(caps);
                    }
                    record.credential_fingerprint = entry
                        .api_key
                        .as_ref()
                        .map(|key| format!("{:x}", Sha256::digest(key.as_bytes())));
                    record.expected = Some(digest(&Some(entry.clone()))?);
                    record.decision = Some(true);
                    record.receipt.state = "applying".into();
                    save(&path, record)?;
                    // Config lock protects compare + atomic save from every existing settings writer.
                    let mut next = config.clone();
                    next.agents
                        .providers
                        .insert(draft.provider_id.clone(), entry);
                    state.commit_settings(&mut config, next)?;
                    record.receipt.state = "saved".into();
                    record.receipt.updated_at_ms = crate::session::store::now_ms();
                    save(&path, record)?;
                    drop(config);
                }
                Ok(())
                }).await?;
                if approved {
                    verify_record(state, &path, record).await?;
                }
            }
        }
        Some(ProviderOperationCommand::Verify { .. }) => {
            let record = record
                .as_mut()
                .ok_or_else(|| anyhow!("provider operation not found"))?;
            ensure!(
                record.receipt.state == "saved",
                "only a saved operation can be verified"
            );
            verify_record(state, &path, record).await?;
        }
        None => {}
    }
    if let Some(record) = record {
        continue_session(state, &record).await?;
        return Ok(Some(record.receipt));
    }
    Ok(None)
}

pub(crate) async fn recover(state: &Shared, session_id: &str, request_id: &str) -> Result<()> {
    let Some(id) = request_id.strip_prefix("provider-") else {
        return Ok(());
    };
    ensure!(valid_id(id), "invalid provider request identity");
    advance(state, session_id, id, None).await.map(drop)
}
