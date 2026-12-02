//! Status-first Desktop navigation; the native shell consumes a directive.

use genehub_proto::HubStatus;
use serde_json::json;
use url::Url;

use crate::channel;

use super::output::{self, CliFailure};
use super::rpc::Rpc;

pub async fn desktop(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("route") => route(&args[1..]).await,
        _ => super::usage(),
    }
}

async fn route(args: &[String]) -> i32 {
    // Startup and re-login both use a one-time claim to establish a WebView session.
    if !args.is_empty() {
        return output::fail(CliFailure::invalid_args(
            "desktop route accepts no arguments",
        ));
    }
    let web_url = channel::WEB_APP_URL;
    if web_url.is_empty() {
        return output::fail(CliFailure::business(
            "unsupportedChannel",
            format!("unknown application channel {}", channel::CHANNEL),
            None,
        ));
    }
    let success = |data| output::succeed("desktop.route", data);
    let hub_url = match super::hub::resolve_hub_url(None) {
        Ok(value) => value,
        Err(_) if channel::CHANNEL == "local" => {
            return success(desktop_directive(web_url.to_owned(), true));
        }
        Err(error) => return output::fail(CliFailure::invalid_args(error)),
    };

    let rpc = match Rpc::connect_or_exit().await {
        Ok(rpc) => rpc,
        Err(code) => return code,
    };
    let internal =
        |error: super::rpc::RpcError| CliFailure::business("internal", format!("{error:#}"), None);
    let directive = async {
        let status = super::hub::status(&rpc).await.map_err(internal)?;
        if let HubStatus::Paired { machine_id, .. } = status {
            // The paired daemon issues a one-use claim to sign in the WebView.
            let workbench = workbench_url(web_url, &machine_id)?;
            let result = rpc.hub_claim().await.map_err(internal)?;
            let navigate = claim_url_with_next(&result.claim.claim_url, &workbench)?;
            return Ok(desktop_directive(navigate, true));
        }
        let pairing = super::hub::ensure_pairing(&rpc, status, &hub_url, None)
            .await
            .map_err(internal)?;
        match pairing {
            HubStatus::Pairing {
                verification_uri_complete,
                pair_proof,
                ..
            } => Ok(desktop_pairing_directive(
                verification_uri_complete,
                pair_proof,
            )),
            other => Err(CliFailure::business(
                "internal",
                format!("unexpected reply for hub.pair: {other:?}"),
                None,
            )),
        }
    }
    .await;
    directive.map_or_else(output::fail, success)
}

fn desktop_directive(navigate: String, complete: bool) -> serde_json::Value {
    json!({
        "navigate": navigate,
        "complete": complete,
        "retryAfterMillis": (!complete).then_some(2_000_u64),
    })
}

/// Include the proof only when the Hub supplies one.
fn desktop_pairing_directive(navigate: String, pair_proof: String) -> serde_json::Value {
    let mut directive = desktop_directive(navigate, false);
    if !pair_proof.is_empty() {
        directive["pairProof"] = json!(pair_proof);
    }
    directive
}

fn workbench_url(base: &str, machine_id: &str) -> Result<String, CliFailure> {
    with_query(base, "workbench", "desktopMachine", machine_id)
}

fn claim_url_with_next(value: &str, workbench: &str) -> Result<String, CliFailure> {
    with_query(value, "claim", "next", workbench)
}

fn with_query(base: &str, kind: &str, key: &str, value: &str) -> Result<String, CliFailure> {
    let mut claim = Url::parse(base).map_err(|error| {
        CliFailure::business("internal", format!("invalid {kind} URL: {error}"), None)
    })?;
    claim.query_pairs_mut().append_pair(key, value);
    Ok(claim.into())
}

#[cfg(test)]
mod tests {
    use super::{claim_url_with_next, desktop_directive, desktop_pairing_directive, workbench_url};

    #[test]
    fn the_pairing_directive_carries_the_proof_only_when_the_hub_issued_one() {
        let with_proof =
            desktop_pairing_directive("https://relay.genethub.com/activate".into(), "prf_1".into());
        assert_eq!(with_proof["pairProof"], "prf_1");
        assert_eq!(with_proof["complete"], false);

        // A Hub that predates the proof gets the same page and no proof, so the
        // shell leaves the human confirm button alone.
        let without =
            desktop_pairing_directive("https://relay.genethub.com/activate".into(), String::new());
        assert_eq!(without.get("pairProof"), None);
    }

    #[test]
    fn desktop_and_hub_navigation_shapes_are_built_in_the_cli() {
        let directive = desktop_directive(
            "https://relay.genethub.com/app?desktopMachine=m1".into(),
            true,
        );
        assert_eq!(
            directive["navigate"],
            "https://relay.genethub.com/app?desktopMachine=m1"
        );
        assert_eq!(directive["complete"], true);
        assert_eq!(
            workbench_url("https://relay.genethub.com/app", "m1").unwrap(),
            "https://relay.genethub.com/app?desktopMachine=m1"
        );
    }

    #[test]
    fn the_startup_navigation_is_a_claim_link_carrying_the_workbench_as_next() {
        // The whole point of the Paired branch: the window lands signed in,
        // then continues to the machine it is running on.
        assert_eq!(
            claim_url_with_next(
                "https://relay.genethub.com/link/tok_1",
                "https://relay.genethub.com/app?desktopMachine=m1",
            )
            .unwrap(),
            "https://relay.genethub.com/link/tok_1?next=https%3A%2F%2Frelay.genethub.com%2Fapp%3FdesktopMachine%3Dm1"
        );
    }
}
