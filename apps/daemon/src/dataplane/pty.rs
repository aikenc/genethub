use anyhow::Result;
use genehub_proto::{
    ErrorCode, ProtocolError, PtyAttach, PtyFrame, PtyInput, MAX_PTY_MESSAGE_BYTES,
};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use super::endpoint::{require_request, PeerServices, ServerStream, StreamInput};
use crate::authz::StreamMethod;
use crate::pty::PtyMessage;

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let attach = require_request!(stream, stream.request_metadata(), _ => {
        "invalid terminal attachment"
    });
    let terminals = &services.state.terminals;
    let (pty_id, mut output) = match attach {
        PtyAttach::Open {
            workspace_id,
            cols,
            rows,
        } => {
            let workspace = match services.state.workspaces.get(&workspace_id).await {
                Ok(workspace) => workspace,
                Err(error) => {
                    return stream
                        .send_error(ErrorCode::NotFound, error.to_string())
                        .await
                }
            };
            match terminals
                .open(&workspace.root, cols.unwrap_or(80), rows.unwrap_or(24))
                .await
            {
                Ok(terminal) => terminal,
                Err(error) => {
                    return stream
                        .send_error(ErrorCode::BadRequest, error.to_string())
                        .await
                }
            }
        }
        PtyAttach::Resume { pty_id } => match terminals.observe(&pty_id).await {
            Ok(receiver) => (pty_id, receiver),
            Err(error) => {
                return stream
                    .send_error(ErrorCode::NotFound, error.to_string())
                    .await
            }
        },
    };
    stream.respond_messages(json!({ "ptyId": pty_id })).await?;

    let allowed = || services.stream_admitted(StreamMethod::Pty);
    let mut pending = bytes::BytesMut::new();
    loop {
        let frame = tokio::select! {
            update = output.recv() => {
                if !allowed() { break; }
                match update {
                    Ok(PtyMessage::Output(data)) => PtyFrame::Output { data },
                    Ok(PtyMessage::Closed(exit_code)) => {
                        stream.write_message(&PtyFrame::Closed { exit_code }).await?;
                        break;
                    }
                    Err(RecvError::Lagged(_)) => PtyFrame::Gap,
                    Err(RecvError::Closed) => break,
                }
            }
            input = stream.next_input() => {
                if !allowed() { break; }
                let StreamInput::Chunk(chunk) = input? else { break; };
                pending.extend_from_slice(&chunk);
                while let Some(input) = super::frame::json_message::<PtyInput>(&mut pending, MAX_PTY_MESSAGE_BYTES, "invalid terminal message length")? {
                    if !allowed() { return stream.finish().await; }
                    let (id, result) = match input {
                        PtyInput::Write { id, data } => (id, terminals.write(&pty_id, &data).await),
                        PtyInput::Resize { id, cols, rows } => (id, terminals.resize(&pty_id, cols, rows).await),
                        PtyInput::Close { id } => {
                            terminals.close(&pty_id).await?;
                            stream.write_message(&PtyFrame::Answer { id, error: None }).await?;
                            return stream.finish().await;
                        }
                    };
                    let error = match result {
                        Ok(()) => None,
                        Err(error) => {
                            let code = if terminals.observe(&pty_id).await.is_err() {
                                ErrorCode::NotFound
                            } else {
                                ErrorCode::BadRequest
                            };
                            Some(ProtocolError { code, message: error.to_string() })
                        }
                    };
                    stream.write_message(&PtyFrame::Answer { id, error }).await?;
                }
                continue;
            }
        };
        stream.write_message(&frame).await?;
    }
    stream.finish().await
}
