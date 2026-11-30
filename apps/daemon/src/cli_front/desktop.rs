//! Status-first Desktop navigation directive.
//!
//! The native shell knows only `{ navigate, complete, retryAfterMillis }`.
//! Hub state, claim links and retry policy stay here so the WebView can
//! change without replacing the Tauri binary.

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
    // No flags: startup and the tray's "重新登录官网" run this same route. The
    // one-use claim link below is not an occasional recovery side effect — it
    // is how the WebView gets a session at all. A bare workbench URL for an
    // already-paired daemon landed the window on the signed-out page whenever
    // the cookie jar was empty (fresh install, expired session), and nothing
    // in the window could fix that itself (fb__Y-nM9ptEeYt).
    if !args.is_empty() {
        return output::fail(CliFailure::invalid_args(
            "desktop route accepts no arguments",
        ));
    }
    let Some(web_url) = channel_web_url() else {
        return output::fail(CliFailure::business(
            "unsupportedChannel",
            format!("unknown application channel {}", channel::CHANNEL),
            None,
        ));
    };
    let hub_url = match super::hub::resolve_hub_url(None) {
        Ok(value) => value,
        Err(_) if channel::CHANNEL == "local" => {
            return output::succeed(
                "desktop.route",
                desktop_directive(web_url.to_owned(), true, None),
            );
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
        let status = rpc.read_data("hub-status", None).await.map_err(internal)?;
        if let HubStatus::Paired { machine_id, .. } = status {
            // The paired daemon issues a one-use claim to sign in the WebView.
            let workbench = workbench_url(web_url, &machine_id)?;
            let result = rpc.hub_claim().await.map_err(internal)?;
            let navigate = claim_url_with_next(&result.claim.claim_url, &workbench)?;
            return Ok(desktop_directive(navigate, true, None));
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
    directive
        .map(|data| output::succeed("desktop.route", data))
        .unwrap_or_else(output::fail)
}

fn channel_web_url() -> Option<&'static str> {
    let stamped = channel::WEB_APP_URL;
    if stamped.is_empty() {
        None
    } else {
        Some(stamped)
    }
}

fn desktop_directive(
    navigate: String,
    complete: bool,
    retry_after_millis: Option<u64>,
) -> serde_json::Value {
    json!({
        "navigate": navigate,
        "complete": complete,
        "retryAfterMillis": retry_after_millis,
    })
}

/// The pairing page, plus the proof the shell may hand to that page.
///
/// The proof rides along in the directive the desktop shell reads from stdout,
/// which is the same boundary as the machine itself: the shell is the only thing
/// that can put it into a local browser. It is left out entirely when the Hub
/// did not issue one, so an older Hub keeps the human confirm button.
fn desktop_pairing_directive(navigate: String, pair_proof: String) -> serde_json::Value {
    let mut directive = desktop_directive(navigate, false, Some(2_000));
    if !pair_proof.is_empty() {
        directive["pairProof"] = json!(pair_proof);
    }
    directive
}

fn workbench_url(base: &str, machine_id: &str) -> Result<String, CliFailure> {
    let mut url = Url::parse(base).map_err(|error| {
        CliFailure::business("internal", format!("invalid workbench URL: {error}"), None)
    })?;
    url.query_pairs_mut()
        .append_pair("desktopMachine", machine_id);
    Ok(url.into())
}

fn claim_url_with_next(value: &str, workbench: &str) -> Result<String, CliFailure> {
    let mut claim = Url::parse(value).map_err(|error| {
        CliFailure::business("internal", format!("invalid claim URL: {error}"), None)
    })?;
    claim.query_pairs_mut().append_pair("next", workbench);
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
            None,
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
