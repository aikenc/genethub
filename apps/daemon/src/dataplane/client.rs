//! Carrier-neutral client half of the current data plane.
//!
//! The browser has the equivalent implementation in `packages/workbench`.  This
//! small Rust half keeps CLI and integration clients on the exact same binary
//! framing, bounded queue and E2EE contract as every other peer.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use genehub_proto::{ExchangeRequestHead, ExchangeResponseHead};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

use super::authenticated_channel::AuthenticatedWriter;
use super::authenticated_channel::{authenticated_channel, Role};
use crate::channel_auth::SessionKey;
use crate::dataplane::endpoint::Carrier;
use crate::dataplane::frame::{Frame, Kind, MAX_PAYLOAD_BYTES};

const COMMAND_QUEUE: usize = 256;
const STREAM_QUEUE: usize = 256;
const MAX_REQUEST_BODY_BYTES: usize = 3 * 1024 * 1024;
const DEFAULT_MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct ExchangeResponse {
    pub head: ExchangeResponseHead,
    pub body: Vec<u8>,
}

struct Call {
    head: ExchangeRequestHead,
    body: Vec<u8>,
    /// `u64`, not `usize`: on wasm32 a `usize` caps a streamed file at 4 GiB.
    maximum_response_bytes: u64,
    target: ResponseTarget,
}

enum ResponseTarget {
    Unary(Option<oneshot::Sender<Result<ExchangeResponse>>>),
    Streaming {
        head: Option<oneshot::Sender<Result<ExchangeResponseHead>>>,
        chunks: mpsc::Sender<ClientChunk>,
        terminal: Option<oneshot::Sender<Result<()>>>,
    },
}

struct Stream {
    request: Vec<u8>,
    request_offset: usize,
    local_sequence: u32,
    receive_budget: Arc<Semaphore>,
    local_finished: bool,
    unfinished_request: bool,
    response_head: Option<ExchangeResponseHead>,
    response: Vec<u8>,
    received_response_bytes: u64,
    maximum_response_bytes: u64,
    remote_sequence: u32,
    target: ResponseTarget,
}

/// Opens independent odd-numbered logical streams on one authenticated peer
/// carrier. Clones share the endpoint but never share a business stream.
#[derive(Clone)]
pub struct ClientEndpoint {
    commands: mpsc::Sender<Call>,
}

struct ClientChunk {
    bytes: Vec<u8>,
    _stream_budget: OwnedSemaphorePermit,
    _endpoint_budget: OwnedSemaphorePermit,
}

pub struct ClientStream {
    head: oneshot::Receiver<Result<ExchangeResponseHead>>,
    chunks: mpsc::Receiver<ClientChunk>,
    terminal: oneshot::Receiver<Result<()>>,
    ended: bool,
}

impl ClientStream {
    pub async fn response_head(&mut self) -> Result<ExchangeResponseHead> {
        (&mut self.head)
            .await
            .map_err(|_| anyhow!("the data endpoint closed before the response head"))?
    }

    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>>> {
        if self.ended {
            return None;
        }
        if let Some(chunk) = self.chunks.recv().await {
            let ClientChunk {
                bytes,
                _stream_budget,
                _endpoint_budget,
            } = chunk;
            drop((_stream_budget, _endpoint_budget));
            return Some(Ok(bytes));
        }
        self.ended = true;
        match (&mut self.terminal).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(Err(error)),
            Err(_) => Some(Err(anyhow!("the data endpoint closed before response FIN"))),
        }
    }
}

impl ClientEndpoint {
    pub fn start(key: SessionKey, carrier: Carrier) -> (Self, tokio::task::JoinHandle<Result<()>>) {
        let admit = !key.principal().starts_with("invite:");
        Self::start_carrier(key, carrier, admit)
    }

    pub(super) fn start_carrier(
        key: SessionKey,
        carrier: Carrier,
        admit: bool,
    ) -> (Self, tokio::task::JoinHandle<Result<()>>) {
        let (commands, receiver) = mpsc::channel(COMMAND_QUEUE);
        let task = tokio::spawn(run(key, carrier, admit, receiver));
        (Self { commands }, task)
    }

    pub async fn exchange(
        &self,
        method: impl Into<String>,
        metadata: Value,
        body: Vec<u8>,
        timeout_ms: Option<u32>,
    ) -> Result<ExchangeResponse> {
        self.exchange_bounded(
            method,
            metadata,
            body,
            timeout_ms,
            DEFAULT_MAX_RESPONSE_BODY_BYTES,
        )
        .await
    }

    pub async fn exchange_bounded(
        &self,
        method: impl Into<String>,
        metadata: Value,
        body: Vec<u8>,
        timeout_ms: Option<u32>,
        maximum_response_bytes: usize,
    ) -> Result<ExchangeResponse> {
        if body.len() > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("exchange request body is too large");
        }
        let method = method.into();
        if method.is_empty() || method.len() > 128 || maximum_response_bytes == 0 {
            anyhow::bail!("invalid exchange bounds");
        }
        let body_length = Some(u64::try_from(body.len())?);
        let (answer, outcome) = oneshot::channel();
        self.commands
            .send(Call {
                head: ExchangeRequestHead {
                    version: genehub_proto::DATA_PLANE_VERSION,
                    method,
                    metadata,
                    body_length,
                    timeout_ms,
                },
                body,
                maximum_response_bytes: u64::try_from(maximum_response_bytes)?,
                target: ResponseTarget::Unary(Some(answer)),
            })
            .await
            .map_err(|_| anyhow!("the data endpoint is closed"))?;
        outcome
            .await
            .map_err(|_| anyhow!("the data endpoint closed before answering"))?
    }

    /// Opens a response stream without coupling transport progress to the
    /// caller's processing loop. Used for events and future large pull APIs.
    pub async fn open_stream(
        &self,
        method: impl Into<String>,
        metadata: Value,
        body: Vec<u8>,
        timeout_ms: Option<u32>,
    ) -> Result<ClientStream> {
        self.open_with_request_end(method.into(), metadata, body, timeout_ms, true)
            .await
    }

    pub(crate) async fn open_unfinished_stream(
        &self,
        method: &str,
        metadata: Value,
        body: Vec<u8>,
    ) -> Result<ClientStream> {
        self.open_with_request_end(method.into(), metadata, body, None, false)
            .await
    }

    async fn open_with_request_end(
        &self,
        method: String,
        metadata: Value,
        body: Vec<u8>,
        timeout_ms: Option<u32>,
        finish: bool,
    ) -> Result<ClientStream> {
        if body.len() > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("exchange request body is too large");
        }
        if method.is_empty() || method.len() > 128 {
            anyhow::bail!("invalid exchange method");
        }
        let (head, head_receiver) = oneshot::channel();
        let (chunks, chunk_receiver) = mpsc::channel(STREAM_QUEUE);
        let (terminal, terminal_receiver) = oneshot::channel();
        self.commands
            .send(Call {
                head: ExchangeRequestHead {
                    version: genehub_proto::DATA_PLANE_VERSION,
                    method,
                    metadata,
                    body_length: finish.then_some(u64::try_from(body.len())?),
                    timeout_ms,
                },
                body,
                maximum_response_bytes: u64::MAX,
                target: ResponseTarget::Streaming {
                    head: Some(head),
                    chunks,
                    terminal: Some(terminal),
                },
            })
            .await
            .map_err(|_| anyhow!("the data endpoint is closed"))?;
        Ok(ClientStream {
            head: head_receiver,
            chunks: chunk_receiver,
            terminal: terminal_receiver,
            ended: false,
        })
    }
}

async fn run(
    key: SessionKey,
    carrier: Carrier,
    admit: bool,
    mut commands: mpsc::Receiver<Call>,
) -> Result<()> {
    let mut streams = HashMap::<u32, Stream>::new();
    let mut next_stream_id = 1u32;
    let receive_budget = Arc::new(Semaphore::new(super::endpoint::RECEIVE_QUEUE_BYTES));
    let (mut reader, mut writer) = if admit {
        super::logical_connection::client(key, carrier).await?
    } else {
        authenticated_channel(key, carrier, Role::Client)
    };

    let outcome = async { loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(mut call) = command else { break Ok(()); };
                if streams.len() >= genehub_proto::MAX_ACTIVE_DATA_STREAMS {
                    call.target.fail("too many logical streams are active");
                    continue;
                }
                let stream_id = next_stream_id;
                next_stream_id = match next_stream_id.checked_add(2) {
                    Some(next) => next,
                    None => {
                        call.target.fail("logical stream identifiers are exhausted");
                        continue;
                    }
                };
                let payload = serde_json::to_vec(&call.head)?;
                if payload.is_empty() || payload.len() > genehub_proto::MAX_EXCHANGE_HEAD_BYTES {
                    call.target.fail("exchange head exceeds its bounded field");
                    continue;
                }
                streams.insert(stream_id, Stream {
                    request: call.body,
                    request_offset: 0,
                    local_sequence: 0,
                    receive_budget: Arc::new(Semaphore::new(MAX_REQUEST_BODY_BYTES)),
                    local_finished: false,
                    unfinished_request: call.head.body_length.is_none(),
                    response_head: None,
                    response: Vec::new(),
                    received_response_bytes: 0,
                    maximum_response_bytes: call.maximum_response_bytes,
                    remote_sequence: 0,
                    target: call.target,
                });
                send(
                    &mut writer,
                    Frame {
                        kind: Kind::Open,
                        stream_id,
                        value: 0,
                        payload,
                    },
                ).await?;
                pump_request(
                    &mut writer,
                    stream_id,
                    streams.get_mut(&stream_id).expect("inserted stream"),
                ).await?;
            }
            plaintext = reader.receive() => {
                let Some(bytes) = plaintext? else { break Ok(()); };
                let frame = Frame::decode(&bytes)?;
                if frame.kind == Kind::Ping {
                    send(
                        &mut writer,
                        Frame { kind: Kind::Pong, ..frame },
                    ).await?;
                    continue;
                }
                if frame.kind == Kind::Pong {
                    continue;
                }
                let Some(mut stream) = streams.remove(&frame.stream_id) else {
                    if frame.kind != Kind::Reset {
                        send_reset(
                            &mut writer,
                            frame.stream_id,
                            crate::dataplane::endpoint::RESET_PROTOCOL,
                        ).await?;
                    }
                    continue;
                };
                let mut keep = true;
                match frame.kind {
                    Kind::Head => {
                        if stream.response_head.is_some()
                            || frame.value != 0
                            || frame.payload.is_empty()
                            || frame.payload.len() > genehub_proto::MAX_EXCHANGE_HEAD_BYTES
                        {
                            anyhow::bail!("invalid exchange response head");
                        }
                        let head: ExchangeResponseHead = serde_json::from_slice(&frame.payload)
                            .context("invalid exchange response head")?;
                        if head.body_length.is_some_and(|length| {
                            length > stream.maximum_response_bytes
                        }) {
                            send_reset(
                                &mut writer,
                                frame.stream_id,
                                crate::dataplane::endpoint::RESET_TOO_LARGE,
                            ).await?;
                            stream.target.fail("exchange response is too large");
                            keep = false;
                        } else {
                            stream.target.accept_head(&head);
                            stream.response_head = Some(head);
                        }
                    }
                    Kind::Data => {
                        let expected = stream.remote_sequence.checked_add(1)
                            .ok_or_else(|| anyhow!("stream sequence exhausted"))?;
                        let next = stream.received_response_bytes.checked_add(frame.payload.len() as u64)
                            .ok_or_else(|| anyhow!("response length overflow"))?;
                        if frame.value != expected || frame.payload.is_empty()
                            || stream.response_head.is_none()
                            || next > stream.maximum_response_bytes
                        {
                            anyhow::bail!("invalid exchange response data");
                        }
                        stream.remote_sequence = expected;
                        stream.received_response_bytes = next;
                        if !stream.target.push(&frame.payload, &stream.receive_budget, &receive_budget) {
                            stream.target.fail("response consumer queue is full");
                            send_reset(
                                &mut writer,
                                frame.stream_id,
                                crate::dataplane::endpoint::RESET_CANCELLED,
                            ).await?;
                            keep = false;
                        } else if stream.target.is_unary() {
                            stream.response.extend_from_slice(&frame.payload);
                        }
                    }
                    Kind::Fin => {
                        if frame.value != 0 || !frame.payload.is_empty() || stream.response_head.is_none() {
                            anyhow::bail!("invalid exchange response FIN");
                        }
                        let head = stream.response_head.take().unwrap();
                        if head.body_length.is_some_and(|length| length != stream.received_response_bytes) {
                            anyhow::bail!("exchange response length does not match its head");
                        }
                        let body = std::mem::take(&mut stream.response);
                        stream.target.finish(head, body);
                        keep = false;
                    }
                    Kind::Reset => {
                        if frame.value == 0 || !frame.payload.is_empty() {
                            anyhow::bail!("invalid logical stream reset");
                        }
                        stream.target.fail(format!("logical stream was reset ({})", frame.value));
                        keep = false;
                    }
                    Kind::Open | Kind::Ping | Kind::Pong => {
                        anyhow::bail!("invalid daemon-to-client stream transition");
                    }
                }
                if keep {
                    pump_request(
                        &mut writer,
                        frame.stream_id,
                        &mut stream,
                    ).await?;
                    streams.insert(frame.stream_id, stream);
                }
            }
        }
    }}.await;

    let message = outcome
        .as_ref()
        .err()
        .map(|error| format!("data endpoint stopped: {error:#}"))
        .unwrap_or_else(|| "the data endpoint closed".into());
    for (_, mut stream) in streams {
        stream.target.fail(message.clone());
    }
    outcome
}

impl ResponseTarget {
    fn is_unary(&self) -> bool {
        matches!(self, Self::Unary(_))
    }

    fn accept_head(&mut self, head: &ExchangeResponseHead) {
        if let Self::Streaming { head: sender, .. } = self {
            if let Some(sender) = sender.take() {
                let _ = sender.send(Ok(head.clone()));
            }
        }
    }

    fn push(
        &self,
        bytes: &[u8],
        stream_budget: &Arc<Semaphore>,
        endpoint_budget: &Arc<Semaphore>,
    ) -> bool {
        match self {
            Self::Unary(_) => true,
            Self::Streaming { chunks, .. } => {
                let Ok(stream_permit) = stream_budget
                    .clone()
                    .try_acquire_many_owned(bytes.len() as u32)
                else {
                    return false;
                };
                let Ok(endpoint_permit) = endpoint_budget
                    .clone()
                    .try_acquire_many_owned(bytes.len() as u32)
                else {
                    return false;
                };
                chunks
                    .try_send(ClientChunk {
                        bytes: bytes.to_vec(),
                        _stream_budget: stream_permit,
                        _endpoint_budget: endpoint_permit,
                    })
                    .is_ok()
            }
        }
    }

    fn finish(&mut self, head: ExchangeResponseHead, body: Vec<u8>) {
        match self {
            Self::Unary(answer) => {
                if let Some(answer) = answer.take() {
                    let _ = answer.send(Ok(ExchangeResponse { head, body }));
                }
            }
            Self::Streaming { terminal, .. } => {
                if let Some(done) = terminal.take() {
                    let _ = done.send(Ok(()));
                }
            }
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        match self {
            Self::Unary(answer) => {
                if let Some(answer) = answer.take() {
                    let _ = answer.send(Err(anyhow!(message)));
                }
            }
            Self::Streaming { head, terminal, .. } => {
                if let Some(head) = head.take() {
                    let _ = head.send(Err(anyhow!(message.clone())));
                }
                if let Some(done) = terminal.take() {
                    let _ = done.send(Err(anyhow!(message)));
                }
            }
        }
    }
}

async fn pump_request(
    writer: &mut AuthenticatedWriter,
    stream_id: u32,
    stream: &mut Stream,
) -> Result<()> {
    while stream.request_offset < stream.request.len() {
        let length = (stream.request.len() - stream.request_offset).min(MAX_PAYLOAD_BYTES);
        stream.local_sequence = stream
            .local_sequence
            .checked_add(1)
            .ok_or_else(|| anyhow!("stream sequence exhausted"))?;
        send(
            writer,
            Frame {
                kind: Kind::Data,
                stream_id,
                value: stream.local_sequence,
                payload: stream.request[stream.request_offset..stream.request_offset + length]
                    .to_vec(),
            },
        )
        .await?;
        stream.request_offset += length;
    }
    if stream.request_offset == stream.request.len()
        && !stream.local_finished
        && !stream.unfinished_request
    {
        stream.local_finished = true;
        send(
            writer,
            Frame {
                kind: Kind::Fin,
                stream_id,
                value: 0,
                payload: Vec::new(),
            },
        )
        .await?;
    }
    Ok(())
}

async fn send_reset(writer: &mut AuthenticatedWriter, stream_id: u32, code: u32) -> Result<()> {
    send(
        writer,
        Frame {
            kind: Kind::Reset,
            stream_id,
            value: code,
            payload: Vec::new(),
        },
    )
    .await
}

async fn send(writer: &mut AuthenticatedWriter, frame: Frame) -> Result<()> {
    writer.send(&frame.encode()?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_chunk_queue_cannot_hide_its_terminal_error() {
        let (chunks, receiver) = mpsc::channel(1);
        let (terminal, outcome) = oneshot::channel();
        let mut target = ResponseTarget::Streaming {
            head: None,
            chunks,
            terminal: Some(terminal),
        };
        let local = Arc::new(Semaphore::new(16));
        let shared = Arc::new(Semaphore::new(16));
        assert!(target.push(&[1; 8], &local, &shared));
        assert!(!target.push(&[2; 8], &local, &shared));
        target.fail("consumer queue is full");
        drop(target);
        let (_, head) = oneshot::channel();
        let mut stream = ClientStream {
            head,
            chunks: receiver,
            terminal: outcome,
            ended: false,
        };
        assert_eq!(stream.next_chunk().await.unwrap().unwrap(), vec![1; 8]);
        assert_eq!(shared.available_permits(), 16);
        assert!(stream
            .next_chunk()
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("consumer queue is full"));
        assert!(stream.next_chunk().await.is_none());
    }
}
