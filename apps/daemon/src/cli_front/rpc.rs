//! Authenticated CLI exchanges over the local or Fabric data endpoint.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::dataplane::client::ClientEndpoint;
use genehub_proto::{
    Call, HelloResult, HubTicket, LiveFrame, LiveOpen, PeerAuth, PeerHello, ProtocolError, Reply,
    Request, SequencedEvent, SessionSnapshot, ShellRunRequest, SyncBatch, SyncOp, SyncRead,
    LIVE_METHOD,
};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};

use super::machines::PairedMachine;
use super::{fail, EXIT_UNREACHABLE};
pub use crate::transport::fabric::Refusal;

#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    Remote(ProtocolError),
    Transport(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Remote(error) => write!(
                formatter,
                "{}: {}",
                error_code_name(error.code),
                error.message
            ),
            RpcError::Transport(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectError {
    Unavailable(String),
    Refused { reason: Refusal, message: String },
    Rejected(ProtocolError),
    Protocol(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Unavailable(message)
            | ConnectError::Protocol(message)
            | ConnectError::Refused { message, .. } => formatter.write_str(message),
            ConnectError::Rejected(error) => write!(
                formatter,
                "{}: {}",
                error_code_name(error.code),
                error.message
            ),
        }
    }
}

impl std::error::Error for ConnectError {}

/// What arrives on the event stream that a conversation cares about.
#[derive(Debug, Clone, PartialEq)]
// Event 携完整 SequencedEvent,Desync 仅几十字节;Box 收益不抵构造/匹配点
// churn,放行 clippy。
#[allow(clippy::large_enum_variant)]
pub enum Payload {
    Event(SequencedEvent),
    Desync { session_id: String, missed: u64 },
}

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub struct Rpc {
    endpoint: ClientEndpoint,
    // This monitor owns the Fabric pump until the endpoint has sent CLOSE.
    // Dropping its handle detaches it; aborting it on normal RPC drop would
    // tear down the carrier before the local stream cancellation is observed.
    transport_monitor: tokio::task::JoinHandle<()>,
    hello: HelloResult,
    events: Mutex<Option<LiveSubscription>>,
    live_allowed: bool,
}

struct LiveSubscription {
    events: mpsc::Receiver<Payload>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for LiveSubscription {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Rpc {
    pub async fn connect_or_exit() -> Result<Arc<Self>, i32> {
        Self::connect().await.map_err(|error| {
            fail(
                "daemon_unreachable",
                &format!("{error}; run `{} daemon start`", crate::channel::CLI_BINARY),
                EXIT_UNREACHABLE,
            )
        })
    }

    pub async fn connect() -> Result<Arc<Self>, ConnectError> {
        let state = super::local_state().map_err(ConnectError::Unavailable)?;
        let (endpoint, monitor) =
            crate::dataplane::endpoint::cli_endpoint(state, super::caller_principal());
        Self::connected(endpoint, monitor).await.map(Arc::new)
    }

    pub async fn connect_remote(machine: &PairedMachine) -> Result<Arc<Self>, ConnectError> {
        let machine = machine.clone();
        Self::on_carrier(async move { Self::dial_paired(&machine).await }).await
    }

    pub(super) async fn dial_hosted(
        ticket: HubTicket,
        dedicated: bool,
    ) -> Result<Arc<Self>, ConnectError> {
        Self::on_carrier(async move { Self::connect_hosted(&ticket, dedicated).await }).await
    }

    async fn on_carrier(
        dial: impl std::future::Future<Output = Result<Self, ConnectError>> + Send + 'static,
    ) -> Result<Arc<Self>, ConnectError> {
        tokio::spawn(dial)
            .await
            .map_err(|error| {
                ConnectError::Unavailable(format!("remote connect task failed: {error}"))
            })?
            .map(Arc::new)
    }

    /// Connects to a machine this installation has already paired with.
    ///
    /// The relay in the middle is asked for a route and nothing else. It never
    /// learns whether this device is allowed in, because it could not answer:
    /// the authorized-device list lives on the machine being called.
    async fn dial_paired(machine: &PairedMachine) -> Result<Self, ConnectError> {
        let nonce = fresh_nonce();
        let context = crate::channel_auth::device_context(&machine.device_id);
        let auth = PeerAuth::Device {
            device_id: machine.device_id.clone(),
            nonce: nonce.clone(),
            proof: crate::channel_auth::client_proof(&machine.secret, &context, &nonce),
        };
        let rpc = Self::over_fabric(
            &machine.endpoint,
            route_of(&machine.endpoint)?,
            auth,
            &machine.secret,
            &context,
            &nonce,
        )
        .await?;
        verify_remote_identity(&rpc.hello, machine)?;
        Ok(rpc)
    }

    /// Connects with a capability a Hub issued for this machine.
    async fn connect_hosted(ticket: &HubTicket, dedicated: bool) -> Result<Self, ConnectError> {
        let nonce = fresh_nonce();
        let context = crate::channel_auth::hosted_context(&ticket.channel_capability);
        let auth = PeerAuth::Hosted {
            capability_id: ticket.channel_capability.clone(),
            nonce: nonce.clone(),
            proof: crate::channel_auth::client_proof(&ticket.channel_secret, &context, &nonce),
        };
        let mut rpc = Self::over_fabric(
            &ticket.url,
            &ticket.fabric_route_ticket,
            auth,
            &ticket.channel_secret,
            &context,
            &nonce,
        )
        .await?;
        // Hub tickets hash the enrollment public key (`publicKeyFingerprint`).
        // `Hello.fingerprint` hashes `machine_id:secret` for local display.
        // Those strings never match; treating them as the same identity key
        // made every `genet --machine` hosted hop fail after a ticket was
        // issued. The ticket plus channel proof already named the peer.
        // A later Hello field that carries the public-key digest can restore
        // this comparison without blocking remote shell.
        rpc.live_allowed = dedicated;
        Ok(rpc)
    }

    async fn over_fabric(
        endpoint: &str,
        route_ticket: &str,
        auth: PeerAuth,
        secret: &str,
        context: &str,
        nonce: &str,
    ) -> Result<Self, ConnectError> {
        let (data, monitor) = link_up(endpoint, route_ticket, auth, secret, context, nonce).await?;
        Self::connected(data, monitor).await
    }

    async fn connected(
        data: ClientEndpoint,
        monitor: tokio::task::JoinHandle<()>,
    ) -> Result<Self, ConnectError> {
        let hello = match rpc_call(&data, Request::ConnectionIdentity).await {
            Ok(Reply::Hello(hello)) => hello,
            Ok(other) => {
                return Err(ConnectError::Protocol(format!(
                    "unexpected identity reply: {other:?}"
                )))
            }
            Err(RpcError::Remote(error)) => return Err(ConnectError::Rejected(error)),
            Err(RpcError::Transport(message)) => return Err(ConnectError::Unavailable(message)),
        };
        if !web_protocol_supported(hello.web_protocol) {
            return Err(web_protocol_mismatch(
                "the remote daemon",
                hello.web_protocol,
            ));
        }
        Ok(Self {
            endpoint: data,
            transport_monitor: monitor,
            hello,
            events: Mutex::new(None),
            live_allowed: true,
        })
    }

    pub fn hello(&self) -> &HelloResult {
        &self.hello
    }

    /// Whether the carrier under this connection is still up. The monitor
    /// ends with the endpoint, so a finished one means every later call fails.
    pub fn is_open(&self) -> bool {
        !self.transport_monitor.is_finished()
    }

    pub async fn call(&self, request: Request) -> Result<Reply, RpcError> {
        rpc_call(&self.endpoint, request).await
    }

    pub(super) async fn follow_live(
        &self,
        open: LiveOpen,
    ) -> Result<(SessionSnapshot, Vec<SequencedEvent>, bool), RpcError> {
        if !self.live_allowed {
            return Err(RpcError::Transport(
                "a shared connection carries no event stream; connect a dedicated one".into(),
            ));
        }
        let body = serde_json::to_vec(&open)
            .map_err(|error| RpcError::Transport(format!("encode live scope: {error}")))?;
        let session_id = open.session_id;
        let (mut frames, first) = tokio::time::timeout(CALL_TIMEOUT, async {
            let (head, stream) = self.open_exchange(LIVE_METHOD, Value::Null, body).await?;
            if head.metadata["codec"] != "json-u32be" {
                return Err(RpcError::Transport("invalid live response codec".into()));
            }
            let mut frames = JsonFrames::new(stream);
            let first = frames
                .next()
                .await
                .map_err(|error| RpcError::Transport(error.to_string()))?;
            Ok((frames, first))
        })
        .await
        .map_err(|_| RpcError::Transport("timed out waiting for the live checkpoint".into()))??;
        let Some(LiveFrame::Checkpoint {
            snapshot,
            replayed,
            reset,
        }) = first
        else {
            return Err(RpcError::Transport(
                "live stream did not send a checkpoint".into(),
            ));
        };
        if snapshot.summary.id != session_id {
            return Err(RpcError::Transport(
                "live checkpoint names another session".into(),
            ));
        }
        let (sender, receiver) = mpsc::channel(256);
        let source = session_id.clone();
        let reader = tokio::spawn(async move {
            while let Ok(Some(frame)) = frames.next().await {
                let payload = match frame {
                    LiveFrame::Event { event } if event.session_id == source => {
                        Payload::Event(*event)
                    }
                    LiveFrame::Gap { missed } => Payload::Desync {
                        session_id: source.clone(),
                        missed,
                    },
                    _ => break,
                };
                if sender.send(payload).await.is_err() {
                    break;
                }
            }
        });
        *self.events.lock().await = Some(LiveSubscription {
            events: receiver,
            reader,
        });
        Ok((*snapshot, replayed, reset))
    }

    /// The next session frame, or `None` once the stream is over.
    pub async fn next_event(&self) -> Option<Payload> {
        self.events.lock().await.as_mut()?.events.recv().await
    }

    pub async fn call_envelope(&self, call: &Call) -> Result<Value, RpcError> {
        serde_json::from_slice(&call_bytes(&self.endpoint, call).await?).map_err(decode_error)
    }

    pub async fn read_scope(&self, read: &SyncRead) -> Result<HashMap<String, Value>, RpcError> {
        read_scope(&self.endpoint, read).await
    }

    pub async fn read_view(&self, scope: &str, query: Option<Value>) -> Result<Value, RpcError> {
        read_result(&self.endpoint, &once(scope, query)).await
    }

    pub async fn read_object(&self, scope: &str, query: Option<Value>) -> Result<Value, RpcError> {
        let (key, _) = genehub_proto::registry::view_registration(scope)
            .and_then(|view| view.object)
            .ok_or_else(|| RpcError::Transport(format!("unknown object view {scope}")))?;
        self.read_scope(&once(scope, query))
            .await?
            .remove(key)
            .ok_or_else(|| RpcError::Transport(format!("sync object missing in {scope}")))
    }

    pub async fn open_exchange(
        &self,
        method: &str,
        metadata: Value,
        body: Vec<u8>,
    ) -> Result<
        (
            genehub_proto::ExchangeResponseHead,
            crate::dataplane::client::ClientStream,
        ),
        RpcError,
    > {
        let exchange = async {
            let mut stream = if method == genehub_proto::PTY_METHOD {
                self.endpoint
                    .open_unfinished_stream(method, metadata, body)
                    .await
            } else {
                self.endpoint
                    .open_stream(method, metadata, body, None)
                    .await
            }
            .map_err(|error| RpcError::Transport(format!("open {method}: {error:#}")))?;
            let head = stream
                .response_head()
                .await
                .map_err(|error| RpcError::Transport(format!("{method} head: {error:#}")))?;
            check_status(&head)?;
            Ok((head, stream))
        };
        tokio::time::timeout(CALL_TIMEOUT, exchange)
            .await
            .map_err(|_| RpcError::Transport(format!("timed out waiting for {method}")))?
    }

    pub async fn run_command(
        &self,
        request: &ShellRunRequest,
        stdin: Vec<u8>,
    ) -> Result<JsonFrames, RpcError> {
        let metadata = serde_json::to_value(request)
            .map_err(|error| RpcError::Transport(format!("encode shell.run: {error}")))?;
        let (_, stream) = self.open_exchange("shell.run", metadata, stdin).await?;
        Ok(JsonFrames::new(stream))
    }
}

pub(super) struct JsonFrames {
    stream: crate::dataplane::client::ClientStream,
    buffer: Vec<u8>,
}

impl JsonFrames {
    pub(super) fn new(stream: crate::dataplane::client::ClientStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    pub(super) async fn chunk(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.stream.next_chunk().await.transpose()
    }

    pub(super) async fn next<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> anyhow::Result<Option<T>> {
        loop {
            if let Some(prefix) = self.buffer.get(..4) {
                let size = u32::from_be_bytes(prefix.try_into()?) as usize;
                anyhow::ensure!(
                    (1..=3 * 1024 * 1024).contains(&size),
                    "invalid JSON frame length"
                );
                if let Some(bytes) = self.buffer.get(4..4 + size) {
                    let frame = serde_json::from_slice(bytes)?;
                    self.buffer.drain(..4 + size);
                    return Ok(Some(frame));
                }
            }
            let Some(chunk) = self.chunk().await? else {
                anyhow::ensure!(self.buffer.is_empty(), "incomplete JSON frame");
                return Ok(None);
            };
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

/// The route a rendezvous URL is asking for.
///
/// Self-hosted endpoints carry it in the URL because that is the whole address
/// someone copies; a hosted ticket carries it separately, since the Hub issues
/// the route and the address independently.
fn route_of(endpoint: &str) -> Result<&str, ConnectError> {
    let query = endpoint
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("route="))
        .filter(|route| !route.is_empty())
        .ok_or_else(|| {
            ConnectError::Unavailable(
                "that endpoint names no route; a rendezvous URL is the one the machine printed"
                    .into(),
            )
        })
}

/// A connection that may do exactly one thing: redeem the invitation it was
/// opened with.
///
/// Its own type rather than an `Rpc` with a note attached, because the machine
/// refuses everything else on such a connection. A caller that cannot express
/// the mistake cannot make it.
pub struct Pairing {
    endpoint: ClientEndpoint,
    _link: tokio::task::JoinHandle<()>,
}

impl Pairing {
    /// Opens the narrow bootstrap connection an invitation authenticates.
    pub async fn open(endpoint: &str, invite_id: &str, secret: &str) -> Result<Self, ConnectError> {
        let nonce = fresh_nonce();
        let context = format!("invite:{invite_id}");
        let auth = PeerAuth::Invite {
            invite_id: invite_id.to_string(),
            nonce: nonce.clone(),
            proof: crate::channel_auth::client_proof(secret, &context, &nonce),
        };
        let (endpoint, link) = link_up(
            endpoint,
            route_of(endpoint)?,
            auth,
            secret,
            &context,
            &nonce,
        )
        .await?;
        Ok(Pairing {
            endpoint,
            _link: link,
        })
    }

    /// Redeems it. The claim names only the invitation's id: the handshake
    /// already proved the secret, and putting it on the wire a second time
    /// would risk it for nothing.
    pub async fn claim(
        &self,
        invite_id: &str,
        device_name: &str,
    ) -> Result<genehub_proto::DeviceCredential, RpcError> {
        match rpc_call(
            &self.endpoint,
            Request::DeviceClaim {
                code: invite_id.to_string(),
                device_name: device_name.to_string(),
            },
        )
        .await?
        {
            Reply::Claimed(credential) => Ok(credential),
            other => Err(RpcError::Transport(format!(
                "the machine answered the claim with {other:?}"
            ))),
        }
    }
}

/// Dials, proves both directions, and starts the encrypted endpoint.
///
/// The returned task owns the socket pumps, so the link lives exactly as long
/// as whoever is speaking over it.
async fn link_up(
    endpoint: &str,
    route_ticket: &str,
    auth: PeerAuth,
    secret: &str,
    context: &str,
    nonce: &str,
) -> Result<(ClientEndpoint, tokio::task::JoinHandle<()>), ConnectError> {
    let (key, carrier, pump) =
        authenticated_fabric(endpoint, route_ticket, auth, secret, context, nonce).await?;
    let (data, endpoint_task) = ClientEndpoint::start(key, carrier);
    let monitor = tokio::spawn(async move {
        let _ = endpoint_task.await;
        drop(pump);
    });
    Ok((data, monitor))
}

async fn authenticated_fabric(
    endpoint: &str,
    route_ticket: &str,
    auth: PeerAuth,
    secret: &str,
    context: &str,
    nonce: &str,
) -> Result<
    (
        crate::channel_auth::SessionKey,
        crate::dataplane::endpoint::Carrier,
        crate::transport::fabric::FabricPump,
    ),
    ConnectError,
> {
    let hello = PeerHello {
        version: genehub_proto::DATA_PLANE_VERSION,
        client_name: format!("{}-cli", crate::channel::CLI_BINARY),
        auth,
        rtc_supported: false,
    };
    let mut transport_url = crate::http::Url::parse(endpoint)
        .map_err(|error| ConnectError::Protocol(error.to_string()))?;
    let routes: Vec<_> = transport_url
        .query_pairs()
        .filter(|(name, _)| name == "route")
        .map(|(_, value)| value.into_owned())
        .collect();
    if routes.len() > 1 || routes.first().is_some_and(|value| value != route_ticket) {
        return Err(ConnectError::Protocol("ambiguous rendezvous route".into()));
    }
    let query: Vec<_> = transport_url
        .query_pairs()
        .filter(|(name, _)| name != "route")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    transport_url.set_query(None);
    for (name, value) in query {
        transport_url.query_pairs_mut().append_pair(&name, &value);
    }
    let link = crate::transport::fabric::dial(transport_url.as_str(), route_ticket, &hello)
        .await
        .map_err(dial_refusal)?;
    if link.welcome.version != genehub_proto::DATA_PLANE_VERSION {
        return Err(ConnectError::Protocol(
            "that machine uses a different data-plane version".into(),
        ));
    }
    // The proof is what makes the relay uninteresting: whoever is holding the
    // other end of this route either knows the secret or does not, and
    // occupying the slot in front of the machine proves nothing.
    let expected =
        crate::channel_auth::server_proof(secret, context, nonce, &link.welcome.server_nonce);
    crate::channel_auth::verify_proof(&expected, &link.welcome.proof).map_err(|_| {
        ConnectError::Protocol(
            "whoever answered at that address could not prove the expected secret".into(),
        )
    })?;
    let key = crate::channel_auth::derive_key(secret, context, nonce, &link.welcome.server_nonce);
    let crate::transport::fabric::FabricLink { carrier, pump, .. } = link;
    Ok((key, carrier, pump))
}

/// Keeps the dialer's distinction between "not now" and "not you".
fn dial_refusal(error: crate::transport::fabric::DialError) -> ConnectError {
    use crate::transport::fabric::DialError;
    match error {
        DialError::Refused { reason, message } => ConnectError::Refused { reason, message },
        DialError::Unavailable(message) => ConnectError::Unavailable(message),
        DialError::Protocol(message) => ConnectError::Protocol(message),
    }
}

/// The 16 random bytes a peer challenge has to be.
fn fresh_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Checks that the machine that answered is the one that was called.
///
/// A mutually authenticated identity withholds the machine's public fields —
/// the key exchange already proved who this is, and repeating them would tell
/// a relay who is on the other end. Only a filled-in field is checked.
fn verify_remote_identity(
    hello: &HelloResult,
    machine: &PairedMachine,
) -> Result<(), ConnectError> {
    if !web_protocol_supported(hello.web_protocol) {
        return Err(web_protocol_mismatch(
            &machine.machine_id,
            hello.web_protocol,
        ));
    }
    if !hello.machine_id.is_empty() && hello.machine_id != machine.machine_id {
        return Err(ConnectError::Protocol(format!(
            "expected {}, but {} answered",
            machine.machine_id, hello.machine_id
        )));
    }
    if !hello.fingerprint.is_empty() && hello.fingerprint != machine.fingerprint {
        return Err(ConnectError::Protocol(format!(
            "{} answered with a different identity key than it had when it was paired",
            machine.machine_id
        )));
    }
    Ok(())
}

fn once(scope: &str, query: Option<Value>) -> SyncRead {
    SyncRead {
        scope: scope.into(),
        query,
        watch: false,
        known: None,
        known_items: None,
    }
}

async fn rpc_call(endpoint: &ClientEndpoint, request: Request) -> Result<Reply, RpcError> {
    let call = Call::encode(request).map_err(encode_error)?;
    if let Some(scope) = genehub_proto::session_views::view_scope(&call.name) {
        let read = once(scope, call.args);
        return serde_json::from_value(read_result(endpoint, &read).await?).map_err(decode_error);
    }
    let body = call_bytes(endpoint, &call).await?;
    serde_json::from_slice(&body).map_err(decode_error)
}

fn encode_error(error: serde_json::Error) -> RpcError {
    RpcError::Transport(format!("encode request: {error}"))
}

fn decode_error(error: serde_json::Error) -> RpcError {
    RpcError::Transport(format!("decode reply: {error}"))
}

async fn call_bytes(endpoint: &ClientEndpoint, call: &Call) -> Result<Vec<u8>, RpcError> {
    exchange(
        endpoint,
        genehub_proto::CALL_METHOD,
        serde_json::to_vec(call).map_err(encode_error)?,
    )
    .await
}

async fn read_scope(
    endpoint: &ClientEndpoint,
    read: &SyncRead,
) -> Result<HashMap<String, Value>, RpcError> {
    let body = exchange(
        endpoint,
        genehub_proto::SYNC_METHOD,
        serde_json::to_vec(read).map_err(encode_error)?,
    )
    .await?;
    decode_sync_snapshot(&body)
        .map_err(|error| RpcError::Transport(format!("decode sync view {}: {error:#}", read.scope)))
}

async fn read_result(endpoint: &ClientEndpoint, read: &SyncRead) -> Result<Value, RpcError> {
    genehub_proto::session_views::restore_reply(read_scope(endpoint, read).await?)
        .map_err(decode_error)
}

async fn exchange(
    endpoint: &ClientEndpoint,
    method: &str,
    body: Vec<u8>,
) -> Result<Vec<u8>, RpcError> {
    let response = tokio::time::timeout(
        CALL_TIMEOUT,
        endpoint.exchange_bounded(
            method,
            Value::Null,
            body,
            Some(CALL_TIMEOUT.as_millis() as u32),
            genehub_proto::MAX_SYNC_READ_BYTES + 4,
        ),
    )
    .await
    .map_err(|_| RpcError::Transport("timed out waiting for a reply".into()))?
    .map_err(|error| RpcError::Transport(format!("data-plane RPC failed: {error:#}")))?;
    check_status(&response.head)?;
    Ok(response.body)
}

fn check_status(head: &genehub_proto::ExchangeResponseHead) -> Result<(), RpcError> {
    if let Some(error) = &head.error {
        return Err(RpcError::Remote(error.clone()));
    }
    if head.status != 200 {
        return Err(RpcError::Transport(format!(
            "daemon returned HTTP-like status {} without a protocol error",
            head.status
        )));
    }
    Ok(())
}

fn decode_sync_snapshot(mut body: &[u8]) -> anyhow::Result<HashMap<String, Value>> {
    let mut version = None;
    let mut objects = HashMap::new();
    loop {
        let (prefix, rest) = body
            .split_at_checked(4)
            .ok_or_else(|| anyhow::anyhow!("missing sync length prefix"))?;
        let size = u32::from_be_bytes(prefix.try_into()?) as usize;
        let (payload, rest) = rest
            .split_at_checked(size)
            .ok_or_else(|| anyhow::anyhow!("truncated sync snapshot"))?;
        let batch: SyncBatch = serde_json::from_slice(payload)?;
        anyhow::ensure!(
            batch.base_version.is_none() && version.as_ref().is_none_or(|v| v == &batch.version),
            "invalid sync snapshot"
        );
        version = Some(batch.version);
        for op in batch.ops {
            let SyncOp::Put { key, value } = op else {
                anyhow::bail!("unexpected operation in sync snapshot");
            };
            objects.insert(key, value);
        }
        body = rest;
        if batch.complete {
            anyhow::ensure!(body.is_empty(), "multiple sync snapshots");
            break;
        }
    }
    Ok(objects)
}

fn web_protocol_supported(version: u32) -> bool {
    version == genehub_proto::WEB_PROTOCOL_VERSION
}

fn web_protocol_mismatch(peer: &str, advertised: u32) -> ConnectError {
    let latest = genehub_proto::WEB_PROTOCOL_VERSION;
    if advertised > latest {
        ConnectError::Protocol(format!(
            "{peer} uses WebProtocol v{advertised}; this CLI requires v{latest}. Upgrade the CLI."
        ))
    } else {
        ConnectError::Protocol(format!(
            "{peer} uses WebProtocol v{advertised}; this CLI requires v{latest}. Upgrade the App."
        ))
    }
}

fn error_code_name(code: genehub_proto::ErrorCode) -> &'static str {
    use genehub_proto::ErrorCode::*;
    match code {
        BadRequest => "bad_request",
        Unauthorized => "unauthorized",
        NotFound => "not_found",
        Conflict => "conflict",
        Unsupported => "unsupported",
        Forbidden => "forbidden",
        Internal => "internal",
        WebProtocol => "protocol_mismatch",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::fabric::{DialError, Refusal};
    use genehub_proto::{ErrorCode, ProtocolError, TransportKind};

    fn paired_contract() -> (PairedMachine, HelloResult) {
        let machine = PairedMachine {
            machine_id: "m_remote".into(),
            name: "remote".into(),
            fingerprint: "key-remote".into(),
            endpoint: String::new(),
            device_id: "d".into(),
            secret: String::new(),
            paired_at: String::new(),
        };
        let hello = HelloResult {
            data_channel_url: None,
            daemon_version: "test".into(),
            daemon_instance_id: "test-daemon-instance".into(),
            web_protocol: genehub_proto::WEB_PROTOCOL_VERSION,
            machine_id: machine.machine_id.clone(),
            fingerprint: machine.fingerprint.clone(),
            transport: TransportKind::Forwarded,
            machine_name: machine.name.clone(),
            rtc_supported: true,
            features: None,
            isolation: None,
        };
        (machine, hello)
    }

    #[test]
    fn advertised_peer_identity_must_match_pairing() {
        let (machine, mut hello) = paired_contract();
        verify_remote_identity(&hello, &machine).unwrap();
        hello.machine_id = "m_unexpected".into();
        assert!(verify_remote_identity(&hello, &machine).is_err());
        hello.machine_id = machine.machine_id.clone();
        hello.fingerprint = "key-changed".into();
        assert!(verify_remote_identity(&hello, &machine).is_err());
    }

    #[test]
    fn advertised_web_protocol_must_match() {
        let (machine, mut hello) = paired_contract();
        for advertised in [
            genehub_proto::WEB_PROTOCOL_VERSION - 1,
            genehub_proto::WEB_PROTOCOL_VERSION + 1,
        ] {
            hello.web_protocol = advertised;
            let problem = verify_remote_identity(&hello, &machine)
                .unwrap_err()
                .to_string();
            assert!(problem.contains("WebProtocol"), "{problem}");
            assert!(!problem.contains("speaks data plane"), "{problem}");
        }
    }

    #[test]
    fn a_remote_error_keeps_its_typed_code_and_message() {
        let error = ProtocolError {
            code: ErrorCode::Forbidden,
            message: "outside the workspace".into(),
        };
        let outcome = RpcError::Remote(error.clone());
        assert_eq!(outcome, RpcError::Remote(error));
        assert_eq!(outcome.to_string(), "forbidden: outside the workspace");
    }

    #[test]
    fn fabric_dial_failures_keep_their_status_and_message_for_the_cli() {
        for reason in [
            Refusal::Offline,
            Refusal::Credential,
            Refusal::Revoked,
            Refusal::Expired,
            Refusal::Busy,
            Refusal::Other,
        ] {
            let problem = dial_refusal(DialError::Refused {
                reason,
                message: "peer refused".into(),
            });
            assert_eq!(
                problem,
                ConnectError::Refused {
                    reason,
                    message: "peer refused".into()
                }
            );
        }
        let unavailable = dial_refusal(DialError::Unavailable(
            "the relay did not answer in time".into(),
        ));
        assert!(matches!(unavailable, ConnectError::Unavailable(_)));
        assert_eq!(unavailable.to_string(), "the relay did not answer in time");
    }
}
