use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead, LiveFrame, LiveOpen, Reply, Request};
use serde_json::json;
use tokio::sync::broadcast;

use super::endpoint::{send_error, send_protocol_error, PeerServices, ServerStream};
use crate::authz::{Principal, StreamMethod};
use crate::router::SideEffect;

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream.read_body(8192).await?;
    let open: LiveOpen = match serde_json::from_slice(&body) {
        Ok(open) => open,
        Err(_) => {
            return send_error(stream, 400, ErrorCode::BadRequest, "invalid live scope").await
        }
    };
    let principal = Principal::of(&services.state, &services.access);
    let handled = crate::router::handle(
        &services.state,
        services.access.transport,
        &principal,
        Request::Subscribe {
            session_id: open.session_id,
            since_seq: open.since_seq,
            expand_last_round: open.expand_last_round,
            recent_rounds: open.recent_rounds,
        },
    )
    .await;
    let (snapshot, replayed, reset) = match handled.reply {
        Ok(Reply::Subscribed {
            snapshot,
            replayed,
            reset,
        }) => (snapshot, replayed, reset),
        Ok(_) => anyhow::bail!("live source returned an unexpected checkpoint"),
        Err(error) => return send_protocol_error(stream, error).await,
    };
    let SideEffect::Subscribe { mut receiver, .. } = handled.effect else {
        anyhow::bail!("live source did not open its observer");
    };
    let allowed = || {
        services.admission_valid()
            && Principal::of(&services.state, &services.access).permits_stream(StreamMethod::Live)
    };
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
