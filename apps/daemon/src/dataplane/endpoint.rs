use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use genehub_proto::{
    ErrorCode, ExchangeRequestHead, ExchangeResponseHead, ProtocolError, ProtocolIdentity,
    TransportKind, CALL_METHOD, WEB_PROTOCOL_VERSION,
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tracing::Instrument;

use super::authenticated_channel::{authenticated_channel, AuthenticatedWriter, Role};
pub use super::authenticated_channel::{carrier_channels, Carrier};
use crate::authz::{Principal, StreamMethod};
use crate::channel_auth::SessionKey;
use crate::dataplane::frame::{encode_message, Frame, Kind, HEADER_BYTES, MAX_PAYLOAD_BYTES};
use crate::router;
use crate::state::Shared;

const WRITER_COMMAND_QUEUE: usize = 1024;
const STREAM_CHUNK_QUEUE: usize = 256;
pub(crate) const SEND_QUEUE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const RECEIVE_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RPC_BODY_BYTES: usize = 3 * 1024 * 1024;

pub const RESET_CANCELLED: u32 = 1;
pub const RESET_PROTOCOL: u32 = 2;
pub const RESET_REFUSED: u32 = 3;
pub const RESET_TOO_LARGE: u32 = 4;
pub const RESET_TIMEOUT: u32 = 5;
pub const RESET_ENDPOINT_CLOSED: u32 = 6;

#[derive(Clone, Copy)]
pub enum CarrierKind {
    WebSocket,
    Fabric,
    Rtc,
    Cli,
}

impl CarrierKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::WebSocket => "websocket",
            Self::Fabric => "fabric",
            Self::Rtc => "rtc",
            Self::Cli => "cli",
        }
    }
}

#[derive(Clone)]
pub struct PeerAccess {
    /// Original authenticated authority, inherited by ephemeral RTC admissions.
    pub principal: String,
    pub(crate) logical_id: Option<String>,
    pub(crate) hosted_authority: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) direct_only: bool,
    pub(crate) authorization_expires_at: Option<std::time::Instant>,
    pub transport: TransportKind,
    pub device_id: Option<String>,
    /// Default placement for a resource-routed full peer; a PreviewShare uses
    /// the same locator with its separately verified preview scope.
    pub workspace_id: Option<String>,
    /// The locator visible to the browser. Hosted routes use a Hub workspace
    /// handle while local routes use the daemon-local id.
    pub workspace_handle: Option<String>,
    pub bootstrap_invite: Option<String>,
}

struct IncomingChunk {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
    _connection_budget: OwnedSemaphorePermit,
}

enum Incoming {
    Chunk(IncomingChunk),
    Fin,
    Reset(u32),
}

struct StreamState {
    diagnostic_id: Option<String>,
    handler: Option<tokio::task::AbortHandle>,
    inbound: mpsc::Sender<Incoming>,
    inbound_budget: Arc<Semaphore>,
    remote_sequence: u32,
    remote_bytes: u64,
    expected_remote_bytes: Option<u64>,
    remote_finished: bool,
}

struct WriterCommand {
    class: super::logical_connection::WriteClass,
    stream_id: u32,
    frame: Frame,
    complete: oneshot::Sender<Result<WriterCompletion>>,
    measured_enqueued_at: Option<Instant>,
    _budget: OwnedSemaphorePermit,
    _count: OwnedSemaphorePermit,
}

#[derive(Default)]
struct WriterCompletion {
    actor_queue_us: u64,
    actor_send_us: u64,
    accepted_at: Option<Instant>,
}

#[derive(Clone)]
struct Writer {
    commands: mpsc::Sender<WriterCommand>,
    budget: Arc<Semaphore>,
    progress: Arc<Semaphore>,
    count: Arc<Semaphore>,
}

/// Optional per-request timings. Only callers investigating a slow transfer
/// pay for per-frame clocks; ordinary business streams use `write` unchanged.
#[derive(Default)]
pub(crate) struct WriteTimings {
    pub(crate) budget_us: u64,
    pub(crate) enqueue_us: u64,
    pub(crate) completion_us: u64,
    pub(crate) actor_queue_us: u64,
    pub(crate) actor_send_us: u64,
    pub(crate) wake_us: u64,
    pub(crate) frames: u64,
}

impl Writer {
    async fn send(&self, frame: Frame) -> Result<()> {
        self.send_inner(frame, None, super::logical_connection::WriteClass::Ordinary)
            .await
    }

    async fn send_inner(
        &self,
        frame: Frame,
        mut timings: Option<&mut WriteTimings>,
        class: super::logical_connection::WriteClass,
    ) -> Result<()> {
        let stream_id = frame.stream_id;
        let (complete, answer) = oneshot::channel();
        let budget = if frame.kind as u8 >= 4 {
            &self.progress
        } else {
            &self.budget
        };
        let began = timings.as_ref().map(|_| Instant::now());
        let budget = budget
            .clone()
            .acquire_many_owned((frame.payload.len() + HEADER_BYTES) as u32)
            .await?;
        if let (Some(timings), Some(began)) = (timings.as_mut(), began) {
            timings.budget_us += began.elapsed().as_micros() as u64;
        }
        let began = timings.as_ref().map(|_| Instant::now());
        let count = self.count.clone().acquire_owned().await?;
        self.commands
            .send(WriterCommand {
                class,
                stream_id,
                frame,
                complete,
                measured_enqueued_at: timings.as_ref().map(|_| Instant::now()),
                _budget: budget,
                _count: count,
            })
            .await
            .map_err(|_| anyhow!("the data-plane writer stopped"))?;
        if let (Some(timings), Some(began)) = (timings.as_mut(), began) {
            timings.enqueue_us += began.elapsed().as_micros() as u64;
        }
        let began = timings.as_ref().map(|_| Instant::now());
        let completion = answer
            .await
            .map_err(|_| anyhow!("the data-plane writer dropped a frame"))??;
        if let (Some(timings), Some(began)) = (timings.as_mut(), began) {
            timings.completion_us += began.elapsed().as_micros() as u64;
            timings.actor_queue_us += completion.actor_queue_us;
            timings.actor_send_us += completion.actor_send_us;
            if let Some(accepted_at) = completion.accepted_at {
                timings.wake_us += accepted_at.elapsed().as_micros() as u64;
            }
        }
        Ok(())
    }

    fn try_send(&self, frame: Frame) -> Result<()> {
        let stream_id = frame.stream_id;
        let (complete, _answer) = oneshot::channel();
        let budget = if frame.kind as u8 >= 4 {
            &self.progress
        } else {
            &self.budget
        };
        let budget = budget
            .clone()
            .try_acquire_many_owned((frame.payload.len() + HEADER_BYTES) as u32)?;
        let count = self.count.clone().try_acquire_owned()?;
        self.commands
            .try_send(WriterCommand {
                class: super::logical_connection::WriteClass::Ordinary,
                stream_id,
                frame,
                complete,
                measured_enqueued_at: None,
                _budget: budget,
                _count: count,
            })
            .map_err(|_| anyhow!("the data-plane writer queue is full"))
    }
}

enum EndpointCommand {
    Retire(u32),
}

pub(crate) struct ServerStream {
    id: u32,
    pub(crate) head: ExchangeRequestHead,
    inbound: mpsc::Receiver<Incoming>,
    writer: Writer,
    commands: mpsc::Sender<EndpointCommand>,
    local_sequence: u32,
    local_bytes: u64,
    expected_local_bytes: Option<u64>,
    response_status: Option<u16>,
    diagnostic_operation: Option<String>,
    local_head_sent: bool,
    local_finished: bool,
}

pub(crate) enum StreamInput {
    Chunk(Vec<u8>),
    Fin,
    Reset(u32),
}

/// End the exchange with the method's bad-request response when decoding fails.
macro_rules! require_request {
    ($stream:ident, $request:expr, $error:pat => $message:expr) => {
        match $request {
            Ok(request) => request,
            Err($error) => return $stream.bad_request($message).await,
        }
    };
}
pub(super) use require_request;

impl ServerStream {
    pub(super) async fn bad_request(&mut self, message: impl Into<String>) -> Result<()> {
        send_error(self, ErrorCode::BadRequest, message).await
    }

    pub(super) fn request_metadata<T: serde::de::DeserializeOwned>(&self) -> serde_json::Result<T> {
        T::deserialize(&self.head.metadata)
    }

    /// Moves one request chunk into the handler and releases local queue custody.
    pub(crate) async fn next_input(&mut self) -> Result<StreamInput> {
        match self.inbound.recv().await {
            Some(Incoming::Chunk(chunk)) => {
                let IncomingChunk {
                    bytes,
                    _permit,
                    _connection_budget,
                } = chunk;
                drop(_connection_budget);
                drop(_permit);
                if self.head.method == CALL_METHOD {
                    tracing::debug!(target: "diagnostic",
                        request_id = diagnostic_id(&self.head.metadata), request_bytes = bytes.len(),
                        "RPC request chunk received");
                }
                Ok(StreamInput::Chunk(bytes))
            }
            Some(Incoming::Fin) => Ok(StreamInput::Fin),
            Some(Incoming::Reset(code)) => Ok(StreamInput::Reset(code)),
            None => anyhow::bail!("peer stream ended before request FIN"),
        }
    }

    pub(crate) async fn read_body(&mut self, maximum: usize) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            match self.next_input().await? {
                StreamInput::Chunk(bytes) => {
                    let next = body
                        .len()
                        .checked_add(bytes.len())
                        .ok_or_else(|| anyhow!("request body length overflow"))?;
                    if next > maximum {
                        self.reset(RESET_TOO_LARGE).await;
                        anyhow::bail!("request body is too large");
                    }
                    body.extend_from_slice(&bytes);
                }
                // The dispatcher validates the advertised length before
                // admitting FIN to this reader.
                StreamInput::Fin => return Ok(body),
                StreamInput::Reset(code) => anyhow::bail!("peer reset stream ({code})"),
            }
        }
    }

    pub(crate) async fn respond_data(
        &mut self,
        status: u16,
        metadata: serde_json::Value,
        body_length: Option<u64>,
    ) -> Result<()> {
        self.respond(&ExchangeResponseHead {
            status,
            metadata,
            body_length,
            error: None,
        })
        .await
    }

    pub(super) async fn respond_messages(&mut self, mut metadata: serde_json::Value) -> Result<()> {
        metadata["codec"] = serde_json::Value::String("json-u32be".into());
        self.respond_data(200, metadata, None).await
    }

    pub(super) async fn send_body(
        &mut self,
        status: u16,
        metadata: serde_json::Value,
        body: &[u8],
    ) -> Result<()> {
        use super::logical_connection::WriteClass;
        self.respond_data(status, metadata, Some(body.len() as u64))
            .await?;
        // Small RPC replies must progress while this same peer's preview is busy.
        let class = if self.head.method == CALL_METHOD
            && body.len() <= genehub_proto::MAX_EXCHANGE_HEAD_BYTES
        {
            WriteClass::Control
        } else {
            WriteClass::Ordinary
        };
        self.write_inner(body, None, class).await?;
        self.finish().await
    }

    async fn respond(&mut self, head: &ExchangeResponseHead) -> Result<()> {
        if self.local_head_sent || self.local_finished {
            anyhow::bail!("response head was already sent");
        }
        if !(100..=599).contains(&head.status)
            || head
                .body_length
                .is_some_and(|length| length > genehub_proto::MAX_FINITE_EXCHANGE_BODY_BYTES as u64)
        {
            anyhow::bail!("response head contains an invalid finite body");
        }
        let payload = serde_json::to_vec(head)?;
        if payload.is_empty() || payload.len() > genehub_proto::MAX_EXCHANGE_HEAD_BYTES {
            anyhow::bail!("response head exceeds its bounded wire field");
        }
        self.writer
            .send(Frame {
                kind: Kind::Head,
                stream_id: self.id,
                value: 0,
                payload,
            })
            .await?;
        self.expected_local_bytes = head.body_length;
        self.response_status = Some(head.status);
        self.local_head_sent = true;
        Ok(())
    }

    pub(crate) async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.write_inner(bytes, None, super::logical_connection::WriteClass::Ordinary)
            .await
    }

    pub(crate) async fn write_measured(
        &mut self,
        bytes: &[u8],
        timings: &mut WriteTimings,
    ) -> Result<()> {
        self.write_inner(
            bytes,
            Some(timings),
            super::logical_connection::WriteClass::Ordinary,
        )
        .await
    }

    async fn write_inner(
        &mut self,
        bytes: &[u8],
        mut timings: Option<&mut WriteTimings>,
        class: super::logical_connection::WriteClass,
    ) -> Result<()> {
        if !self.local_head_sent || self.local_finished {
            anyhow::bail!("response body cannot be written in this stream state");
        }
        let mut offset = 0;
        while offset < bytes.len() {
            let length = (bytes.len() - offset).min(MAX_PAYLOAD_BYTES);
            let next = self
                .local_bytes
                .checked_add(length as u64)
                .ok_or_else(|| anyhow!("response body length overflow"))?;
            if self
                .expected_local_bytes
                .is_some_and(|expected| next > expected)
            {
                anyhow::bail!("response body exceeds the length in its head");
            }
            self.local_sequence = self
                .local_sequence
                .checked_add(1)
                .ok_or_else(|| anyhow!("stream sequence exhausted"))?;
            self.writer
                .send_inner(
                    Frame {
                        kind: Kind::Data,
                        stream_id: self.id,
                        value: self.local_sequence,
                        payload: bytes[offset..offset + length].to_vec(),
                    },
                    timings.as_deref_mut(),
                    class,
                )
                .await?;
            if let Some(timings) = timings.as_mut() {
                timings.frames += 1;
            }
            self.local_bytes = next;
            offset += length;
        }
        Ok(())
    }

    pub(super) async fn write_message<T: serde::Serialize>(&mut self, message: &T) -> Result<()> {
        self.write(&encode_message(message)?).await
    }

    pub(crate) async fn finish(&mut self) -> Result<()> {
        if self.local_finished {
            return Ok(());
        }
        if !self.local_head_sent {
            anyhow::bail!("response stream cannot finish before its head");
        }
        if self
            .expected_local_bytes
            .is_some_and(|expected| expected != self.local_bytes)
        {
            anyhow::bail!("response body length does not match its head");
        }
        self.local_finished = true;
        self.writer
            .send(Frame {
                kind: Kind::Fin,
                stream_id: self.id,
                value: 0,
                payload: Vec::new(),
            })
            .await?;
        let _ = self.commands.send(EndpointCommand::Retire(self.id)).await;
        Ok(())
    }

    async fn reset(&mut self, code: u32) {
        if self.local_finished {
            return;
        }
        self.local_finished = true;
        let _ = self.writer.send(reset_frame(self.id, code)).await;
        let _ = self.commands.send(EndpointCommand::Retire(self.id)).await;
    }
}

pub(crate) struct PeerServices {
    caller: Option<Principal>,
    pub(crate) state: Shared,
    pub(crate) access: PeerAccess,
    pub(crate) carrier_kind: CarrierKind,
}

impl PeerServices {
    pub(super) fn principal(&self) -> Principal {
        self.caller
            .clone()
            .unwrap_or_else(|| Principal::of(&self.state, &self.access))
    }

    fn admission_valid(&self) -> bool {
        if !device_allowed(&self.state, &self.access) {
            return false;
        }
        match &self.access.logical_id {
            Some(id) => self.state.logical_connections.access(id).is_ok(),
            None => super::logical_registry::validate_access(&self.access).is_ok(),
        }
    }

    pub(super) fn stream_admitted(&self, method: StreamMethod) -> bool {
        self.admission_valid() && self.principal().permits_stream(method)
    }

    pub(super) fn require_admission(&self, message: &str) -> Result<(), ProtocolError> {
        self.admission_valid()
            .then_some(())
            .ok_or_else(|| ProtocolError {
                code: ErrorCode::Unauthorized,
                message: message.into(),
            })
    }
}

/// Endpoint state has the physical carrier lifetime. Teardown fences handlers
/// and subscriptions before releasing their queues and authentication owner.
struct PeerRuntime {
    streams: HashMap<u32, StreamState>,
    handlers: JoinSet<()>,
    services: Arc<PeerServices>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl Drop for PeerRuntime {
    fn drop(&mut self) {
        // This also runs when the serve future is cancelled (e.g. RTC teardown),
        // not just on the normal/error return paths below. No await in teardown.
        self.handlers.abort_all();
        self.writer_task.abort();
        if let Some(device_id) = &self.services.access.device_id {
            self.services
                .state
                .devices
                .connection_changed(device_id, false);
        }
    }
}

pub async fn serve(
    state: Shared,
    key: SessionKey,
    access: PeerAccess,
    carrier: Carrier,
    carrier_kind: CarrierKind,
) -> Result<()> {
    // Bootstrap is intentionally non-resumable and retains the same stream
    // engine with physical lifetime; it cannot create registry credentials.
    if access.bootstrap_invite.is_some() {
        let (reader, writer) = authenticated_channel(key, carrier, Role::Server);
        return serve_streams(state, access, reader, writer, carrier_kind, None).await;
    }
    super::logical_connection::serve(state, key, access, carrier, carrier_kind).await
}
pub(crate) fn cli_endpoint(
    state: Shared,
    caller: Principal,
) -> (super::client::ClientEndpoint, tokio::task::JoinHandle<()>) {
    let (incoming, outgoing, server) = carrier_channels();
    let key = crate::channel_auth::derive_key(
        &uuid::Uuid::new_v4().to_string(),
        "in-process-cli",
        "",
        "",
    );
    let (reader, writer) = authenticated_channel(key.clone(), server, Role::Server);
    let access = PeerAccess {
        principal: "in-process-cli".into(),
        logical_id: None,
        hosted_authority: None,
        direct_only: true,
        authorization_expires_at: None,
        transport: TransportKind::Loopback,
        device_id: None,
        workspace_id: None,
        workspace_handle: None,
        bootstrap_invite: None,
    };
    let monitor = tokio::spawn(async move {
        let _ = serve_streams(
            state,
            access,
            reader,
            writer,
            CarrierKind::Cli,
            Some(caller),
        )
        .await;
    });
    let (client, _) = super::client::ClientEndpoint::start_carrier(
        key,
        Carrier {
            inbound: outgoing,
            outbound: incoming,
        },
        false,
    );
    (client, monitor)
}

fn device_allowed(state: &Shared, access: &PeerAccess) -> bool {
    access
        .device_id
        .as_ref()
        .is_none_or(|id| state.devices.authorized(id))
}

pub(crate) async fn serve_streams(
    state: Shared,
    access: PeerAccess,
    mut channel_reader: super::authenticated_channel::AuthenticatedReader,
    channel_writer: AuthenticatedWriter,
    carrier_kind: CarrierKind,
    caller: Option<Principal>,
) -> Result<()> {
    let mut device_changes = state.devices.projection.subscribe();
    if !device_allowed(&state, &access) {
        anyhow::bail!("the peer device was revoked");
    }
    let (writer_tx, writer_rx) = mpsc::channel(WRITER_COMMAND_QUEUE);
    let writer = Writer {
        commands: writer_tx,
        budget: Arc::new(Semaphore::new(SEND_QUEUE_BYTES)),
        progress: Arc::new(Semaphore::new(64 * 1024)),
        count: Arc::new(Semaphore::new(256)),
    };
    let (writer_failed_tx, mut writer_failed) = oneshot::channel();
    let writer_task = tokio::spawn(run_writer(channel_writer, writer_rx, writer_failed_tx));
    let (commands_tx, mut commands) = mpsc::channel::<EndpointCommand>(WRITER_COMMAND_QUEUE);
    let services = Arc::new(PeerServices {
        caller,
        state: state.clone(),
        access: access.clone(),
        carrier_kind,
    });

    if !matches!(carrier_kind, CarrierKind::Cli) {
        state.diagnostics.record(
            "stream",
            "data.endpoint",
            "online",
            Some(carrier_kind.as_str()),
        );
    }
    if let Some(device_id) = &access.device_id {
        state.devices.connection_changed(device_id, true);
    }
    let mut peer = PeerRuntime {
        streams: HashMap::new(),
        handlers: JoinSet::new(),
        services,
        writer_task,
    };

    let receive_budget = Arc::new(Semaphore::new(RECEIVE_QUEUE_BYTES));
    let mut clock = tokio::time::interval(std::time::Duration::from_secs(5));
    // Hosted revocation is already checked by the control-plane monitor.
    // Do not add a whole physical heartbeat period before retiring RTC work.
    // Keep physical probes on their original clock; only admitted Hosted or
    // expiring access needs the shorter authorization check in this same task.
    let mut authorization_clock = tokio::time::interval(std::time::Duration::from_secs(1));
    authorization_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_received = Instant::now();
    let outcome = async {
        loop {
            tokio::select! {
                plaintext = channel_reader.receive() => {
                    let Some(bytes) = plaintext? else { break Ok(()); };
                    last_received = Instant::now();
                    dispatch(
                        Frame::decode(&bytes)?,
                        &receive_budget,
                        &mut peer.streams,
                        &writer,
                        &commands_tx,
                        &peer.services,
                        &mut peer.handlers,
                    )?;
                }
                _ = peer.handlers.join_next(), if !peer.handlers.is_empty() => {}
                command = commands.recv() => {
                    match command {
                        Some(EndpointCommand::Retire(stream_id)) => { peer.streams.remove(&stream_id); }
                        None => break Ok(()),
                    }
                }
                failed = &mut writer_failed => {
                    break Err(failed.unwrap_or_else(|_| anyhow!("data-plane writer stopped")));
                }
                _ = authorization_clock.tick(), if access.hosted_authority.is_some() || access.authorization_expires_at.is_some() => {
                    super::logical_registry::validate_access(&access)?;
                }
                _ = clock.tick(), if !matches!(carrier_kind, CarrierKind::Cli) => {
                    if (!matches!(carrier_kind, CarrierKind::Fabric) || access.bootstrap_invite.is_some()) && last_received.elapsed() >= std::time::Duration::from_secs(15) {
                        break Err(anyhow!("peer heartbeat timed out"));
                    }
                    // Bootstrap has no encrypted admission round trip. Its peer
                    // may still be deriving keys after WELCOME; do not emit an
                    // unsolicited record before its one claim. The idle expiry
                    // above still bounds an abandoned invitation connection.
                    if !matches!(carrier_kind, CarrierKind::Fabric) && access.bootstrap_invite.is_none() {
                        writer.try_send(Frame { kind: Kind::Ping, stream_id: 0, value: 0, payload: Vec::new() })?;
                    }
                }
                changed = device_changes.changed(), if access.device_id.is_some() => {
                    changed?;
                    if !device_allowed(&state, &access) {
                        break Err(anyhow!("the peer device was revoked"));
                    }
                }
            }
        }
    }
    .await;

    tracing::info!(
        event = "data_endpoint_ended",
        logical_id = access.logical_id.as_deref(),
        transport = carrier_kind.as_str(),
        idle_ms = last_received.elapsed().as_millis() as u64,
        outcome = if outcome.is_ok() { "closed" } else { "error" },
        "physical data endpoint ended"
    );
    if let Err(error) = &outcome {
        let message = error.to_string();
        let reason = if message.contains("heartbeat") {
            "heartbeat_timeout"
        } else if message.contains("writer") {
            "writer_failed"
        } else if message.contains("revok") || message.contains("expired") {
            "admission_ended"
        } else {
            "carrier_failed"
        };
        tracing::warn!(
            logical_id = access.logical_id.as_deref(),
            transport = carrier_kind.as_str(),
            reason,
            "data endpoint failed"
        );
        tracing::debug!(%error, "data endpoint failure detail");
    }
    peer.handlers.abort_all();
    while peer.handlers.join_next().await.is_some() {}
    drop(peer);
    state.diagnostics.record(
        "stream",
        "data.endpoint",
        if outcome.is_ok() { "offline" } else { "error" },
        if outcome.is_ok() {
            None
        } else {
            Some("carrier")
        },
    );
    outcome
}

fn reset_frame(stream_id: u32, reason: u32) -> Frame {
    Frame {
        kind: Kind::Reset,
        stream_id,
        value: reason,
        payload: Vec::new(),
    }
}

fn refuse_inbound(
    streams: &mut HashMap<u32, StreamState>,
    writer: &Writer,
    stream_id: u32,
) -> Result<()> {
    if let Some(handler) = streams
        .get(&stream_id)
        .and_then(|stream| stream.handler.as_ref())
    {
        handler.abort();
    }
    streams.remove(&stream_id);
    writer.try_send(reset_frame(stream_id, RESET_REFUSED))
}

fn dispatch(
    frame: Frame,
    receive_budget: &Arc<Semaphore>,
    streams: &mut HashMap<u32, StreamState>,
    writer: &Writer,
    commands: &mpsc::Sender<EndpointCommand>,
    services: &Arc<PeerServices>,
    handlers: &mut JoinSet<()>,
) -> Result<()> {
    if matches!(frame.kind, Kind::Ping) {
        if frame.stream_id != 0 || !frame.payload.is_empty() {
            anyhow::bail!("malformed data-plane ping");
        }
        writer.try_send(Frame {
            kind: Kind::Pong,
            ..frame
        })?;
        return Ok(());
    }
    if matches!(frame.kind, Kind::Pong) {
        return Ok(());
    }

    if matches!(frame.kind, Kind::Open) {
        if frame.stream_id == 0
            || frame.stream_id.is_multiple_of(2)
            || streams.contains_key(&frame.stream_id)
            || streams.len() >= genehub_proto::MAX_ACTIVE_DATA_STREAMS
            || frame.payload.is_empty()
            || frame.payload.len() > genehub_proto::MAX_EXCHANGE_HEAD_BYTES
        {
            writer.try_send(reset_frame(frame.stream_id, RESET_REFUSED))?;
            return Ok(());
        }
        let head: ExchangeRequestHead =
            serde_json::from_slice(&frame.payload).context("invalid exchange request head")?;
        if head.version != genehub_proto::DATA_PLANE_VERSION
            || frame.value != 0
            || head.method.is_empty()
            || head.method.len() > 128
            || head
                .body_length
                .is_some_and(|length| length > MAX_RPC_BODY_BYTES as u64)
            || head
                .timeout_ms
                .is_some_and(|timeout| timeout == 0 || timeout > 3_600_000)
        {
            writer.try_send(reset_frame(frame.stream_id, RESET_PROTOCOL))?;
            return Ok(());
        }
        let (inbound, receiver) = mpsc::channel(STREAM_CHUNK_QUEUE);
        let inbound_budget = Arc::new(Semaphore::new(MAX_RPC_BODY_BYTES));
        streams.insert(
            frame.stream_id,
            StreamState {
                diagnostic_id: if head.method == CALL_METHOD
                    && tracing::enabled!(target: "diagnostic", tracing::Level::DEBUG)
                {
                    diagnostic_id(&head.metadata)
                } else {
                    None
                },
                handler: None,
                inbound,
                inbound_budget,
                remote_sequence: 0,
                remote_bytes: 0,
                expected_remote_bytes: head.body_length,
                remote_finished: false,
            },
        );
        let stream = ServerStream {
            id: frame.stream_id,
            head,
            inbound: receiver,
            writer: writer.clone(),
            commands: commands.clone(),
            local_sequence: 0,
            local_bytes: 0,
            expected_local_bytes: None,
            response_status: None,
            diagnostic_operation: None,
            local_head_sent: false,
            local_finished: false,
        };
        let services = services.clone();
        let handler = handlers.spawn(async move {
            if let Err(error) = handle_stream(stream, services).await {
                tracing::debug!(%error, "data-plane stream ended");
            }
        });
        streams.get_mut(&frame.stream_id).unwrap().handler = Some(handler);
        return Ok(());
    }

    let Some(stream) = streams.get_mut(&frame.stream_id) else {
        if !matches!(frame.kind, Kind::Reset) {
            writer.try_send(reset_frame(frame.stream_id, RESET_PROTOCOL))?;
        }
        return Ok(());
    };
    match frame.kind {
        Kind::Data => {
            let expected = stream
                .remote_sequence
                .checked_add(1)
                .ok_or_else(|| anyhow!("stream sequence exhausted"))?;
            if stream.remote_finished || frame.value != expected || frame.payload.is_empty() {
                anyhow::bail!("invalid stream data sequence");
            }
            let next_bytes = stream
                .remote_bytes
                .checked_add(frame.payload.len() as u64)
                .ok_or_else(|| anyhow!("request body length overflow"))?;
            if stream
                .expected_remote_bytes
                .is_some_and(|expected| next_bytes > expected)
            {
                anyhow::bail!("request body exceeds the length in its head");
            }
            let bytes = u32::try_from(frame.payload.len())?;
            let queued = (|| {
                let connection_budget =
                    receive_budget.clone().try_acquire_many_owned(bytes).ok()?;
                let permit = stream
                    .inbound_budget
                    .clone()
                    .try_acquire_many_owned(bytes)
                    .ok()?;
                stream
                    .inbound
                    .try_send(Incoming::Chunk(IncomingChunk {
                        bytes: frame.payload,
                        _permit: permit,
                        _connection_budget: connection_budget,
                    }))
                    .ok()
            })();
            if queued.is_none() {
                return refuse_inbound(streams, writer, frame.stream_id);
            }
            stream.remote_sequence = expected;
            stream.remote_bytes = next_bytes;
        }
        Kind::Fin => {
            if stream.remote_finished
                || frame.value != 0
                || !frame.payload.is_empty()
                || stream
                    .expected_remote_bytes
                    .is_some_and(|expected| expected != stream.remote_bytes)
            {
                anyhow::bail!("malformed stream FIN");
            }
            if stream.inbound.try_send(Incoming::Fin).is_err() {
                return refuse_inbound(streams, writer, frame.stream_id);
            }
            if let Some(request_id) = &stream.diagnostic_id {
                tracing::debug!(target: "diagnostic", request_id,
                    "RPC request FIN dispatched");
            }
            stream.remote_finished = true;
        }
        Kind::Reset => {
            if frame.value == 0 || !frame.payload.is_empty() {
                anyhow::bail!("malformed stream RESET");
            }
            if let Some(handler) = &stream.handler {
                handler.abort();
            }
            let _ = stream.inbound.try_send(Incoming::Reset(frame.value));
            streams.remove(&frame.stream_id);
        }
        Kind::Head | Kind::Open | Kind::Ping | Kind::Pong => {
            anyhow::bail!("invalid client-to-daemon stream transition")
        }
    }
    Ok(())
}

async fn handle_stream(mut stream: ServerStream, services: Arc<PeerServices>) -> Result<()> {
    let started = Instant::now();
    let request_id = diagnostic_id(&stream.head.metadata);
    let exchange_method = stream.head.method.clone();
    let request_bytes = stream.head.body_length;
    let registration = StreamMethod::registration(&exchange_method);
    let method = registration.map(|(method, _)| method);
    let result = if let Some(timeout_ms) = stream.head.timeout_ms {
        match tokio::time::timeout_at(
            tokio::time::Instant::from_std(started)
                + std::time::Duration::from_millis(timeout_ms as u64),
            serve_stream(&mut stream, &services, method),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                stream.reset(RESET_TIMEOUT).await;
                Err(anyhow!("stream deadline expired"))
            }
        }
    } else {
        serve_stream(&mut stream, &services, method).await
    };
    if result.is_err() {
        stream.reset(RESET_PROTOCOL).await;
    }
    {
        let operation = stream
            .diagnostic_operation
            .clone()
            .unwrap_or_else(|| exchange_method.clone());
        let status = stream.response_status;
        let outcome = if result.is_ok() && status.is_some_and(|value| value < 400) {
            "ok"
        } else {
            "error"
        };
        let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if let Some((_, Some(operation))) = registration {
            services.state.diagnostics.record(
                "stream",
                operation,
                outcome,
                support_status_code(status, result.is_err()),
            );
        }
        macro_rules! log_operation {
            ($level:expr, $message:literal) => {
                tracing::event!(
                    target: "diagnostic", $level, operation, request_id,
                    transport = services.carrier_kind.as_str(), status, duration_ms,
                    request_bytes, response_bytes = stream.local_bytes, $message
                );
            };
        }
        if outcome == "error" {
            log_operation!(tracing::Level::WARN, "data operation failed");
        } else if exchange_method == CALL_METHOD && duration_ms >= 250 {
            log_operation!(tracing::Level::DEBUG, "call exchange completed");
        } else if matches!(
            method,
            Some(StreamMethod::AssetPreview | StreamMethod::RtcNegotiate)
        ) {
            log_operation!(tracing::Level::INFO, "data operation completed");
        }
    }
    result
}

async fn serve_stream(
    stream: &mut ServerStream,
    services: &PeerServices,
    method: Option<StreamMethod>,
) -> Result<()> {
    if stream.head.method == CALL_METHOD {
        return handle_call(stream, services).await;
    }
    let Some(method) = method else {
        return send_error(stream, ErrorCode::NotFound, "unknown exchange method").await;
    };
    let principal = services.principal();
    if !principal.permits_stream(method) {
        let (code, message) = match (method, &principal) {
            (StreamMethod::ProtocolIdentity, _) => {
                (ErrorCode::Unauthorized, "connection authorization revoked")
            }
            (_, Principal::PreviewShare { .. }) => (
                ErrorCode::Forbidden,
                "preview share does not allow this operation",
            ),
            _ => (
                ErrorCode::Forbidden,
                "this connection does not permit this stream",
            ),
        };
        return send_error(stream, code, message).await;
    }
    if let Err(error) = services.require_admission("connection authorization expired or revoked") {
        return send_protocol_error(stream, error).await;
    }
    match method {
        StreamMethod::Pty => super::pty::handle(stream, services).await,
        StreamMethod::Live => super::live::handle(stream, services).await,
        StreamMethod::Sync => super::sync::handle(stream, services).await,
        StreamMethod::ProtocolIdentity => {
            handle_protocol_identity(stream, services, principal).await
        }
        StreamMethod::AssetPreview => crate::dataplane::preview::handle(stream, services).await,
        StreamMethod::ServicePreview => {
            crate::dataplane::service_preview::handle(stream, services).await
        }
        StreamMethod::ShellRun => crate::dataplane::exec::handle(stream, services).await,
        StreamMethod::FileRead => crate::dataplane::file_read::handle(stream, services).await,
        StreamMethod::FileWrite => super::file_read::write(stream, services).await,
        StreamMethod::BlobRead => {
            content(
                stream,
                services,
                async |sessions, args: genehub_proto::BlobRead| {
                    sessions.blobs(&args.session_id, &args.blobs).await
                },
            )
            .await
        }
        StreamMethod::ForkRead => {
            content(
                stream,
                services,
                async |sessions, args: genehub_proto::ForkRead| {
                    sessions.fork_export(&args.session_id, &args.turn_id).await
                },
            )
            .await
        }
        StreamMethod::ArtifactChunk => append_artifact(stream, services).await,
        StreamMethod::GitDiff => super::file_read::git_diff(stream, services).await,
        StreamMethod::RtcNegotiate => crate::dataplane::rtc::handle(stream, services).await,
        StreamMethod::RtcConfig => crate::dataplane::rtc::config_handle(stream, services).await,
        StreamMethod::SpeechTranscribe => crate::speech::handle(stream, services).await,
    }
}

async fn append_artifact(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let args: genehub_proto::SessionArtifactChunk = require_request!(
        stream,
        stream
            .request_metadata()
            .ok()
            .filter(|_| stream.head.body_length.is_some())
            .ok_or(()),
        _ => "invalid session artifact chunk target or length"
    );
    let bytes = stream
        .read_body(crate::session::artifacts::MAX_ARTIFACT_CHUNK_BYTES as usize)
        .await?;
    if let Err(error) = services.require_admission("connection authorization revoked") {
        return send_protocol_error(stream, error).await;
    }
    let reply = services
        .state
        .sessions
        .artifact_storage(&args.session_id)
        .await
        .and_then(|storage| {
            storage.write_artifact_chunk(&args.upload_id, args.file_index, args.offset, &bytes)
        })
        .map(|()| Vec::new())
        .map_err(router::protocol_failure);
    send_reply(stream, reply).await
}

async fn content<Q: serde::de::DeserializeOwned, T: serde::Serialize>(
    stream: &mut ServerStream,
    services: &PeerServices,
    read: impl AsyncFnOnce(&crate::session::SessionManager, Q) -> Result<T>,
) -> Result<()> {
    stream.diagnostic_operation = Some(stream.head.method.clone());
    let body = stream.read_body(genehub_proto::MAX_RPC_BODY_BYTES).await?;
    let query =
        require_request!(stream, serde_json::from_slice(&body), _ => "invalid content request");
    let rows = read(&services.state.sessions, query).await;
    let reply = services
        .require_admission("connection authorization expired or revoked")
        .and_then(|()| {
            rows.map_err(router::protocol_failure)
                .and_then(router::views::reply_body)
        });
    send_reply(stream, reply).await
}

async fn handle_protocol_identity(
    stream: &mut ServerStream,
    services: &PeerServices,
    principal: Principal,
) -> Result<()> {
    stream.read_body(0).await?;
    let body = if matches!(principal, Principal::Pairing) {
        serde_json::to_vec(&ProtocolIdentity {
            web_protocol: WEB_PROTOCOL_VERSION,
        })?
    } else {
        let identity = router::peer_identity(&services.state, services.access.transport).await;
        serde_json::to_vec(&identity)?
    };
    stream.send_body(200, serde_json::Value::Null, &body).await
}

async fn handle_call(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let body = stream.read_body(MAX_RPC_BODY_BYTES).await?;
    let call = require_request!(
        stream,
        serde_json::from_slice::<genehub_proto::Call>(&body).and_then(genehub_proto::Call::decode),
        error => format!("invalid call operation body: {error}")
    );
    stream.diagnostic_operation = diagnostic_field(&stream.head.metadata, "operation", 128);
    tracing::debug!(
        target: "diagnostic",
        operation = stream.diagnostic_operation.as_deref().unwrap_or("rpc"),
        request_id = diagnostic_id(&stream.head.metadata),
        request_bytes = body.len(),
        "call request decoded"
    );
    if let Some(invite_id) = services.access.bootstrap_invite.as_deref() {
        let genehub_proto::registry::NativeAction::DeviceClaim(args) = call else {
            return send_error(
                stream,
                ErrorCode::Unauthorized,
                "pairing sessions may only redeem their invitation",
            )
            .await;
        };
        if args.code != invite_id {
            return send_error(
                stream,
                ErrorCode::Unauthorized,
                "pairing invitation does not match this peer session",
            )
            .await;
        }
        let reply = match services
            .state
            .devices
            .claim_authenticated(invite_id, &args.device_name)
        {
            Ok((mut credential, _)) => {
                credential.machine_name = crate::link::default_display_name();
                credential.machine_id = services.state.machine.machine_id.clone();
                credential.fingerprint = services.state.machine.fingerprint();
                router::views::action_body(credential)
            }
            Err(error) => {
                return send_error(stream, ErrorCode::Unauthorized, format!("{error:#}")).await;
            }
        };
        return send_reply(stream, reply).await;
    }
    // Each endpoint owns one admission. Check its live registry entry on
    // every RPC; authorization renewal admits a fresh endpoint.
    if let Err(error) = services.require_admission("hosted admission expired or revoked; reconnect")
    {
        services.state.diagnostics.record(
            "rpc",
            "authorization",
            "error",
            Some("admissionExpired"),
        );
        return send_protocol_error(stream, error).await;
    }
    // Resolved once and carried into the router: a request that decides what
    // to enforce on a spawned process must be looking at the same caller the
    // gate just admitted, not at a second lookup that could disagree with it.
    let caller = services.principal();
    let span = tracing::warn_span!(
        "rpc_read_context",
        request_id = diagnostic_id(&stream.head.metadata),
        logical_id = services.access.logical_id.as_deref(),
        transport = services.carrier_kind.as_str(),
        stream_id = stream.id,
    );
    let handled = router::views::execute_action(
        &services.state,
        &caller,
        services.access.transport,
        call,
        Some(&services.access),
    )
    .instrument(span)
    .await;
    send_reply(stream, handled).await
}

pub(super) fn diagnostic_id(metadata: &serde_json::Value) -> Option<String> {
    diagnostic_field(metadata, "diagnosticId", 96)
}

fn diagnostic_field(metadata: &serde_json::Value, key: &str, limit: usize) -> Option<String> {
    let value = metadata.get(key)?.as_str()?;
    (!value.is_empty()
        && value.len() <= limit
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')))
    .then(|| value.to_owned())
}

fn support_status_code(status: Option<u16>, transport_error: bool) -> Option<&'static str> {
    match (transport_error, status) {
        (true, _) => Some("transport"),
        (_, Some(400..=499)) => Some("clientError"),
        (_, Some(500..=599)) => Some("serverError"),
        _ => None,
    }
}

pub(super) async fn send_reply(
    stream: &mut ServerStream,
    reply: Result<Vec<u8>, ProtocolError>,
) -> Result<()> {
    let body = match reply {
        Ok(body) => body,
        Err(error) => return send_protocol_error(stream, error).await,
    };
    tracing::debug!(
        target: "diagnostic",
        operation = stream.diagnostic_operation.as_deref().unwrap_or("rpc"),
        request_id = diagnostic_id(&stream.head.metadata),
        response_bytes = body.len(),
        "RPC response prepared"
    );
    stream.send_body(200, serde_json::Value::Null, &body).await
}

pub(super) async fn send_protocol_error(
    stream: &mut ServerStream,
    error: ProtocolError,
) -> Result<()> {
    let status = match error.code {
        ErrorCode::BadRequest => 400,
        ErrorCode::Unauthorized => 401,
        ErrorCode::Forbidden => 403,
        ErrorCode::NotFound => 404,
        ErrorCode::Conflict => 409,
        ErrorCode::Unsupported => 422,
        ErrorCode::WebProtocol => 426,
        ErrorCode::Internal => 500,
    };
    send_error_at(stream, status, error.code, error.message).await
}

pub(crate) async fn send_error(
    stream: &mut ServerStream,
    code: ErrorCode,
    message: impl Into<String>,
) -> Result<()> {
    send_protocol_error(
        stream,
        ProtocolError {
            code,
            message: message.into(),
        },
    )
    .await
}

/// For transport-specific rejection statuses, such as a full stream budget.
pub(crate) async fn send_error_at(
    stream: &mut ServerStream,
    status: u16,
    code: ErrorCode,
    message: impl Into<String>,
) -> Result<()> {
    stream
        .respond(&ExchangeResponseHead {
            status,
            metadata: serde_json::Value::Null,
            body_length: Some(0),
            error: Some(ProtocolError {
                code,
                message: message.into(),
            }),
        })
        .await?;
    stream.finish().await
}

/// A subscribe for a session this peer already follows is always allowed; a
/// new one is refused once the peer has used its whole allowance.
async fn run_writer(
    mut channel: AuthenticatedWriter,
    mut commands: mpsc::Receiver<WriterCommand>,
    failed: oneshot::Sender<anyhow::Error>,
) {
    let mut queues = HashMap::<u32, VecDeque<WriterCommand>>::new();
    let mut runnable = VecDeque::<u32>::new();
    let outcome: Result<()> = async {
        loop {
            if runnable.is_empty() {
                let Some(command) = commands.recv().await else {
                    return Ok(());
                };
                enqueue_writer(command, &mut queues, &mut runnable);
            }
            while let Ok(command) = commands.try_recv() {
                enqueue_writer(command, &mut queues, &mut runnable);
            }
            let Some(stream_id) = runnable.pop_front() else {
                continue;
            };
            let Some(queue) = queues.get_mut(&stream_id) else {
                continue;
            };
            let Some(command) = queue.pop_front() else {
                queues.remove(&stream_id);
                continue;
            };
            if !queue.is_empty() {
                runnable.push_back(stream_id);
            } else {
                queues.remove(&stream_id);
            }
            let actor_started = command.measured_enqueued_at.map(|_| Instant::now());
            let actor_queue_us = command
                .measured_enqueued_at
                .zip(actor_started)
                .map(|(queued, started)| started.duration_since(queued).as_micros() as u64)
                .unwrap_or_default();
            match channel.send(&command.frame.encode()?).await {
                Ok(()) => {
                    let _ = command.complete.send(Ok(WriterCompletion {
                        actor_queue_us,
                        actor_send_us: actor_started
                            .map(|started| started.elapsed().as_micros() as u64)
                            .unwrap_or_default(),
                        accepted_at: actor_started.map(|_| Instant::now()),
                    }));
                }
                Err(_) => {
                    let error = anyhow!("the peer carrier writer stopped");
                    let _ = command.complete.send(Err(anyhow!(error.to_string())));
                    return Err(error);
                }
            }
        }
    }
    .await;
    let error = outcome
        .err()
        .unwrap_or_else(|| anyhow!("data-plane writer stopped"));
    for (_, queue) in queues {
        for command in queue {
            let _ = command.complete.send(Err(anyhow!(error.to_string())));
        }
    }
    let _ = failed.send(error);
}

fn enqueue_writer(
    command: WriterCommand,
    queues: &mut HashMap<u32, VecDeque<WriterCommand>>,
    runnable: &mut VecDeque<u32>,
) {
    let queue = queues.entry(command.stream_id).or_default();
    if queue.is_empty() {
        if command.class == super::logical_connection::WriteClass::Control {
            runnable.push_front(command.stream_id);
        } else {
            runnable.push_back(command.stream_id);
        }
    }
    queue.push_back(command);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_queue_rotates_streams_without_business_priorities() {
        let command = |stream_id| WriterCommand {
            class: crate::dataplane::logical_connection::WriteClass::Ordinary,
            stream_id,
            frame: Frame {
                kind: Kind::Data,
                stream_id,
                value: 1,
                payload: vec![1],
            },
            complete: oneshot::channel().0,
            measured_enqueued_at: None,
            _budget: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
            _count: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        };
        let mut queues = HashMap::new();
        let mut runnable = VecDeque::new();
        enqueue_writer(command(1), &mut queues, &mut runnable);
        enqueue_writer(command(3), &mut queues, &mut runnable);
        enqueue_writer(command(1), &mut queues, &mut runnable);
        assert_eq!(runnable, VecDeque::from([1, 3]));
    }

    #[test]
    fn diagnostic_metadata_accepts_only_bounded_opaque_labels() {
        assert_eq!(
            diagnostic_field(
                &serde_json::json!({ "operation": "file.tree" }),
                "operation",
                128
            )
            .as_deref(),
            Some("file.tree")
        );
        assert_eq!(
            diagnostic_field(
                &serde_json::json!({ "operation": "settings/get?token=x" }),
                "operation",
                128
            ),
            None
        );
    }
}
