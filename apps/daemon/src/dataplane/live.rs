use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, LiveFrame, LiveOpen};
use serde_json::json;
use tokio::sync::broadcast;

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
    let (snapshot, replayed, reset, mut receiver) = match services
        .state
        .sessions
        .subscribe_window(
            &open.session_id,
            open.since_seq,
            open.expand_last_round,
            open.recent_rounds,
        )
        .await
    {
        Ok(window) => window,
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

    let checkpoint = snapshot.seq;
    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({"codec": "json-u32be"}),
            body_length: None,
            error: None,
        })
        .await?;
    stream
        .write_message(&LiveFrame::Checkpoint {
            snapshot: Box::new(snapshot),
            replayed,
            reset,
        })
        .await?;
    loop {
        let update = receiver.recv().await;
        if !allowed() {
            break;
        }
        match update {
            Ok(event) if event.seq > checkpoint => {
                stream
                    .write_message(&LiveFrame::Event {
                        event: Box::new(event),
                    })
                    .await?;
            }
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                stream.write_message(&LiveFrame::Gap { missed }).await?;
                break;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    stream.finish().await
}
