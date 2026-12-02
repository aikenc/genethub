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
use super::logical_connection::WriteClass;
use crate::authz::{Principal, StreamMethod};
use crate::channel_auth::SessionKey;
use crate::dataplane::frame::{encode_message, Frame, Kind, HEADER_BYTES, MAX_PAYLOAD_BYTES};
use crate::router;
use crate::state::Shared;

const WRITER_IN_FLIGHT: usize = 256;
const STREAM_RETIRE_QUEUE: usize = 1024;
const STREAM_CHUNK_QUEUE: usize = 256;
pub(crate) const SEND_QUEUE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const RECEIVE_QUEUE_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_REQUEST_BODY_BYTES: usize = 3 * 1024 * 1024;

pub const RESET_CANCELLED: u32 = 1;
pub(crate) const JSON_CODEC: &str = "json-u32be";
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

pub(super) struct BufferedChunk {
    bytes: Vec<u8>,
    _permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

impl BufferedChunk {
    pub(super) fn reserve(
        bytes: Vec<u8>,
        first: &Arc<Semaphore>,
        second: &Arc<Semaphore>,
    ) -> Option<Self> {
        let length = u32::try_from(bytes.len()).ok()?;
        let first = first.clone().try_acquire_many_owned(length).ok()?;
        let second = second.clone().try_acquire_many_owned(length).ok()?;
        Some(Self {
            bytes,
            _permits: (first, second),
        })
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

type Incoming = StreamInput<BufferedChunk>;

#[derive(Default)]
struct BodyProgress {
    sequence: u32,
    bytes: u64,
    expected: Option<u64>,
    finished: bool,
}

impl BodyProgress {
    fn next_sequence(&self) -> Result<u32> {
        self.sequence
            .checked_add(1)
            .context("stream sequence exhausted")
    }

    fn next_bytes(&self, length: usize, direction: &str) -> Result<u64> {
        let next = self
            .bytes
            .checked_add(length as u64)
            .with_context(|| format!("{direction} body length overflow"))?;
        anyhow::ensure!(
            self.expected.is_none_or(|expected| next <= expected),
            "{direction} body exceeds the length in its head"
        );
        Ok(next)
    }

    fn complete(&self) -> bool {
        self.expected.is_none_or(|expected| expected == self.bytes)
    }
}

struct StreamState {
    diagnostic_id: Option<Arc<str>>,
    handler: tokio::task::AbortHandle,
    inbound: mpsc::Sender<Incoming>,
    inbound_budget: Arc<Semaphore>,
    body: BodyProgress,
}

struct WriterCommand {
    class: WriteClass,
    frame: Frame,
    complete: Option<oneshot::Sender<Result<Option<WriterTiming>>>>,
    measured: bool,
    _permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

struct WriterTiming {
    started: Instant,
    accepted: Instant,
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
    fn frame_budget(&self, frame: &Frame) -> (Arc<Semaphore>, u32) {
        let semaphore = if frame.kind as u8 >= 4 {
            &self.progress
        } else {
            &self.budget
        };
        (
            semaphore.clone(),
            (frame.payload.len() + HEADER_BYTES) as u32,
        )
    }

    async fn send(&self, frame: Frame) -> Result<()> {
        self.send_inner(frame, None, WriteClass::Ordinary).await
    }

    async fn send_inner(
        &self,
        frame: Frame,
        timings: Option<&mut WriteTimings>,
        class: WriteClass,
    ) -> Result<()> {
        let measured = timings.is_some();
        let now = || measured.then(Instant::now);
        let reserving = now();
        let (budget, bytes) = self.frame_budget(&frame);
        let budget = budget.acquire_many_owned(bytes).await?;
        let enqueuing = now();
        let count = self.count.clone().acquire_owned().await?;
        let queued = now();
        let (complete, answer) = oneshot::channel();
        let command = WriterCommand {
            frame,
            class,
            complete: Some(complete),
            measured,
            _permits: (budget, count),
        };
        self.commands
            .try_send(command)
            .map_err(|_| anyhow!("the data-plane writer stopped"))?;
        let waiting = now();
        let completion = answer
            .await
            .map_err(|_| anyhow!("the data-plane writer dropped a frame"))??;
        if let Some((timings, timing)) = timings.zip(completion) {
            let [reserving, enqueuing, queued, waiting] =
                [reserving, enqueuing, queued, waiting].map(|stamp| stamp.expect("measured write"));
            let micros = |from: Instant, to: Instant| to.duration_since(from).as_micros() as u64;
            let woke = Instant::now();
            timings.budget_us += micros(reserving, enqueuing);
            timings.enqueue_us += micros(enqueuing, waiting);
            timings.completion_us += micros(waiting, woke);
            timings.actor_queue_us += micros(queued, timing.started);
            timings.actor_send_us += micros(timing.started, timing.accepted);
            timings.wake_us += micros(timing.accepted, woke);
            timings.frames += 1;
        }
        Ok(())
    }

    fn try_send(&self, frame: Frame) -> Result<()> {
        let (budget, bytes) = self.frame_budget(&frame);
        let permits = (
            budget.try_acquire_many_owned(bytes)?,
            self.count.clone().try_acquire_owned()?,
        );
        self.commands
            .try_send(WriterCommand {
                frame,
                class: WriteClass::Ordinary,
                complete: None,
                measured: false,
                _permits: permits,
            })
            .map_err(|_| anyhow!("the data-plane writer queue is full"))
    }
}

pub(crate) struct ServerStream {
    id: u32,
    pub(crate) head: ExchangeRequestHead,
    inbound: mpsc::Receiver<Incoming>,
    writer: Writer,
    commands: mpsc::Sender<u32>,
    body: BodyProgress,
    response_status: Option<u16>,
    diagnostic_id: Option<Arc<str>>,
    diagnostic_operation: Option<String>,
}

pub(crate) enum StreamInput<Chunk = Vec<u8>> {
    Chunk(Chunk),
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
pub(crate) use require_request;

impl ServerStream {
    pub(super) fn diagnostic_id(&self) -> Option<&str> {
        self.diagnostic_id.as_deref()
    }

    pub(crate) async fn bad_request(&mut self, message: impl Into<String>) -> Result<()> {
        self.send_error(ErrorCode::BadRequest, message).await
    }

    pub(super) async fn send_reply(
        &mut self,
        reply: router::ProtocolResult<Vec<u8>>,
    ) -> Result<()> {
        let body = match reply {
            Ok(body) => body,
            Err(error) => return self.send_protocol_error(error).await,
        };
        tracing::debug!(
            target: "diagnostic",
            operation = self.diagnostic_operation.as_deref().unwrap_or("rpc"),
            request_id = self.diagnostic_id(),
            response_bytes = body.len(),
            "RPC response prepared"
        );
        self.send_body(200, serde_json::Value::Null, &body).await
    }

    pub(super) async fn send_protocol_error(&mut self, error: ProtocolError) -> Result<()> {
        self.send_error(error.code, error.message).await
    }

    pub(crate) async fn send_error(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> Result<()> {
        self.send_error_at(router::error_response(code).0, code, message)
            .await
    }

    pub(crate) async fn send_error_at(
        &mut self,
        status: u16,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> Result<()> {
        let error = router::wire_error(code, message);
        self.respond(status, serde_json::Value::Null, Some(0), Some(error))
        .await?;
        self.finish().await
    }
    pub(super) fn request_metadata<T: serde::de::DeserializeOwned>(&self) -> serde_json::Result<T> {
        T::deserialize(&self.head.metadata)
    }

    /// Moves one request chunk into the handler and releases local queue custody.
    pub(crate) async fn next_input(&mut self) -> Result<StreamInput> {
        match self.inbound.recv().await {
            Some(Incoming::Chunk(chunk)) => {
                let bytes = chunk.into_bytes();
                if self.head.method == CALL_METHOD {
                    tracing::debug!(target: "diagnostic",
                        request_id = self.diagnostic_id(), request_bytes = bytes.len(),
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
                    if bytes.len() > maximum - body.len() {
                        let _ = self.terminal(Kind::Reset, RESET_TOO_LARGE).await;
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

    pub(super) async fn read_json<T: serde::de::DeserializeOwned>(
        &mut self,
        maximum: usize,
    ) -> Result<serde_json::Result<T>> {
        Ok(serde_json::from_slice(&self.read_body(maximum).await?))
    }

    pub(crate) async fn respond_data(
        &mut self,
        status: u16,
        metadata: serde_json::Value,
        body_length: Option<u64>,
    ) -> Result<()> {
        self.respond(status, metadata, body_length, None).await
    }

    pub(super) async fn respond_messages(&mut self, mut metadata: serde_json::Value) -> Result<()> {
        metadata["codec"] = serde_json::Value::String(JSON_CODEC.into());
        self.respond_data(200, metadata, None).await
    }

    pub(super) async fn send_body(
        &mut self,
        status: u16,
        metadata: serde_json::Value,
        body: &[u8],
    ) -> Result<()> {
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

    async fn respond(
        &mut self,
        status: u16,
        metadata: serde_json::Value,
        body_length: Option<u64>,
        error: Option<ProtocolError>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.response_status.is_none() && !self.body.finished,
            "response head was already sent"
        );
        anyhow::ensure!(
            (100..=599).contains(&status)
                && body_length.is_none_or(
                    |length| length <= genehub_proto::MAX_FINITE_EXCHANGE_BODY_BYTES as u64
                ),
            "response head contains an invalid finite body"
        );
        let head = ExchangeResponseHead { status, metadata, body_length, error };
        let frame = encode_head(Kind::Head, self.id, &head)?
            .context("response head exceeds its bounded wire field")?;
        self.writer.send(frame).await?;
        self.body.expected = body_length;
        self.response_status = Some(status);
        Ok(())
    }

    pub(crate) async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.write_inner(bytes, None, WriteClass::Ordinary).await
    }

    pub(crate) async fn write_measured(
        &mut self,
        bytes: &[u8],
        timings: &mut WriteTimings,
    ) -> Result<()> {
        self.write_inner(bytes, Some(timings), WriteClass::Ordinary)
            .await
    }

    async fn write_inner(
        &mut self,
        bytes: &[u8],
        mut timings: Option<&mut WriteTimings>,
        class: WriteClass,
    ) -> Result<()> {
        anyhow::ensure!(
            self.response_status.is_some() && !self.body.finished,
            "response body cannot be written in this stream state"
        );

        for chunk in bytes.chunks(MAX_PAYLOAD_BYTES) {
            let next = self.body.next_bytes(chunk.len(), "response")?;
            self.body.sequence = self.body.next_sequence()?;
            self.writer
                .send_inner(
                    Frame {
                        kind: Kind::Data,
                        stream_id: self.id,
                        value: self.body.sequence,
                        payload: chunk.to_vec(),
                    },
                    timings.as_deref_mut(),
                    class,
                )
                .await?;
            self.body.bytes = next;
        }
        Ok(())
    }

    pub(super) async fn write_message<T: serde::Serialize>(&mut self, message: &T) -> Result<()> {
        self.write(&encode_message(message)?).await
    }

    pub(crate) async fn finish(&mut self) -> Result<()> {
        self.terminal(Kind::Fin, 0).await
    }

    async fn terminal(&mut self, kind: Kind, code: u32) -> Result<()> {
        if self.body.finished {
            return Ok(());
        }
        if kind == Kind::Fin {
            anyhow::ensure!(self.response_status.is_some(), "response stream cannot finish before its head");
            anyhow::ensure!(self.body.complete(), "response body length does not match its head");
        }
        self.body.finished = true;
        let sent = self.writer.send(control_frame(kind, self.id, code)).await;
        if sent.is_ok() || kind == Kind::Reset {
            let _ = self.commands.send(self.id).await;
        }
        sent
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
        device_allowed(&self.state, &self.access)
            && match &self.access.logical_id {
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
            .ok_or_else(|| router::wire_error(ErrorCode::Unauthorized, message))
    }
}

/// Endpoint state has the physical carrier lifetime. Teardown fences handlers
/// and subscriptions before releasing their queues and authentication owner.
struct PeerRuntime {
    streams: HashMap<u32, StreamState>,
    handlers: JoinSet<()>,
    services: Arc<PeerServices>,
    writer: Writer,
    receive_budget: Arc<Semaphore>,
    retired: mpsc::Sender<u32>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl Drop for PeerRuntime {
    fn drop(&mut self) {
        // Cancellation also tears down handlers and the authenticated writer.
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
    // Bootstrap uses the physical lifetime and cannot create registry credentials.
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
    let services = Arc::new(PeerServices {
        caller,
        state,
        access,
        carrier_kind,
    });
    let (state, access) = (&services.state, &services.access);
    let mut device_changes = state.devices.projection.subscribe();
    anyhow::ensure!(device_allowed(state, access), "the peer device was revoked");
    let (writer_tx, writer_rx) = mpsc::channel(WRITER_IN_FLIGHT);
    let writer = Writer {
        commands: writer_tx,
        budget: Arc::new(Semaphore::new(SEND_QUEUE_BYTES)),
        progress: Arc::new(Semaphore::new(64 * 1024)),
        count: Arc::new(Semaphore::new(WRITER_IN_FLIGHT)),
    };
    let (writer_failed_tx, mut writer_failed) = oneshot::channel();
    let writer_task = tokio::spawn(run_writer(channel_writer, writer_rx, writer_failed_tx));
    let (commands_tx, mut commands) = mpsc::channel::<u32>(STREAM_RETIRE_QUEUE);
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
        services: services.clone(),
        writer,
        receive_budget: Arc::new(Semaphore::new(RECEIVE_QUEUE_BYTES)),
        retired: commands_tx,
        writer_task,
    };
    let mut clock = tokio::time::interval(std::time::Duration::from_secs(5));
    // Hosted or expiring admissions are checked independently of physical heartbeat.
    let mut authorization_clock = tokio::time::interval(std::time::Duration::from_secs(1));
    authorization_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_received = Instant::now();
    let physical_heartbeat = !matches!(carrier_kind, CarrierKind::Cli | CarrierKind::Fabric);
    let heartbeat_deadline = physical_heartbeat || access.bootstrap_invite.is_some();
    let outcome: Result<()> = async {
        loop {
            tokio::select! {
                plaintext = channel_reader.receive() => {
                    let Some(bytes) = plaintext? else { break Ok(()); };
                    last_received = Instant::now();
                    dispatch(Frame::decode(&bytes)?, &mut peer)?;
                }
                _ = peer.handlers.join_next(), if !peer.handlers.is_empty() => {}
                command = commands.recv() => {
                    let Some(stream_id) = command else { break Ok(()); };
                    peer.streams.remove(&stream_id);
                }
                failed = &mut writer_failed => {
                    break Err(failed.unwrap_or_else(|_| anyhow!("data-plane writer stopped")));
                }
                _ = authorization_clock.tick(), if access.hosted_authority.is_some() || access.authorization_expires_at.is_some() => {
                    super::logical_registry::validate_access(access)?;
                }
                _ = clock.tick(), if !matches!(carrier_kind, CarrierKind::Cli) => {
                    if heartbeat_deadline && last_received.elapsed() >= std::time::Duration::from_secs(15) {
                        break Err(anyhow!("peer heartbeat timed out"));
                    }
                    // A bootstrap peer may still be deriving its keys after WELCOME.
                    if physical_heartbeat && access.bootstrap_invite.is_none() {
                        peer.writer.try_send(control_frame(Kind::Ping, 0, 0))?;
                    }
                }
                changed = device_changes.changed(), if access.device_id.is_some() => {
                    changed?;
                    anyhow::ensure!(device_allowed(state, access), "the peer device was revoked");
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
    let status = if let Err(error) = &outcome {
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
        ("error", Some("carrier"))
    } else {
        ("offline", None)
    };
    peer.handlers.shutdown().await;
    drop(peer);
    state
        .diagnostics
        .record("stream", "data.endpoint", status.0, status.1);
    outcome
}

pub(super) fn bounded_head(payload: &[u8]) -> bool {
    !payload.is_empty() && payload.len() <= genehub_proto::MAX_EXCHANGE_HEAD_BYTES
}

pub(super) fn encode_head(
    kind: Kind,
    stream_id: u32,
    head: &impl serde::Serialize,
) -> Result<Option<Frame>> {
    let payload = serde_json::to_vec(head)?;
    Ok(bounded_head(&payload).then_some(Frame {
        kind,
        stream_id,
        value: 0,
        payload,
    }))
}

pub(super) fn control_frame(kind: Kind, stream_id: u32, value: u32) -> Frame {
    Frame {
        kind,
        stream_id,
        value,
        payload: Vec::new(),
    }
}

fn dispatch(frame: Frame, peer: &mut PeerRuntime) -> Result<()> {
    let PeerRuntime {
        receive_budget,
        streams,
        writer,
        retired,
        services,
        handlers,
        ..
    } = peer;
    let Frame {
        kind,
        stream_id,
        value,
        payload,
    } = frame;
    let control = |kind, value| writer.try_send(control_frame(kind, stream_id, value));
    let reset = |code| control(Kind::Reset, code);
    match kind {
        Kind::Ping => {
            anyhow::ensure!(payload.is_empty(), "malformed data-plane ping");
            return control(Kind::Pong, value);
        }
        Kind::Pong => return Ok(()),
        _ => {}
    }

    if matches!(kind, Kind::Open) {
        if stream_id.is_multiple_of(2)
            || streams.contains_key(&stream_id)
            || streams.len() >= genehub_proto::MAX_ACTIVE_DATA_STREAMS
            || !bounded_head(&payload)
        {
            return reset(RESET_REFUSED);
        }
        let head: ExchangeRequestHead =
            serde_json::from_slice(&payload).context("invalid exchange request head")?;
        if head.version != genehub_proto::DATA_PLANE_VERSION
            || value != 0
            || head.method.is_empty()
            || head.method.len() > 128
            || head
                .body_length
                .is_some_and(|length| length > MAX_REQUEST_BODY_BYTES as u64)
            || head
                .timeout_ms
                .is_some_and(|timeout| timeout == 0 || timeout > 3_600_000)
        {
            return reset(RESET_PROTOCOL);
        }
        let (inbound, receiver) = mpsc::channel(STREAM_CHUNK_QUEUE);
        let diagnostic_id = diagnostic_field(&head.metadata, "diagnosticId", 96).map(Arc::from);
        let log_request_fin = head.method == CALL_METHOD
            && tracing::enabled!(target: "diagnostic", tracing::Level::DEBUG);
        let expected_remote_bytes = head.body_length;
        let stream = ServerStream {
            id: stream_id,
            head,
            inbound: receiver,
            writer: writer.clone(),
            commands: retired.clone(),
            body: BodyProgress::default(),
            response_status: None,
            diagnostic_id: diagnostic_id.clone(),
            diagnostic_operation: None,
        };
        let services = services.clone();
        let handler = handlers.spawn(async move {
            if let Err(error) = handle_stream(stream, services).await {
                tracing::debug!(%error, "data-plane stream ended");
            }
        });
        streams.insert(
            stream_id,
            StreamState {
                diagnostic_id: diagnostic_id.filter(|_| log_request_fin),
                handler,
                inbound,
                inbound_budget: Arc::new(Semaphore::new(MAX_REQUEST_BODY_BYTES)),
                body: BodyProgress {
                    expected: expected_remote_bytes,
                    ..BodyProgress::default()
                },
            },
        );
        return Ok(());
    }

    let Some(stream) = streams.get_mut(&stream_id) else {
        return if kind == Kind::Reset {
            Ok(())
        } else {
            reset(RESET_PROTOCOL)
        };
    };
    let enqueued = match kind {
        Kind::Data => {
            let expected = stream.body.next_sequence()?;
            anyhow::ensure!(
                !stream.body.finished && value == expected && !payload.is_empty(),
                "invalid stream data sequence"
            );
            stream.body.bytes = stream.body.next_bytes(payload.len(), "request")?;
            stream.body.sequence = expected;
            BufferedChunk::reserve(payload, receive_budget, &stream.inbound_budget)
                .is_some_and(|chunk| stream.inbound.try_send(Incoming::Chunk(chunk)).is_ok())
        }
        Kind::Fin => {
            anyhow::ensure!(
                !stream.body.finished && value == 0 && payload.is_empty() && stream.body.complete(),
                "malformed stream FIN"
            );
            stream.body.finished = stream.inbound.try_send(Incoming::Fin).is_ok();
            if let Some(request_id) = stream.diagnostic_id.as_deref().filter(|_| stream.body.finished) {
                tracing::debug!(target: "diagnostic", request_id, "RPC request FIN dispatched");
            }
            stream.body.finished
        }
        Kind::Reset => {
            anyhow::ensure!(value != 0 && payload.is_empty(), "malformed stream RESET");
            stream.handler.abort();
            let _ = stream.inbound.try_send(Incoming::Reset(value));
            streams.remove(&stream_id);
            true
        }
        Kind::Head | Kind::Open | Kind::Ping | Kind::Pong => {
            anyhow::bail!("invalid client-to-daemon stream transition")
        }
    };
    if !enqueued {
        streams
            .remove(&stream_id)
            .expect("stream rejected from active table")
            .handler
            .abort();
        return reset(RESET_REFUSED);
    }
    Ok(())
}

async fn handle_stream(mut stream: ServerStream, services: Arc<PeerServices>) -> Result<()> {
    let started = Instant::now();
    let exchange_method = stream.head.method.clone();
    let request_bytes = stream.head.body_length;
    let registration = StreamMethod::registration(&exchange_method);
    let method = registration.map(|(method, _)| method);
    let deadline = stream.head.timeout_ms.map(|ms| {
        tokio::time::Instant::from_std(started) + std::time::Duration::from_millis(ms.into())
    });
    let serve = serve_stream(&mut stream, &services, method);
    let (result, reset) = match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, serve).await {
            Ok(result) => (result, RESET_PROTOCOL),
            Err(_) => (Err(anyhow!("stream deadline expired")), RESET_TIMEOUT),
        },
        None => (serve.await, RESET_PROTOCOL),
    };
    if result.is_err() {
        let _ = stream.terminal(Kind::Reset, reset).await;
    }
    {
        let request_id = stream.diagnostic_id();
        let operation = stream
            .diagnostic_operation
            .as_deref()
            .unwrap_or(&exchange_method);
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
                    request_bytes, response_bytes = stream.body.bytes, $message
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
        return stream
            .send_error(ErrorCode::NotFound, "unknown exchange method")
            .await;
    };
    let principal = services.principal();
    if !principal.permits_stream(method) {
        if method == StreamMethod::ProtocolIdentity {
            return stream.send_error(ErrorCode::Unauthorized, "connection authorization revoked").await;
        }
        let message = if matches!(principal, Principal::PreviewShare { .. }) {
            "preview share does not allow this operation"
        } else {
            "this connection does not permit this stream"
        };
        return stream.send_error(ErrorCode::Forbidden, message).await;
    }
    if let Err(error) = services.require_admission("connection authorization expired or revoked") {
        return stream.send_protocol_error(error).await;
    }
    macro_rules! serve_registered_stream {
        ($($(#[$attribute:meta])* $kind:ident => ($wire:expr, $report:expr, $call:expr),)+) => {
            match method { $(StreamMethod::$kind => $call.await,)+ }
        };
    }
    crate::authz::with_stream_methods!(serve_registered_stream(stream, services, principal))
}

async fn append_artifact(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    const INVALID_CHUNK: &str = "invalid session artifact chunk target or length";
    if stream.head.body_length.is_none() {
        return stream.bad_request(INVALID_CHUNK).await;
    }
    let args: genehub_proto::SessionArtifactChunk =
        require_request!(stream, stream.request_metadata(), _ => INVALID_CHUNK);
    let bytes = stream
        .read_body(crate::session::artifacts::MAX_ARTIFACT_CHUNK_BYTES as usize)
        .await?;
    if let Err(error) = services.require_admission("connection authorization revoked") {
        return stream.send_protocol_error(error).await;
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
    stream.send_reply(reply).await
}

macro_rules! content_reader {
    ($handler:ident, $query:ty, $method:ident, $field:ident) => {
        async fn $handler(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
            content(stream, services, async |sessions, args: $query| {
                sessions.$method(&args.session_id, &args.$field).await
            }).await
        }
    };
}
content_reader!(read_blob_content, genehub_proto::BlobRead, blobs, blobs);
content_reader!(read_fork_content, genehub_proto::ForkRead, fork_export, turn_id);

async fn content<Q: serde::de::DeserializeOwned, T: serde::Serialize>(
    stream: &mut ServerStream,
    services: &PeerServices,
    read: impl AsyncFnOnce(&crate::session::SessionManager, Q) -> Result<T>,
) -> Result<()> {
    stream.diagnostic_operation = Some(stream.head.method.clone());
    let query = require_request!(
        stream, stream.read_json(genehub_proto::MAX_RPC_BODY_BYTES).await?,
        _ => "invalid content request"
    );
    let rows = read(&services.state.sessions, query).await;
    let reply = services
        .require_admission("connection authorization expired or revoked")
        .and_then(|()| {
            rows.map_err(router::protocol_failure)
                .and_then(router::views::reply_body)
        });
    stream.send_reply(reply).await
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
    let body = stream.read_body(MAX_REQUEST_BODY_BYTES).await?;
    let call = require_request!(
        stream,
        serde_json::from_slice::<genehub_proto::Call>(&body).and_then(genehub_proto::Call::decode),
        error => format!("invalid call operation body: {error}")
    );
    stream.diagnostic_operation =
        diagnostic_field(&stream.head.metadata, "operation", 128).map(str::to_owned);
    tracing::debug!(
        target: "diagnostic",
        operation = stream.diagnostic_operation.as_deref().unwrap_or("rpc"),
        request_id = stream.diagnostic_id(),
        request_bytes = body.len(),
        "call request decoded"
    );
    if let Some(invite_id) = services.access.bootstrap_invite.as_deref() {
        let reply = (|| {
            use genehub_proto::registry::NativeAction::DeviceClaim;
            let unauthorized = |message: &str| router::wire_error(ErrorCode::Unauthorized, message);
            let DeviceClaim(args) = call else {
                return Err(unauthorized(
                    "pairing sessions may only redeem their invitation",
                ));
            };
            if args.code != invite_id {
                return Err(unauthorized(
                    "pairing invitation does not match this peer session",
                ));
            }
            let state = &services.state;
            let (mut credential, _) = state
                .devices
                .claim_authenticated(invite_id, &args.device_name)
                .map_err(|error| unauthorized(&format!("{error:#}")))?;
            credential.machine_name = crate::link::default_display_name();
            credential.machine_id = state.machine.machine_id.clone();
            credential.fingerprint = state.machine.fingerprint();
            router::views::action_body(credential)
        })();
        return stream.send_reply(reply).await;
    }
    // Every RPC rechecks the endpoint’s live admission.
    if let Err(error) = services.require_admission("hosted admission expired or revoked; reconnect")
    {
        services.state.diagnostics.record(
            "rpc",
            "authorization",
            "error",
            Some("admissionExpired"),
        );
        return stream.send_protocol_error(error).await;
    }
    // Carry the admitted principal through the action.
    let caller = services.principal();
    let span = tracing::warn_span!(
        "rpc_read_context",
        request_id = stream.diagnostic_id(),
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
    stream.send_reply(handled).await
}

fn diagnostic_field<'a>(
    metadata: &'a serde_json::Value,
    key: &str,
    limit: usize,
) -> Option<&'a str> {
    let value = metadata.get(key)?.as_str()?;
    (!value.is_empty()
        && value.len() <= limit
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')))
    .then_some(value)
}

fn support_status_code(status: Option<u16>, transport_error: bool) -> Option<&'static str> {
    match (transport_error, status) {
        (true, _) => Some("transport"),
        (_, Some(400..=499)) => Some("clientError"),
        (_, Some(500..=599)) => Some("serverError"),
        _ => None,
    }
}

/// Schedule ready frames in stream order while giving new control queues priority.
async fn run_writer(
    mut channel: AuthenticatedWriter,
    mut commands: mpsc::Receiver<WriterCommand>,
    failed: oneshot::Sender<anyhow::Error>,
) {
    let mut queues = HashMap::<u32, VecDeque<WriterCommand>>::new();
    let mut runnable = VecDeque::<u32>::new();
    let error = loop {
        if runnable.is_empty() {
            let Some(command) = commands.recv().await else {
                break anyhow!("data-plane writer stopped");
            };
            enqueue_writer(command, &mut queues, &mut runnable);
        }
        while let Ok(command) = commands.try_recv() {
            enqueue_writer(command, &mut queues, &mut runnable);
        }
        let stream_id = runnable.pop_front().expect("a queued stream is runnable");
        let queue = queues
            .get_mut(&stream_id)
            .expect("a runnable stream has a queue");
        let command = queue.pop_front().expect("a runnable queue has a frame");
        if queue.is_empty() {
            queues.remove(&stream_id);
        } else {
            runnable.push_back(stream_id);
        }
        let started = command.measured.then(Instant::now);
        let bytes = match command.frame.encode() {
            Ok(bytes) => bytes,
            Err(error) => break error,
        };
        let sent = channel
            .send(&bytes)
            .await
            .map_err(|_| anyhow!("the peer carrier writer stopped"));
        if let Err(error) = sent {
            fail_write(command, &error);
            break error;
        }
        if let Some(complete) = command.complete {
            let _ = complete.send(Ok(started.map(|started| WriterTiming {
                started,
                accepted: Instant::now(),
            })));
        }
    };
    for command in queues.into_values().flatten() {
        fail_write(command, &error);
    }
    let _ = failed.send(error);
}

fn fail_write(command: WriterCommand, error: &anyhow::Error) {
    if let Some(complete) = command.complete {
        let _ = complete.send(Err(anyhow!(error.to_string())));
    }
}

fn enqueue_writer(
    command: WriterCommand,
    queues: &mut HashMap<u32, VecDeque<WriterCommand>>,
    runnable: &mut VecDeque<u32>,
) {
    let id = command.frame.stream_id;
    let queue = queues.entry(id).or_default();
    if queue.is_empty() {
        match command.class {
            WriteClass::Control => runnable.push_front(id),
            WriteClass::Ordinary => runnable.push_back(id),
        }
    }
    queue.push_back(command);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_queue_rotates_streams_without_business_priorities() {
        let command = |stream_id| {
            let frame = Frame {
                kind: Kind::Data,
                stream_id,
                value: 1,
                payload: vec![1],
            };
            let permit = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            WriterCommand {
                frame,
                class: WriteClass::Ordinary,
                complete: None,
                measured: false,
                _permits: (permit(), permit()),
            }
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
