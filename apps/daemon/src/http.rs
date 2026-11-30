//! HTTP client used by Hub, updates, providers, and adapters.
//!
//! Native is `reqwest`; the WASI guest gets the same surface over `wasi:http`.
//! Both live in `genet-http` so the agent shares one client with the daemon.

pub use genet_http::*;

use futures_util::StreamExt;

pub(crate) fn has_url_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

pub(crate) fn credential_base_allowed(url: &Url) -> bool {
    !has_url_credentials(url) && url.query().is_none() && url.fragment().is_none()
}

pub(crate) fn has_literal_loopback_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    })
}

/// Exact response bytes within a caller's limit. `None` includes either an
/// oversize declaration or an oversize streamed body.
pub(crate) async fn bounded_body(
    response: Response,
    limit: usize,
) -> Result<Option<Vec<u8>>, Error> {
    if response
        .content_length()
        .is_some_and(|bytes| bytes > limit as u64)
    {
        return Ok(None);
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if chunk.len() > limit - body.len() {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}
