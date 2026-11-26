//! Hub commands (`genethub-cli.md` §4.1).
//!
//! These talk to the local daemon over WebSocket and let a headless machine
//! enroll without a tray: `hub login` prints a browser URL; a human opens it
//! elsewhere; `--wait` blocks until the daemon is paired.

use std::time::Duration;

use crate::channel;
use genehub_proto::{HubClaim, HubStatus, SyncBatch, SyncOp, SyncRead, SYNC_METHOD};

use super::rpc::{JsonFrames, Rpc};
use super::{fail, ok, EXIT_FAILED, EXIT_INVALID_ARGS};

/// Pairing codes expire on the Hub side in minutes; this is how long the CLI
/// will sit for `--wait` before giving up and telling the caller to retry.
const WAIT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub async fn hub(args: &[String]) -> i32 {
    let Some(verb) = args.first().map(String::as_str) else {
        return super::usage();
    };
    if verb == "login" {
        return login(&args[1..]).await;
    }
    if args.len() != 1 || !matches!(verb, "status" | "link" | "unpair") {
        return super::usage();
    }
    let rpc = match Rpc::connect_or_exit().await {
        Ok(rpc) => rpc,
        Err(code) => return code,
    };
    if verb == "link" {
        return link(&rpc).await;
    }
    let status = if verb == "status" {
        rpc.read_object("hub-status", None).await
    } else {
        rpc.action::<HubStatus>("hub.unpair", serde_json::Value::Null)
            .await
            .map(|status| serde_json::to_value(status).unwrap_or_default())
    };
    match status {
        Ok(status) => ok(status),
        Err(error) => fail("internal", &format!("{error:#}"), EXIT_FAILED),
    }
}

/// `genet hub login [--hub <url>] [--name <display>] [--wait]`
///
/// Prints a frozen JSON object with `url` = the Hub's
/// `verificationUriComplete` — never assembled by us (`genethub-cli.md` §4.1).
async fn login(args: &[String]) -> i32 {
    let options: LoginOptions = match super::generic::command_arguments("hub.login", args) {
        Ok(options) => options,
        Err(error) => return fail("invalid_args", &error.message, EXIT_INVALID_ARGS),
    };
    let hub_url = match resolve_hub_url(options.hub_url) {
        Ok(url) => url,
        Err(message) => return fail("invalid_args", &message, EXIT_INVALID_ARGS),
    };
    warn_if_cross_channel(&hub_url);

    let rpc = match Rpc::connect_or_exit().await {
        Ok(rpc) => rpc,
        Err(code) => return code,
    };
    let fetch_status = || rpc.read_data::<HubStatus>("hub-status", None);
    let current = match fetch_status().await {
        Ok(status) => status,
        Err(error) => return fail("internal", &format!("{error:#}"), EXIT_FAILED),
    };

    // Already paired: no-op that returns the current status, so a script can
    // re-run login safely (`genethub-cli.md` §4.1).
    if let HubStatus::Paired { .. } = &current {
        super::emit_stderr("already paired; nothing to do");
        return ok(login_payload(&current, None));
    }

    let status = match &current {
        HubStatus::Pairing { .. } => {
            super::emit_stderr("pairing already in progress; reusing the open code");
            current
        }
        _ => match rpc.pair_hub(&hub_url, options.name.as_deref()).await {
            Ok(status) => status,
            Err(error) => {
                let message = error.to_string();
                if message.contains("already paired") {
                    match fetch_status().await {
                        Ok(status) => return ok(login_payload(&status, None)),
                        Err(error) => return fail("internal", &format!("{error:#}"), EXIT_FAILED),
                    }
                }
                let message = bare(&message);
                return fail(map_hub_error(message), message, EXIT_FAILED);
            }
        },
    };

    let payload = login_payload(&status, None);
    if let Some(url) = payload.get("url").and_then(|value| value.as_str()) {
        super::emit_stderr(format!(
            "open this URL in a browser to approve the machine:\n{url}"
        ));
    }

    if !options.wait {
        return ok(payload);
    }

    wait_until_settled(&rpc, status, payload).await
}

async fn link(rpc: &Rpc) -> i32 {
    match rpc.hub_claim().await {
        Ok(result) => {
            let payload = login_payload(&result.status, Some(&result.claim));
            if let Some(url) = payload.get("url").and_then(|value| value.as_str()) {
                super::emit_stderr(format!("open this URL on another device:\n{url}"));
            }
            ok(payload)
        }
        Err(error) => {
            let raw = error.to_string();
            let message = bare(&raw);
            if message.contains("还没有连到 Hub") {
                fail("hub_unpaired", message, EXIT_FAILED)
            } else {
                fail("internal", message, EXIT_FAILED)
            }
        }
    }
}

/// The RPC layer prefixes errors with the daemon's code name ("internal: …").
/// Commands that re-map the error to their own frozen code must not leak that
/// prefix into the message — `hub_unpaired` reading "internal: …" is the
/// contract contradicting itself.
fn bare(message: &str) -> &str {
    match message.split_once(": ") {
        Some((
            "bad_request" | "unauthorized" | "not_found" | "conflict" | "unsupported" | "forbidden"
            | "internal" | "protocol_mismatch",
            rest,
        )) => rest,
        _ => message,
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
    if let Some(url) = explicit {
        return Ok(url);
    }
    if let Ok(url) = std::env::var(channel::ENV_HUB_URL) {
        if !url.trim().is_empty() {
            return Ok(url);
        }
    }
    // A dev build points nowhere on its own: naming an address beats being
    // told "relative URL without a base" three steps later.
    if channel::DEFAULT_HUB_URL.is_empty() {
        return Err(format!(
            "this is a dev build with no default Hub — pass the address, or set {}",
            channel::ENV_HUB_URL
        ));
    }
    Ok(channel::DEFAULT_HUB_URL.to_string())
}

fn warn_if_cross_channel(hub_url: &str) {
    let lower = hub_url.to_ascii_lowercase();
    let looks_beta = lower.contains("relay-beta") || lower.contains("beta.");
    match channel::CHANNEL {
        "stable" if looks_beta => {
            super::emit_stderr(format!(
                "warning: stable build pointing at a beta/self-built Hub ({hub_url})"
            ));
        }
        "beta" if lower.contains("relay.genethub.com") && !looks_beta => {
            super::emit_stderr(format!(
                "warning: beta build pointing at the stable Hub ({hub_url})"
            ));
        }
        _ => {}
    }
}

/// Frozen stdout shape for `hub login` / `hub link` (`genethub-cli.md` §4.1).
fn login_payload(status: &HubStatus, claim: Option<&HubClaim>) -> serde_json::Value {
    let (state, hub_url) = match status {
        HubStatus::Unpaired => ("unpaired", None),
        HubStatus::Pairing { hub_url, .. } => ("pairing", Some(hub_url.as_str())),
        HubStatus::Paired { hub_url, .. } => ("paired", Some(hub_url.as_str())),
        HubStatus::Failed { hub_url, .. } => ("failed", Some(hub_url.as_str())),
    };
    if let Some(claim) = claim {
        return serde_json::json!({
            "kind": "claim",
            "hubUrl": hub_url.unwrap_or_default(),
            "url": claim.claim_url,
            "userCode": null,
            "expiresAt": claim.expires_at,
            "status": state,
            "recoveryKey": claim.recovery_key,
            "hub": status,
        });
    }

    let mut payload = serde_json::json!({
        "kind": "pair",
        "hubUrl": hub_url,
        "url": null,
        "userCode": null,
        "expiresAt": null,
        "status": state,
    });
    match status {
        HubStatus::Pairing {
            user_code,
            verification_uri_complete,
            expires_at,
            ..
        } => {
            payload["url"] = serde_json::json!(verification_uri_complete);
            payload["userCode"] = serde_json::json!(user_code);
            payload["expiresAt"] = serde_json::json!(expires_at);
        }
        HubStatus::Paired {
            machine_id, online, ..
        } => {
            payload["machineId"] = serde_json::json!(machine_id);
            payload["online"] = serde_json::json!(online);
        }
        HubStatus::Failed { message, .. } => payload["message"] = serde_json::json!(message),
        HubStatus::Unpaired => {}
    }
    payload
}

async fn wait_until_settled(rpc: &Rpc, mut status: HubStatus, initial: serde_json::Value) -> i32 {
    let watch = async {
        let read = SyncRead {
            scope: "hub-status".into(),
            query: None,
            watch: true,
            known: None,
            known_items: None,
        };
        let (head, stream) = rpc
            .open_exchange(
                SYNC_METHOD,
                serde_json::Value::Null,
                serde_json::to_vec(&read)?,
            )
            .await?;
        anyhow::ensure!(
            head.metadata["codec"] == "json-u32be",
            "invalid hub status response"
        );
        let mut frames = JsonFrames::new(stream);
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
    if lower.contains("connect")
        || lower.contains("timed out")
        || lower.contains("dns")
        || lower.contains("hub")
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
