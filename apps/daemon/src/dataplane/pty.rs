use anyhow::Result;
use genehub_proto::{
    ErrorCode, ExchangeResponseHead, ProtocolError, PtyAttach, PtyFrame, PtyInput,
    MAX_PTY_MESSAGE_BYTES,
};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use super::endpoint::{send_error, PeerServices, ServerStream, StreamInput};
use crate::authz::{Principal, StreamMethod};
use crate::pty::PtyMessage;

pub(super) async fn handle(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let attach: PtyAttach = match serde_json::from_value(stream.head.metadata.clone()) {
        Ok(attach) => attach,
        Err(_) => {
            return send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                "invalid terminal attachment",
            )
            .await
        }
    };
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
                    return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await
                }
            };
            match terminals
                .open(&workspace.root, cols.unwrap_or(80), rows.unwrap_or(24))
                .await
            {
                Ok(terminal) => terminal,
                Err(error) => {
                    return send_error(stream, 400, ErrorCode::BadRequest, error.to_string()).await
                }
            }
        }
        PtyAttach::Resume { pty_id } => match terminals.observe(&pty_id).await {
            Ok(receiver) => (pty_id, receiver),
            Err(error) => {
                return send_error(stream, 404, ErrorCode::NotFound, error.to_string()).await
            }
        },
    };
    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: json!({ "codec": "json-u32be", "ptyId": pty_id }),
            body_length: None,
            error: None,
        })
        .await?;

    let allowed = || {
        services.admission_valid()
            && Principal::of(&services.state, &services.access).permits_stream(StreamMethod::Pty)
    };
    let mut pending = Vec::new();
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
                let mut offset = 0;
                while let Some(prefix) = pending.get(offset..offset + 4) {
                    let size = u32::from_be_bytes(prefix.try_into()?) as usize;
                    anyhow::ensure!(size > 0 && size <= MAX_PTY_MESSAGE_BYTES, "invalid terminal message length");
                    let end = offset + 4 + size;
                    let Some(message) = pending.get(offset + 4..end) else { break; };
                    let input: PtyInput = serde_json::from_slice(message)?;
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
                    offset = end;
                }
                pending.drain(..offset);
                continue;
            }
        };
        stream.write_message(&frame).await?;
    }
    stream.finish().await
}
