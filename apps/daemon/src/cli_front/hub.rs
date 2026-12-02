//! Local Hub enrollment and transfer commands.

use std::time::Duration;

use crate::channel;
use genehub_proto::{HubClaim, HubStatus, SyncBatch, SyncOp};

use super::rpc::{Rpc, RpcError, JSON_CODEC};
use super::{fail, ok, EXIT_FAILED, EXIT_INVALID_ARGS};
use serde_json::{json, Value};

/// Pairing codes expire on the Hub side in minutes; this is how long the CLI
/// will sit for `--wait` before giving up and telling the caller to retry.
const WAIT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub async fn hub(args: &[String]) -> i32 {
    let Some((verb, tail)) = args.split_first() else {
        return super::usage();
    };
    if verb == "login" {
        return login(tail).await;
    }
    if !tail.is_empty() || !matches!(verb.as_str(), "link" | "status" | "unpair") {
        return super::usage();
    }
    let rpc = match Rpc::connect_or_exit().await {
        Ok(rpc) => rpc,
        Err(code) => return code,
    };
    let output = match verb.as_str() {
        "link" => return link(&rpc).await,
        "status" => rpc.read_object("hub-status", None).await,
        _ => rpc.action::<HubStatus>("hub.unpair", Value::Null).await
            .map(|status| serde_json::to_value(status).unwrap_or_default()),
    };
    output.map_or_else(internal, ok)
}

fn internal(error: impl std::fmt::Display) -> i32 {
    fail("internal", &format!("{error:#}"), EXIT_FAILED)
}

/// Prints the Hub's verification URL for browser approval.
async fn login(args: &[String]) -> i32 {
    let resolve = || {
        let options: LoginOptions = super::generic::command_arguments("hub.login", args)?;
        let hub_url =
            resolve_hub_url(options.hub_url).map_err(super::output::CliFailure::invalid_args)?;
        Ok::<_, super::output::CliFailure>((hub_url, options.name, options.wait))
    };
    let (hub_url, name, wait) = match resolve() {
        Ok(parsed) => parsed,
        Err(error) => return fail("invalid_args", &error.message, EXIT_INVALID_ARGS),
    };
    warn_if_cross_channel(&hub_url);

    let rpc = match Rpc::connect_or_exit().await {
        Ok(rpc) => rpc,
        Err(code) => return code,
    };
    let current = match status(&rpc).await {
        Ok(status) => status,
        Err(error) => return internal(error),
    };

    // Already paired: no-op that returns the current status, so a script can
    // re-run login safely (`genethub-cli.md` §4.1).
    if let HubStatus::Paired { .. } = &current {
        super::emit_stderr("already paired; nothing to do");
        return ok(login_payload(&current, None));
    }

    if matches!(current, HubStatus::Pairing { .. }) {
        super::emit_stderr("pairing already in progress; reusing the open code");
    }
    let status = match ensure_pairing(&rpc, current, &hub_url, name.as_deref()).await {
        Ok(status) => status,
        Err(error) => {
            let message = error.message();
            if message.contains("already paired") {
                return status(&rpc)
                    .await
                    .map_or_else(internal, |status| ok(login_payload(&status, None)));
            }
            return fail(map_hub_error(message), message, EXIT_FAILED);
        }
    };

    let payload = login_payload(&status, None);
    announce_url(
        &payload,
        "open this URL in a browser to approve the machine",
    );

    if wait {
        wait_until_settled(&rpc, status, payload).await
    } else {
        ok(payload)
    }
}

pub(super) async fn status(rpc: &Rpc) -> Result<HubStatus, RpcError> {
    rpc.read_data("hub-status", None).await
}

pub(super) async fn ensure_pairing(
    rpc: &Rpc,
    status: HubStatus,
    hub_url: &str,
    display_name: Option<&str>,
) -> Result<HubStatus, RpcError> {
    if matches!(status, HubStatus::Pairing { .. }) {
        return Ok(status);
    }
    rpc.action("hub.pair", json!({"hubUrl": hub_url, "displayName": display_name})).await
}

async fn link(rpc: &Rpc) -> i32 {
    match rpc.hub_claim().await {
        Ok(result) => {
            let payload = login_payload(&result.status, Some(&result.claim));
            announce_url(&payload, "open this URL on another device");
            ok(payload)
        }
        Err(error) => {
            let message = error.message();
            let code = if message.contains("还没有连到 Hub") {
                "hub_unpaired"
            } else {
                "internal"
            };
            fail(code, message, EXIT_FAILED)
        }
    }
}

fn announce_url(payload: &Value, prompt: &str) {
    if let Some(url) = payload["url"].as_str() {
        super::emit_stderr(format!("{prompt}:\n{url}"));
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LoginOptions {
    hub_url: Option<String>,
    name: Option<String>,
    wait: bool,
}

pub(super) fn resolve_hub_url(explicit: Option<String>) -> Result<String, String> {
    explicit
        .or_else(|| {
            std::env::var(channel::ENV_HUB_URL)
                .ok()
                .filter(|url| !url.trim().is_empty())
        })
        .or_else(|| {
            (!channel::DEFAULT_HUB_URL.is_empty()).then(|| channel::DEFAULT_HUB_URL.to_owned())
        })
        .ok_or_else(|| {
            format!(
                "this is a dev build with no default Hub — pass the address, or set {}",
                channel::ENV_HUB_URL
            )
        })
}

fn warn_if_cross_channel(hub_url: &str) {
    let lower = hub_url.to_ascii_lowercase();
    let looks_beta = lower.contains("relay-beta") || lower.contains("beta.");
    let warning = match channel::CHANNEL {
        "stable" if looks_beta => "stable build pointing at a beta/self-built Hub",
        "beta" if lower.contains("relay.genethub.com") && !looks_beta => {
            "beta build pointing at the stable Hub"
        }
        _ => return,
    };
    super::emit_stderr(format!("warning: {warning} ({hub_url})"));
}

/// Frozen stdout shape for `hub login` / `hub link` (`genethub-cli.md` §4.1).
fn login_payload(status: &HubStatus, claim: Option<&HubClaim>) -> Value {
    let (state, hub_url) = match status {
        HubStatus::Unpaired => ("unpaired", None),
        HubStatus::Pairing { hub_url, .. } => ("pairing", Some(hub_url.as_str())),
        HubStatus::Paired { hub_url, .. } => ("paired", Some(hub_url.as_str())),
        HubStatus::Failed { hub_url, .. } => ("failed", Some(hub_url.as_str())),
    };
    let mut payload = json!({
        "kind": "pair",
        "hubUrl": hub_url,
        "url": null,
        "userCode": null,
        "expiresAt": null,
        "status": state,
    });
    if let Some(claim) = claim {
        payload["kind"] = json!("claim");
        payload["hubUrl"] = json!(hub_url.unwrap_or_default());
        payload["url"] = json!(claim.claim_url);
        payload["expiresAt"] = json!(claim.expires_at);
        payload["recoveryKey"] = json!(claim.recovery_key);
        payload["hub"] = json!(status);
        return payload;
    }
    match status {
        HubStatus::Pairing {
            user_code,
            verification_uri_complete,
            expires_at,
            ..
        } => {
            payload["url"] = json!(verification_uri_complete);
            payload["userCode"] = json!(user_code);
            payload["expiresAt"] = json!(expires_at);
        }
        HubStatus::Paired {
            machine_id, online, ..
        } => {
            payload["machineId"] = json!(machine_id);
            payload["online"] = json!(online);
        }
        HubStatus::Failed { message, .. } => payload["message"] = json!(message),
        HubStatus::Unpaired => {}
    }
    payload
}

async fn wait_until_settled(rpc: &Rpc, mut status: HubStatus, initial: Value) -> i32 {
    let watch = async {
        let (head, mut frames) = rpc.watch_scope("hub-status", None).await?;
        anyhow::ensure!(
            head.metadata["codec"] == JSON_CODEC,
            "invalid hub status response"
        );
        let mut version = None;
        while let Some(batch) = frames.next::<SyncBatch>().await? {
            // Hub status is one object and fits in a single publication.
            anyhow::ensure!(
                batch.complete && batch.base_version == version,
                "invalid hub status version"
            );
            version = Some(batch.version);
            let [SyncOp::Put { key, value }] = batch.ops.as_slice() else {
                anyhow::bail!("hub status object missing");
            };
            anyhow::ensure!(key == "status", "unexpected hub status object");
            status = serde::Deserialize::deserialize(value)?;
            match &status {
                HubStatus::Paired { .. } => return Ok(ok(login_payload(&status, None))),
                HubStatus::Failed { message, .. } => {
                    return Ok(fail("hub_unreachable", message, EXIT_FAILED))
                }
                _ => {}
            }
        }
        anyhow::bail!("the daemon stopped publishing hub status")
    };
    match tokio::time::timeout(WAIT_TIMEOUT, watch).await {
        Ok(Ok(code)) => code,
        Ok(Err(error)) => fail(
            "daemon_unreachable",
            &format!("{error:#}"),
            super::EXIT_UNREACHABLE,
        ),
        Err(_) => match status {
            HubStatus::Pairing { expires_at, .. } => fail(
                "hub_unreachable",
                &format!("pairing timed out (code expires at {expires_at})"),
                EXIT_FAILED,
            ),
            _ => ok(initial),
        },
    }
}

fn map_hub_error(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if ["connect", "timed out", "dns", "hub"]
        .into_iter()
        .any(|term| lower.contains(term))
    {
        "hub_unreachable"
    } else {
        "internal"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn login_and_claim_keep_their_public_payloads() {
        let pairing = HubStatus::Pairing {
            hub_url: "https://hub.invalid".into(),
            user_code: "ABCD".into(),
            verification_uri: "https://hub.invalid/pair".into(),
            verification_uri_complete: "https://hub.invalid/pair?code=ABCD".into(),
            expires_at: "expiry".into(),
            pair_proof: "proof excluded from pair output".into(),
        };
        let paired = HubStatus::Paired {
            hub_url: "https://hub.invalid".into(),
            machine_id: "m-1".into(),
            online: false,
        };
        let failed = HubStatus::Failed {
            hub_url: "https://hub.invalid".into(),
            message: "Hub never confirmed the code".into(),
        };
        for (status, projection) in [
            (
                HubStatus::Unpaired,
                json!({
                    "kind":"pair","hubUrl":null,"url":null,"userCode":null,"expiresAt":null,"status":"unpaired"
                }),
            ),
            (
                pairing,
                json!({
                    "kind":"pair","hubUrl":"https://hub.invalid","url":"https://hub.invalid/pair?code=ABCD",
                    "userCode":"ABCD","expiresAt":"expiry","status":"pairing"
                }),
            ),
            (
                paired,
                json!({
                    "kind":"pair","hubUrl":"https://hub.invalid","url":null,"userCode":null,"expiresAt":null,
                    "status":"paired","machineId":"m-1","online":false
                }),
            ),
            (
                failed,
                json!({
                    "kind":"pair","hubUrl":"https://hub.invalid","url":null,"userCode":null,"expiresAt":null,
                    "status":"failed","message":"Hub never confirmed the code"
                }),
            ),
        ] {
            assert_eq!(login_payload(&status, None), projection);
            let claim = HubClaim {
                claim_url: "https://hub.invalid/claim".into(),
                recovery_key: None,
                expires_at: "claim expiry".into(),
            };
            assert_eq!(
                login_payload(&status, Some(&claim)),
                json!({
                    "kind":"claim","hubUrl":projection["hubUrl"].as_str().unwrap_or_default(),
                    "url":"https://hub.invalid/claim","userCode":null,"expiresAt":"claim expiry",
                    "status":projection["status"],"recoveryKey":null,"hub":status
                })
            );
        }
    }
}
