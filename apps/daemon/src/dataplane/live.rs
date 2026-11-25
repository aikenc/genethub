use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, LiveOpen};
use serde_json::json;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::StreamMethod;

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream.read_body(8192).await?;
    let open: LiveOpen = match serde_json::from_slice(&body) {
        Ok(open) => open,
        Err(_) => {
            return send_error(stream, 400, ErrorCode::BadRequest, "invalid live scope").await
        }
    };
    let mut receiver = match services.state.sessions.open_live(&open.session_id).await {
        Ok(events) => events,
        Err(error) => {
            return send_protocol_error(stream, crate::router::protocol_failure(error)).await
        }
    };
    let allowed =
        || services.admission_valid() && services.principal().permits_stream(StreamMethod::Live);
    if !allowed() {
        return send_error(
            stream,
            403,
            ErrorCode::Forbidden,
            "live authorization revoked",
        )
        .await;
    }

    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({"codec": "json-u32be"}),
            body_length: None,
            error: None,
        })
        .await?;
    loop {
        let update = receiver.recv().await;
        if !allowed() {
            break;
        }
        match update {
            Ok(event) => stream.write_message(&event).await?,
            // The ordered stream ends when it cannot deliver a contiguous
            // update. The next connection starts from the synced history.
            Err(_) => break,
        }
    }
    stream.finish().await
}
