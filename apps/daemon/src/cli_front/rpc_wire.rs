//! Protocol-v3 RPC client for the local daemon.
//!
//! Discovery mints a one-use loopback admission.  The only plaintext
//! application records are `PeerHello` and `PeerWelcome`; identity and every
//! command then use independent E2EE logical streams.

use std::collections::HashMap;
use std::time::Duration;

use crate::config::Paths;
use crate::dataplane::client::ClientEndpoint;
use futures_util::{SinkExt, StreamExt};
use genehub_proto::{
    HelloResult, HubTicket, LiveFrame, LiveOpen, PeerAuth, PeerHello, PeerWelcome, ProtocolError,
    Reply, Request, SequencedEvent, ShellFrame, ShellRunRequest, SyncBatch, SyncOp, SyncRead,
    LIVE_METHOD,
};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::Message;

pub use crate::transport::fabric::Refusal;

use super::machines::PairedMachine;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// One event frame. Generous next to any single session event and bounded so a
/// malformed length cannot make the client allocate on request.
const MAX_EVENT_FRAME_BYTES: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// The relay or the machine answered, and said no. Which kind of no is
    /// kept, because "that machine is asleep" and "that credential is no
    /// longer honoured" differ in whether waiting is worth anything.
    Refused {
        reason: Refusal,
        message: String,
    },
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

pub struct Rpc {
    endpoint: ClientEndpoint,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    // This monitor owns the Fabric pump until the endpoint has sent CLOSE.
    // Dropping its handle detaches it; aborting it on normal RPC drop would
    // tear down the carrier before the local stream cancellation is observed.
    transport_monitor: tokio::task::JoinHandle<()>,
    hello: HelloResult,
    events: Mutex<Option<LiveSubscription>>,
}

struct LiveSubscription {
    session_id: String,
    events: mpsc::Receiver<Payload>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for LiveSubscription {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Rpc {
    pub async fn connect() -> Result<Self, ConnectError> {
        let paths = Paths::discover().map_err(|error| {
            ConnectError::Unavailable(format!("locate the data directory: {error:#}"))
        })?;
        let raw = std::fs::read_to_string(paths.endpoint_file()).map_err(|error| {
            ConnectError::Unavailable(format!(
                "read {}; is the daemon running? {error}",
                paths.endpoint_file().display()
            ))
        })?;
        let endpoint_file: EndpointFile = serde_json::from_str(&raw)
            .map_err(|error| ConnectError::Unavailable(format!("parse endpoint.json: {error}")))?;
        let admission = genet_frontdoor::proof::websocket_admission(
            endpoint_file.port,
            &endpoint_file.token,
            endpoint_file.pid,
            &endpoint_file.machine_id,
            &endpoint_file.fingerprint,
        );

        let mut socket = crate::transport::ws::connect(
            &admission.url,
            tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default(),
        )
        .await
        .map_err(|_| ConnectError::Unavailable(dial_failure(endpoint_file.port)))?;
        let nonce = crate::devices::random_token();
        let context = "loopback";
        let hello = PeerHello {
            version: genehub_proto::DATA_PLANE_VERSION,
            client_name: format!("{}-cli", crate::channel::CLI_BINARY),
            auth: PeerAuth::Loopback {
                context: context.into(),
                nonce: nonce.clone(),
                proof: crate::channel_auth::client_proof(&admission.server_proof, context, &nonce),
            },
            rtc_supported: false,
        };
        timeout_send(
            &mut socket,
            Message::Binary(serde_json::to_vec(&hello).unwrap()),
        )
        .await?;
        let welcome_wire = tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.next())
            .await
            .map_err(|_| ConnectError::Unavailable("data-plane handshake timed out".into()))?
            .ok_or_else(|| {
                ConnectError::Unavailable("daemon closed during data-plane handshake".into())
            })?
            .map_err(|_| {
                ConnectError::Unavailable("daemon rejected the data-plane handshake".into())
            })?;
        let Message::Binary(welcome_wire) = welcome_wire else {
            return Err(ConnectError::Protocol(
                "daemon returned a non-binary data-plane welcome".into(),
            ));
        };
        let welcome: PeerWelcome = serde_json::from_slice(&welcome_wire).map_err(|_| {
            ConnectError::Protocol("daemon returned an invalid data-plane welcome".into())
        })?;
        if welcome.version != genehub_proto::DATA_PLANE_VERSION {
            return Err(ConnectError::Protocol(
                "daemon uses a different data-plane version".into(),
            ));
        }
        let expected = crate::channel_auth::server_proof(
            &admission.server_proof,
            context,
            &nonce,
            &welcome.server_nonce,
        );
        crate::channel_auth::verify_proof(&expected, &welcome.proof).map_err(|_| {
            ConnectError::Protocol("daemon did not prove the expected loopback identity".into())
        })?;
        let key = crate::channel_auth::derive_key(
            &admission.server_proof,
            context,
            &nonce,
            &welcome.server_nonce,
        );

        let (mut sink, mut stream) = socket.split();
        let (inbound, mut outbound, carrier) = crate::dataplane::endpoint::carrier_channels();
        let writer = tokio::spawn(async move {
            while let Some(record) = outbound.recv().await {
                if sink.send(Message::Binary(record)).await.is_err() {
                    break;
                }
            }
        });
        let reader = tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Binary(record)
                        if record.len() <= genehub_proto::MAX_DATA_FRAME_BYTES =>
                    {
                        if inbound.send(record.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => break,
                }
            }
        });
        let (data, endpoint_task) = ClientEndpoint::start(key, carrier);
        let endpoint_monitor = tokio::spawn(async move {
            let _ = endpoint_task.await;
        });
        let identity = rpc_call(&data, Request::ConnectionIdentity)
            .await
            .map_err(|error| match error {
                RpcError::Remote(error) => ConnectError::Rejected(error),
                RpcError::Transport(message) => ConnectError::Unavailable(message),
            })?;
        let hello = match identity {
            Reply::Hello(hello) => hello,
            other => {
                return Err(ConnectError::Protocol(format!(
                    "unexpected identity reply: {other:?}"
                )))
            }
        };
        verify_local_identity(&hello, &admission)?;
        Ok(Self {
            endpoint: data,
            tasks: vec![writer, reader],
            transport_monitor: endpoint_monitor,
            hello,
            events: Mutex::new(None),
        })
    }

    /// Connects to a machine this installation has already paired with.
    ///
    /// The relay in the middle is asked for a route and nothing else. It never
    /// learns whether this device is allowed in, because it could not answer:
    /// the authorized-device list lives on the machine being called.
    pub async fn connect_remote(machine: &PairedMachine) -> Result<Self, ConnectError> {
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
    pub async fn connect_hosted(ticket: &HubTicket) -> Result<Self, ConnectError> {
        let nonce = fresh_nonce();
        let context = crate::channel_auth::hosted_context(&ticket.channel_capability);
        let auth = PeerAuth::Hosted {
            capability_id: ticket.channel_capability.clone(),
            nonce: nonce.clone(),
            proof: crate::channel_auth::client_proof(&ticket.channel_secret, &context, &nonce),
        };
        let rpc = Self::over_fabric(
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
            tasks: Vec::new(),
            transport_monitor: monitor,
            hello,
            events: Mutex::new(None),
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
        match request {
            Request::Subscribe {
                session_id,
                since_seq,
                expand_last_round,
                recent_rounds,
            } => {
                self.follow_live(LiveOpen {
                    session_id,
                    since_seq,
                    expand_last_round,
                    recent_rounds,
                })
                .await
            }
            Request::Unsubscribe { session_id } => {
                let mut events = self.events.lock().await;
                if events
                    .as_ref()
                    .is_some_and(|open| open.session_id == session_id)
                {
                    events.take();
                }
                Ok(Reply::Ack)
            }
            request => rpc_call(&self.endpoint, request).await,
        }
    }

    async fn follow_live(&self, open: LiveOpen) -> Result<Reply, RpcError> {
        let body = serde_json::to_vec(&open)
            .map_err(|error| RpcError::Transport(format!("encode live scope: {error}")))?;
        let session_id = open.session_id;
        let (mut stream, mut buffered, first) = tokio::time::timeout(CALL_TIMEOUT, async {
            let mut stream = self
                .endpoint
                .open_stream(LIVE_METHOD, Value::Null, body, None)
                .await
                .map_err(|error| RpcError::Transport(format!("open live stream: {error:#}")))?;
            let head = stream
                .response_head()
                .await
                .map_err(|error| RpcError::Transport(format!("live stream head: {error:#}")))?;
            if let Some(error) = head.error {
                return Err(RpcError::Remote(error));
            }
            if head.status != 200 || head.metadata["codec"] != "json-u32be" {
                return Err(RpcError::Transport(format!(
                    "invalid live head ({})",
                    head.status
                )));
            }
            let mut buffered = Vec::new();
            let first = live_frame(&mut stream, &mut buffered)
                .await
                .map_err(|error| RpcError::Transport(format!("read live checkpoint: {error:#}")))?;
            Ok((stream, buffered, first))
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
            while let Ok(Some(frame)) = live_frame(&mut stream, &mut buffered).await {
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
            session_id,
            events: receiver,
            reader,
        });
        Ok(Reply::Subscribed {
            snapshot: *snapshot,
            replayed,
            reset,
        })
    }

    /// The next session frame, or `None` once the stream is over.
    pub async fn next_event(&self) -> Option<Payload> {
        self.events.lock().await.as_mut()?.events.recv().await
    }

    /// Starts a command on the machine at the other end.
    ///
    /// Its own stream rather than a request: output has to arrive while the
    /// command is still running, and an RPC that answered once at the end
    /// would turn a build into a long silence followed by a wall of text.
    /// The body is the command's standard input, sent with the request rather
    /// than after it: the command must not start before its input is known, or
    /// a reader would reach end-of-file on input that was on its way.
    /// Opens one data stream on the machine and returns once its head has
    /// arrived, so a refusal comes back as the machine's typed error.
    pub async fn open_data_stream(
        &self,
        method: &str,
        metadata: Value,
    ) -> Result<
        (
            genehub_proto::ExchangeResponseHead,
            crate::dataplane::client::ClientStream,
        ),
        RpcError,
    > {
        let mut stream = self
            .endpoint
            .open_stream(method, metadata, Vec::new(), None)
            .await
            .map_err(|error| RpcError::Transport(format!("open {method}: {error:#}")))?;
        let head = stream
            .response_head()
            .await
            .map_err(|error| RpcError::Transport(format!("{method} head: {error:#}")))?;
        if let Some(error) = head.error.clone() {
            return Err(RpcError::Remote(error));
        }
        Ok((head, stream))
    }

    pub async fn run_command(
        &self,
        request: &ShellRunRequest,
        stdin: Vec<u8>,
    ) -> Result<Running, RpcError> {
        let metadata = serde_json::to_value(request)
            .map_err(|error| RpcError::Transport(format!("encode shell.run: {error}")))?;
        let mut stream = self
            .endpoint
            .open_stream("shell.run", metadata, stdin, None)
            .await
            .map_err(|error| RpcError::Transport(format!("open the command stream: {error:#}")))?;
        let head = stream
            .response_head()
            .await
            .map_err(|error| RpcError::Transport(format!("command stream head: {error:#}")))?;
        if let Some(error) = head.error {
            return Err(RpcError::Remote(error));
        }
        if head.status != 200 {
            return Err(RpcError::Transport(format!(
                "the machine answered shell.run with status {}",
                head.status
            )));
        }
        Ok(Running {
            stream,
            buffered: Vec::new(),
        })
    }
}

/// A command that has started, and the frames it has yet to produce.
pub struct Running {
    stream: crate::dataplane::client::ClientStream,
    buffered: Vec<u8>,
}

impl Running {
    /// The next frame, or `None` when the machine has nothing more to send.
    ///
    /// `None` before an `Exit` frame means the connection ended mid-command,
    /// which is a different outcome from the command finishing and has to stay
    /// distinguishable by the caller.
    pub async fn next(&mut self) -> Option<ShellFrame> {
        loop {
            if let Some(frame) = take_json_frame(&mut self.buffered) {
                return Some(frame);
            }
            match self.stream.next_chunk().await {
                Some(Ok(chunk)) => self.buffered.extend_from_slice(&chunk),
                Some(Err(_)) | None => return None,
            }
        }
    }
}

/// What arrives on the event stream that a conversation cares about.
#[derive(Debug, Clone, PartialEq)]
// Event 携完整 SequencedEvent,Desync 仅几十字节;Box 收益不抵构造/匹配点
// churn,放行 clippy。
#[allow(clippy::large_enum_variant)]
pub enum Payload {
    Event(SequencedEvent),
    /// The daemon dropped frames for this session; what follows is not
    /// continuous with what came before.
    Desync {
        session_id: String,
        missed: u64,
    },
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

async fn live_frame(
    stream: &mut crate::dataplane::client::ClientStream,
    buffered: &mut Vec<u8>,
) -> anyhow::Result<Option<LiveFrame>> {
    loop {
        if let Some(prefix) = buffered.get(..4) {
            let size = u32::from_be_bytes(prefix.try_into()?) as usize;
            anyhow::ensure!(
                size > 0 && size <= 3 * 1024 * 1024,
                "invalid live frame length"
            );
            if let Some(bytes) = buffered.get(4..4 + size) {
                let frame = serde_json::from_slice(bytes)?;
                buffered.drain(..4 + size);
                return Ok(Some(frame));
            }
        }
        let Some(chunk) = stream.next_chunk().await else {
            anyhow::ensure!(buffered.is_empty(), "incomplete live frame");
            return Ok(None);
        };
        buffered.extend_from_slice(&chunk?);
    }
}

fn take_json_frame<T: serde::de::DeserializeOwned>(buffered: &mut Vec<u8>) -> Option<T> {
    if buffered.len() < 4 {
        return None;
    }
    let length = u32::from_be_bytes(buffered[..4].try_into().ok()?) as usize;
    if length == 0 || length > MAX_EVENT_FRAME_BYTES {
        buffered.clear();
        return None;
    }
    if buffered.len() < 4 + length {
        return None;
    }
    let frame = serde_json::from_slice::<T>(&buffered[4..4 + length]).ok();
    buffered.drain(..4 + length);
    frame
}

async fn rpc_call(endpoint: &ClientEndpoint, request: Request) -> Result<Reply, RpcError> {
    let view = match &request {
        Request::AgentList => Some(("agents", None)),
        Request::WorkspaceList => Some(("workspace-list", None)),
        Request::SettingsGet => Some(("settings", None)),
        Request::ProcessList => Some(("processes", None)),
        Request::HubStatus => Some(("hub-status", None)),
        Request::HubMachines => Some(("hub-machines", None)),
        Request::ProviderList => Some(("providers", None)),
        Request::AccessList => Some(("access", None)),
        Request::FileAccessList => Some(("file-access", None)),
        Request::SpeechCapabilities => Some(("speech-capabilities", None)),
        Request::AgentSpaceChildren { workspace_id } => Some((
            "space-children",
            Some(serde_json::json!({ "workspaceId": workspace_id })),
        )),
        Request::DeviceList => Some(("devices", None)),
        Request::SessionPage {
            requests,
            include_archived,
        } => Some((
            "session-pages",
            Some(serde_json::json!({
                "requests": requests, "includeArchived": include_archived,
            })),
        )),
        Request::SessionList {
            workspace_id,
            include_archived,
            lean,
        } => Some((
            "session-list",
            Some(serde_json::json!({
                "workspaceId": workspace_id, "includeArchived": include_archived, "lean": lean,
            })),
        )),
        Request::SessionChanges {
            workspace_ids,
            since,
            include_archived,
            lean,
            limit,
        } => Some((
            "session-changes",
            Some(serde_json::json!({
                "workspaceIds": workspace_ids, "since": since, "includeArchived": include_archived, "lean": lean, "limit": limit,
            })),
        )),
        _ => None,
    };
    let call = genehub_proto::Call::encode(request)
        .map_err(|error| RpcError::Transport(format!("encode request: {error}")))?;
    let session_view = genehub_proto::session_views::is_session_view(&call.name);
    let view = view.or_else(|| session_view.then(|| (call.name.as_str(), call.args.clone())));
    let (method, body) = match &view {
        Some((scope, query)) => (
            genehub_proto::SYNC_METHOD,
            serde_json::to_vec(&SyncRead {
                scope: (*scope).into(),
                query: query.clone(),
                watch: false,
                known: None,
                known_items: None,
            }),
        ),
        None => (genehub_proto::CALL_METHOD, serde_json::to_vec(&call)),
    };
    let body = body.map_err(|error| RpcError::Transport(format!("encode request: {error}")))?;
    let response = tokio::time::timeout(
        CALL_TIMEOUT,
        endpoint.exchange_bounded(
            method,
            Value::Null,
            body,
            Some(CALL_TIMEOUT.as_millis() as u32),
            if session_view {
                genehub_proto::MAX_SYNC_READ_BYTES + 4
            } else if view.is_some() {
                genehub_proto::MAX_SYNC_MESSAGE_BYTES + 4
            } else {
                64 * 1024 * 1024
            },
        ),
    )
    .await
    .map_err(|_| RpcError::Transport("timed out waiting for a reply".into()))?
    .map_err(|error| RpcError::Transport(format!("data-plane RPC failed: {error:#}")))?;
    if let Some(error) = response.head.error {
        return Err(RpcError::Remote(error));
    }
    if response.head.status != 200 {
        return Err(RpcError::Transport(format!(
            "daemon returned HTTP-like status {} without a protocol error",
            response.head.status
        )));
    }
    if let Some((scope, _)) = view {
        return decode_sync_view(scope, &response.body)
            .map_err(|error| RpcError::Transport(format!("decode sync view {scope}: {error:#}")));
    }
    serde_json::from_slice(&response.body)
        .map_err(|error| RpcError::Transport(format!("decode reply: {error}")))
}

fn decode_sync_view(scope: &str, body: &[u8]) -> anyhow::Result<Reply> {
    let (prefix, payload) = body
        .split_at_checked(4)
        .ok_or_else(|| anyhow::anyhow!("missing length prefix"))?;
    anyhow::ensure!(
        u32::from_be_bytes(prefix.try_into()?) as usize == payload.len(),
        "invalid snapshot length"
    );
    let batch: SyncBatch = serde_json::from_slice(payload)?;
    anyhow::ensure!(batch.reset && batch.complete, "incomplete sync snapshot");
    let mut objects = std::collections::HashMap::new();
    for op in batch.ops {
        let SyncOp::Put { key, value } = op else {
            anyhow::bail!("unexpected operation in sync snapshot");
        };
        objects.insert(key, value);
    }
    fn take<T: serde::de::DeserializeOwned>(
        objects: &mut HashMap<String, Value>,
        key: &str,
    ) -> anyhow::Result<T> {
        let value = objects
            .remove(key)
            .ok_or_else(|| anyhow::anyhow!("missing sync object {key}"))?;
        Ok(serde_json::from_value(value)?)
    }

    fn ordered<T: serde::de::DeserializeOwned>(
        objects: &mut HashMap<String, Value>,
        key_for: impl Fn(&str) -> String,
    ) -> anyhow::Result<Vec<T>> {
        let ids: Vec<String> = take(objects, "order")?;
        ids.into_iter()
            .map(|id| take(objects, &key_for(&id)))
            .collect()
    }

    if genehub_proto::session_views::is_session_view(scope) {
        return Ok(genehub_proto::session_views::decode_session_view(objects)?);
    }
    match scope {
        "agents" => Ok(Reply::Agents(ordered(&mut objects, |id| {
            format!("agent/{id}")
        })?)),
        "processes" => Ok(Reply::Processes(ordered(&mut objects, str::to_owned)?)),
        "devices" => Ok(Reply::Devices {
            devices: ordered(&mut objects, str::to_owned)?,
            remote: take(&mut objects, "remote")?,
        }),
        "workspace-list" => Ok(Reply::Workspaces(take(&mut objects, "result")?)),
        "settings" => Ok(Reply::Settings(take(&mut objects, "result")?)),
        "hub-status" => Ok(Reply::HubStatus(take(&mut objects, "result")?)),
        "providers" => Ok(Reply::Providers(take(&mut objects, "result")?)),
        "access" => Ok(Reply::Access(take(&mut objects, "result")?)),
        "file-access" => Ok(Reply::FileAccess(take(&mut objects, "result")?)),
        "speech-capabilities" => Ok(Reply::SpeechCapabilities(take(&mut objects, "result")?)),
        "space-children" => Ok(Reply::Workspaces(take(&mut objects, "result")?)),
        "hub-machines" => Ok(Reply::HubMachines(take(&mut objects, "result")?)),
        "session-pages" => Ok(Reply::SessionPages(take(&mut objects, "result")?)),
        "session-list" => Ok(Reply::Sessions(take(&mut objects, "result")?)),
        "session-changes" => Ok(Reply::SessionChanges(take(&mut objects, "result")?)),
        _ => anyhow::bail!("unrecognized state view"),
    }
}

async fn timeout_send<S>(socket: &mut S, message: Message) -> Result<(), ConnectError>
where
    S: futures_util::Sink<Message> + Unpin,
{
    tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| ConnectError::Unavailable("data-plane handshake timed out".into()))?
        .map_err(|_| ConnectError::Unavailable("daemon closed during data-plane handshake".into()))
}

fn verify_local_identity(
    hello: &HelloResult,
    admission: &genet_frontdoor::proof::LocalWebSocketAdmission,
) -> Result<(), ConnectError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if admission.expires_at <= now
        || hello.transport != genehub_proto::TransportKind::Loopback
        || hello.machine_id != admission.machine_id
        || hello.fingerprint != admission.fingerprint
    {
        return Err(ConnectError::Protocol(
            "the loopback listener returned an inconsistent daemon identity".into(),
        ));
    }
    if !web_protocol_supported(hello.web_protocol) {
        return Err(web_protocol_mismatch(
            "the loopback daemon",
            hello.web_protocol,
        ));
    }
    Ok(())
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

fn dial_failure(port: u16) -> String {
    format!("dial local daemon at loopback port {port} failed")
}

impl Drop for Rpc {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndpointFile {
    port: u16,
    token: String,
    machine_id: String,
    fingerprint: String,
    pid: u32,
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
    use genehub_proto::{ErrorCode, TransportKind};

    fn local_contract() -> (genet_frontdoor::proof::LocalWebSocketAdmission, HelloResult) {
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 10;
        let admission = genet_frontdoor::proof::LocalWebSocketAdmission {
            url: "ws://127.0.0.1:1/ws".into(),
            server_proof: "a".repeat(64),
            challenge: "b".repeat(64),
            pid: 42,
            machine_id: "m_local".into(),
            fingerprint: "fp-local".into(),
            expires_at,
        };
        let hello = HelloResult {
            data_channel_url: None,
            daemon_version: "test".into(),
            daemon_instance_id: "test-daemon-instance".into(),
            web_protocol: genehub_proto::WEB_PROTOCOL_VERSION,
            machine_id: admission.machine_id.clone(),
            fingerprint: admission.fingerprint.clone(),
            transport: TransportKind::Loopback,
            machine_name: "local".into(),
            rtc_supported: true,
            features: None,
            isolation: None,
        };
        (admission, hello)
    }

    #[test]
    fn local_identity_must_match_the_out_of_band_admission() {
        let (admission, hello) = local_contract();
        verify_local_identity(&hello, &admission).unwrap();
        let mut wrong = hello;
        wrong.machine_id = "m_attacker".into();
        assert!(verify_local_identity(&wrong, &admission).is_err());
    }

    #[test]
    fn advertised_web_protocol_must_match() {
        let (admission, hello) = local_contract();
        verify_local_identity(&hello, &admission).unwrap();
        let mut unsupported = hello.clone();
        unsupported.web_protocol = genehub_proto::WEB_PROTOCOL_VERSION + 1;
        let error = verify_local_identity(&unsupported, &admission).unwrap_err();
        assert!(error.to_string().contains("WebProtocol"), "{error}");
        assert!(!error.to_string().contains("speaks data plane"), "{error}");
        unsupported.web_protocol = genehub_proto::WEB_PROTOCOL_VERSION - 1;
        assert!(verify_local_identity(&unsupported, &admission).is_err());

        let machine = PairedMachine {
            machine_id: hello.machine_id.clone(),
            name: "remote".into(),
            fingerprint: hello.fingerprint.clone(),
            endpoint: String::new(),
            device_id: "d".into(),
            secret: String::new(),
            paired_at: String::new(),
        };
        verify_remote_identity(&hello, &machine).unwrap();
        let remote = verify_remote_identity(&unsupported, &machine).unwrap_err();
        assert!(remote.to_string().contains("WebProtocol"), "{remote}");
        assert!(
            !remote.to_string().contains("speaks data plane"),
            "{remote}"
        );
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
    fn dial_errors_do_not_echo_the_loopback_bearer() {
        let message = dial_failure(43123);
        assert!(!message.contains("token="));
        assert_eq!(message, "dial local daemon at loopback port 43123 failed");
    }
}
