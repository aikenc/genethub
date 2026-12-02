//! Authenticated CLI exchanges over the local or Fabric data endpoint.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::dataplane::client::{ClientEndpoint, ClientStream};
use genehub_proto::{
    Call, HelloResult, HubClaimResult, HubTicket, LiveOpen, PeerAuth, PeerHello, ProtocolError,
    SyncBatch, SyncOp, SyncRead, LIVE_METHOD,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::machines::PairedMachine;
use super::{fail, EXIT_UNREACHABLE};
pub use crate::transport::fabric::Refusal;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError {
    #[error("{}: {}", crate::router::error_code_names(.0.code).1, .0.message)]
    Remote(ProtocolError),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Protocol(String),
}

impl RpcError {
    pub(super) fn message(&self) -> &str {
        match self {
            Self::Remote(error) => &error.message,
            Self::Transport(message) | Self::Protocol(message) => message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConnectError {
    #[error("{0}")]
    Unavailable(String),
    #[error("{message}")]
    Refused { reason: Refusal, message: String },
    #[error("{}: {}", crate::router::error_code_names(.0.code).1, .0.message)]
    Rejected(ProtocolError),
    #[error("{0}")]
    Protocol(String),
}

impl ConnectError {
    pub(super) fn credential_rejection(&self) -> Option<&str> {
        match self {
            Self::Refused {
                reason: Refusal::Credential,
                message,
            }
            | Self::Rejected(ProtocolError {
                code: genehub_proto::ErrorCode::Unauthorized,
                message,
            }) => Some(message),
            _ => None,
        }
    }
}

pub(super) use crate::dataplane::endpoint::JSON_CODEC;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) type OpenStream<S = ClientStream> = (genehub_proto::ExchangeResponseHead, S);

pub struct Rpc {
    endpoint: ClientEndpoint,
    // Let the detached monitor keep the carrier alive through stream cancellation.
    transport_monitor: tokio::task::JoinHandle<()>,
    hello: HelloResult,
    live_allowed: bool,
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
        Self::connected(endpoint, monitor, true).await.map(Arc::new)
    }

    pub async fn connect_remote(machine: &PairedMachine) -> Result<Arc<Self>, ConnectError> {
        let machine = machine.clone();
        Self::on_carrier(async move {
            let (endpoint, monitor) = link_up(
                &machine.endpoint,
                route_of(&machine.endpoint)?,
                &machine.secret,
                crate::channel_auth::device_context(&machine.device_id),
                |nonce, proof| PeerAuth::Device {
                    device_id: machine.device_id.clone(),
                    nonce,
                    proof,
                },
            )
            .await?;
            let rpc = Self::connected(endpoint, monitor, true).await?;
            verify_remote_identity(&rpc.hello, &machine)?;
            Ok(rpc)
        })
        .await
    }

    pub(super) async fn dial_hosted(
        ticket: HubTicket,
        dedicated: bool,
    ) -> Result<Arc<Self>, ConnectError> {
        Self::on_carrier(async move {
            let (endpoint, monitor) = link_up(
                &ticket.url,
                &ticket.fabric_route_ticket,
                &ticket.channel_secret,
                crate::channel_auth::hosted_context(&ticket.channel_capability),
                |nonce, proof| PeerAuth::Hosted {
                    capability_id: ticket.channel_capability.clone(),
                    nonce,
                    proof,
                },
            )
            .await?;
            // The hosted ticket and proof authenticate the peer. The Hello fingerprint
            // uses a different digest than the Hub's enrollment fingerprint.
            Self::connected(endpoint, monitor, dedicated).await
        })
        .await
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

    async fn connected(
        data: ClientEndpoint,
        monitor: tokio::task::JoinHandle<()>,
        live_allowed: bool,
    ) -> Result<Self, ConnectError> {
        let identity = exchange(&data, genehub_proto::PROTOCOL_IDENTITY_METHOD, Vec::new())
            .await
            .map_err(|error| match error {
                RpcError::Remote(error) => ConnectError::Rejected(error),
                RpcError::Transport(message) => ConnectError::Unavailable(message),
                RpcError::Protocol(message) => ConnectError::Protocol(message),
            })?;
        Ok(Self {
            endpoint: data,
            transport_monitor: monitor,
            hello: decode_identity(&identity)?,
            live_allowed,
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

    pub(super) async fn action<T: DeserializeOwned>(
        &self,
        name: &str,
        args: Value,
    ) -> Result<T, RpcError> {
        action_on(&self.endpoint, name, args).await
    }

    pub(super) async fn hub_claim(&self) -> Result<HubClaimResult, RpcError> {
        self.action("hub.claimLink", Value::Null).await
    }

    pub(super) async fn follow_live(&self, open: LiveOpen) -> Result<(u64, JsonFrames), RpcError> {
        if !self.live_allowed {
            return Err(RpcError::Transport(
                "a shared connection carries no event stream; connect a dedicated one".into(),
            ));
        }
        let body = serde_json::to_vec(&open)
            .map_err(|error| RpcError::Transport(format!("encode live scope: {error}")))?;
        let (head, stream) = self.open_with_deadline(LIVE_METHOD, Value::Null, body, || "timed out opening live updates".into()).await?;
        if head.metadata["codec"] != JSON_CODEC || head.metadata["sessionId"] != open.session_id {
            return Err(RpcError::Transport("invalid live response".into()));
        }
        let base = head.metadata["baseRevision"]
            .as_u64()
            .ok_or_else(|| RpcError::Transport("missing live base revision".into()))?;
        Ok((base, JsonFrames::new(stream)))
    }

    pub async fn call_envelope(&self, call: &Call) -> Result<Value, RpcError> {
        json_exchange(&self.endpoint, genehub_proto::CALL_METHOD, call).await
    }

    pub(super) async fn read_content(
        &self,
        method: &str,
        args: Value,
    ) -> Result<Vec<Value>, RpcError> {
        json_exchange(&self.endpoint, method, &args).await
    }

    pub(super) async fn read_scope(
        &self,
        scope: &str,
        query: Option<Value>,
    ) -> Result<HashMap<String, Value>, RpcError> {
        let request = scope_body(scope, query, false)?;
        let body = exchange(&self.endpoint, genehub_proto::SYNC_METHOD, request).await?;
        let maximum = scope_frame_limit(scope);
        decode_sync_snapshot(&body, maximum, genehub_proto::MAX_SYNC_READ_BYTES)
            .map_err(|error| RpcError::Transport(format!("decode sync view {scope}: {error:#}")))
    }

    pub(super) async fn watch_scope(
        &self,
        scope: &str,
        query: Option<Value>,
    ) -> Result<OpenStream<JsonFrames>, RpcError> {
        let body = scope_body(scope, query, true)?;
        let (head, stream) = self
            .open_exchange(genehub_proto::SYNC_METHOD, Value::Null, body)
            .await?;
        let mut frames = JsonFrames::new(stream);
        frames.maximum = scope_frame_limit(scope);
        Ok((head, frames))
    }

    pub async fn read_object(&self, scope: &str, query: Option<Value>) -> Result<Value, RpcError> {
        let (key, _) = genehub_proto::registry::view_registration(scope)
            .and_then(|view| view.object)
            .ok_or_else(|| RpcError::Transport(format!("unknown object view {scope}")))?;
        let mut objects = self.read_scope(scope, query).await?;
        let value = objects
            .remove(key)
            .ok_or_else(|| RpcError::Transport(format!("sync object missing in {scope}")))?;
        genehub_proto::session_views::restore_rows(value, objects).map_err(decode_error)
    }

    pub async fn read_data<T: DeserializeOwned>(
        &self,
        scope: &str,
        query: Option<Value>,
    ) -> Result<T, RpcError> {
        serde_json::from_value(self.read_object(scope, query).await?).map_err(decode_error)
    }

    pub async fn open_exchange(
        &self,
        method: &str,
        metadata: Value,
        body: Vec<u8>,
    ) -> Result<OpenStream, RpcError> {
        self.open_with_deadline(method, metadata, body, || format!("timed out waiting for {method}")).await
    }

    async fn open_with_deadline(
        &self,
        method: &str,
        metadata: Value,
        body: Vec<u8>,
        timeout_message: impl FnOnce() -> String,
    ) -> Result<OpenStream, RpcError> {
        let open = async {
            let mut stream = if method == genehub_proto::PTY_METHOD {
                self.endpoint.open_unfinished_stream(method, metadata, body).await
            } else {
                self.endpoint.open_stream(method, metadata, body, None).await
            }
            .map_err(|error| RpcError::Transport(format!("open {method}: {error:#}")))?;
            let mut head = stream
                .response_head()
                .await
                .map_err(|error| RpcError::Transport(format!("{method} head: {error:#}")))?;
            check_status(&mut head)?;
            Ok((head, stream))
        };
        tokio::time::timeout(CALL_TIMEOUT, open)
            .await
            .map_err(|_| RpcError::Transport(timeout_message()))?
    }
}

pub(super) struct JsonFrames {
    stream: crate::dataplane::client::ClientStream,
    buffer: bytes::BytesMut,
    maximum: usize,
}

impl JsonFrames {
    pub(super) fn new(stream: crate::dataplane::client::ClientStream) -> Self {
        Self {
            stream,
            buffer: bytes::BytesMut::new(),
            maximum: 3 * 1024 * 1024,
        }
    }

    pub(super) async fn chunk(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.stream.next_chunk().await.transpose()
    }

    pub(super) async fn next<T: DeserializeOwned>(&mut self) -> anyhow::Result<Option<T>> {
        loop {
            if let Some(frame) = crate::dataplane::frame::json_message(&mut self.buffer, self.maximum, "invalid JSON frame length")? {
                return Ok(Some(frame));
            }
            let Some(chunk) = self.chunk().await? else {
                anyhow::ensure!(self.buffer.is_empty(), "incomplete JSON frame");
                return Ok(None);
            };
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

/// Extracts the first route parameter from a self-hosted rendezvous URL.
fn route_of(endpoint: &str) -> Result<&str, ConnectError> {
    endpoint
        .split_once('?')
        .and_then(|(_, query)| query.split('&').find_map(|pair| pair.strip_prefix("route=")))
        .filter(|route| !route.is_empty())
        .ok_or_else(|| {
            ConnectError::Unavailable(
                "that endpoint names no route; a rendezvous URL is the one the machine printed"
                    .into(),
            )
        })
}

/// Bootstrap connection limited to redeeming its invitation.
pub struct Pairing {
    endpoint: ClientEndpoint,
    _link: tokio::task::JoinHandle<()>,
}

impl Pairing {
    /// Opens the narrow bootstrap connection an invitation authenticates.
    pub async fn open(endpoint: &str, invite_id: &str, secret: &str) -> Result<Self, ConnectError> {
        let (endpoint, link) = link_up(
            endpoint,
            route_of(endpoint)?,
            secret,
            format!("invite:{invite_id}"),
            |nonce, proof| PeerAuth::Invite {
                invite_id: invite_id.to_string(),
                nonce,
                proof,
            },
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
        action_on(
            &self.endpoint,
            "device.claim",
            json!({"code": invite_id, "deviceName": device_name}),
        )
        .await
    }
}

async fn action_on<T: DeserializeOwned>(
    endpoint: &ClientEndpoint,
    name: &str,
    args: Value,
) -> Result<T, RpcError> {
    let call = Call::from_arguments(name, args).map_err(encode_error)?;
    action_data(json_exchange(endpoint, genehub_proto::CALL_METHOD, &call).await?, None)
}

/// Starts an encrypted endpoint after mutual proof. The monitor owns its carrier.
async fn link_up(
    endpoint: &str,
    route_ticket: &str,
    secret: &str,
    context: String,
    authenticate: impl FnOnce(String, String) -> PeerAuth,
) -> Result<(ClientEndpoint, tokio::task::JoinHandle<()>), ConnectError> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let proof = crate::channel_auth::client_proof(secret, &context, &nonce);
    let hello = PeerHello {
        version: genehub_proto::DATA_PLANE_VERSION,
        client_name: format!("{}-cli", crate::channel::CLI_BINARY),
        auth: authenticate(nonce.clone(), proof),
        rtc_supported: false,
    };
    let mut transport_url = crate::http::Url::parse(endpoint)
        .map_err(|error| ConnectError::Protocol(error.to_string()))?;
    let mut route_seen = false;
    let mut other = Vec::new();
    for (key, value) in transport_url.query_pairs().into_owned() {
        if key != "route" {
            other.push((key, value));
        } else if std::mem::replace(&mut route_seen, true) || value != route_ticket {
            return Err(ConnectError::Protocol("ambiguous rendezvous route".into()));
        }
    }
    transport_url.set_query(None);
    if !other.is_empty() {
        transport_url.query_pairs_mut().extend_pairs(other);
    }
    let link = crate::transport::fabric::dial(transport_url.as_str(), route_ticket, &hello)
        .await
        .map_err(dial_refusal)?;
    if link.welcome.version != genehub_proto::DATA_PLANE_VERSION {
        return Err(ConnectError::Protocol(
            "that machine uses a different data-plane version".into(),
        ));
    }
    // Verify the peer's secret even when the relay accepted the route.
    let expected =
        crate::channel_auth::server_proof(secret, &context, &nonce, &link.welcome.server_nonce);
    crate::channel_auth::verify_proof(&expected, &link.welcome.proof).map_err(|_| {
        ConnectError::Protocol(
            "whoever answered at that address could not prove the expected secret".into(),
        )
    })?;
    let key = crate::channel_auth::derive_key(secret, &context, &nonce, &link.welcome.server_nonce);
    let crate::transport::fabric::FabricLink { carrier, pump, .. } = link;
    let (data, endpoint_task) = ClientEndpoint::start(key, carrier);
    let monitor = tokio::spawn(async move {
        let _ = endpoint_task.await;
        drop(pump);
    });
    Ok((data, monitor))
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

fn decode_identity(identity: &[u8]) -> Result<HelloResult, ConnectError> {
    // Report an upgrade for an older or newer peer even if its other fields
    // cannot be decoded by this generation of the CLI.
    let version: genehub_proto::ProtocolIdentity = serde_json::from_slice(identity)
        .map_err(|error| ConnectError::Protocol(error.to_string()))?;
    let advertised = version.web_protocol;
    let required = genehub_proto::WEB_PROTOCOL_VERSION;
    if advertised != required {
        let upgrade = if advertised > required { "CLI" } else { "App" };
        return Err(ConnectError::Protocol(format!(
            "the remote daemon uses WebProtocol v{advertised}; this CLI requires v{required}. Upgrade the {upgrade}."
        )));
    }
    serde_json::from_slice(identity)
        .map_err(|error| ConnectError::Protocol(format!("invalid peer identity: {error}")))
}

/// Check nonempty identity fields when a directly paired peer advertises them.
fn verify_remote_identity(
    hello: &HelloResult,
    machine: &PairedMachine,
) -> Result<(), ConnectError> {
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

fn scope_frame_limit(scope: &str) -> usize {
    crate::dataplane::sync_publication::frame_limit(genehub_proto::registry::view_registration(
        scope,
    ))
}

fn scope_body(scope: &str, query: Option<Value>, watch: bool) -> Result<Vec<u8>, RpcError> {
    serde_json::to_vec(&SyncRead {
        scope: scope.into(),
        query,
        watch,
        known: None,
        known_items: None,
    })
    .map_err(encode_error)
}

pub(super) fn action_data<T: DeserializeOwned>(
    mut reply: Value,
    wrong_kind: Option<&str>,
) -> Result<T, RpcError> {
    let actual = reply["type"].as_str().unwrap_or("unknown reply");
    if actual != "action" {
        let message = wrong_kind.map_or_else(
            || format!("the daemon returned {actual}, expected action"),
            str::to_owned,
        );
        return Err(RpcError::Protocol(message));
    }
    serde_json::from_value(reply["data"].take())
        .map_err(|error| RpcError::Protocol(error.to_string()))
}

fn encode_error(error: serde_json::Error) -> RpcError {
    RpcError::Transport(format!("encode request: {error}"))
}

fn decode_error(error: serde_json::Error) -> RpcError {
    RpcError::Transport(format!("decode reply: {error}"))
}

async fn json_exchange<T: DeserializeOwned>(
    endpoint: &ClientEndpoint,
    method: &str,
    request: &impl serde::Serialize,
) -> Result<T, RpcError> {
    let body = exchange(
        endpoint,
        method,
        serde_json::to_vec(request).map_err(encode_error)?,
    )
    .await?;
    serde_json::from_slice(&body).map_err(decode_error)
}

async fn exchange(
    endpoint: &ClientEndpoint,
    method: &str,
    body: Vec<u8>,
) -> Result<Vec<u8>, RpcError> {
    let payload = genehub_proto::MAX_SYNC_READ_BYTES;
    let wire_limit = if method == genehub_proto::SYNC_METHOD {
        crate::dataplane::sync_publication::wire_limit(payload)
    } else {
        payload + crate::dataplane::frame::MESSAGE_PREFIX_BYTES
    };
    let mut response = tokio::time::timeout(
        CALL_TIMEOUT,
        endpoint.exchange_bounded(
            method,
            Value::Null,
            body,
            Some(CALL_TIMEOUT.as_millis() as u32),
            wire_limit,
        ),
    )
    .await
    .map_err(|_| RpcError::Transport("timed out waiting for a reply".into()))?
    .map_err(|error| RpcError::Transport(format!("data-plane RPC failed: {error:#}")))?;
    check_status(&mut response.head)?;
    Ok(response.body)
}

fn check_status(head: &mut genehub_proto::ExchangeResponseHead) -> Result<(), RpcError> {
    match (head.status, head.error.take()) {
        (_, Some(error)) => Err(RpcError::Remote(error)),
        (200, None) => Ok(()),
        (status, None) => Err(RpcError::Transport(format!(
            "daemon returned HTTP-like status {status} without a protocol error"
        ))),
    }
}

fn decode_sync_snapshot(
    mut body: &[u8],
    maximum_frame: usize,
    mut remaining: usize,
) -> anyhow::Result<HashMap<String, Value>> {
    use crate::dataplane::frame::MESSAGE_PREFIX_BYTES;

    let mut version = None;
    let mut objects = HashMap::new();
    loop {
        let before = body.len();
        let Some(batch) = crate::dataplane::frame::json_message::<SyncBatch>(
            &mut body,
            maximum_frame,
            "invalid JSON frame length",
        )?
        else {
            anyhow::bail!(if body.len() < MESSAGE_PREFIX_BYTES {
                "missing sync length prefix"
            } else {
                "truncated sync snapshot"
            });
        };
        let payload = before - body.len() - MESSAGE_PREFIX_BYTES;
        anyhow::ensure!(
            payload <= remaining,
            "sync publication exceeds total budget"
        );
        remaining -= payload;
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
        if batch.complete {
            anyhow::ensure!(body.is_empty(), "multiple sync snapshots");
            return Ok(objects);
        }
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
    fn finite_sync_charges_all_payload_across_parts() -> anyhow::Result<()> {
        use crate::dataplane::frame::{encode_message, MESSAGE_PREFIX_BYTES};

        let part = SyncBatch {
            version: "snapshot".to_owned(),
            base_version: None,
            reset: true,
            complete: false,
            ops: vec![SyncOp::Put {
                key: "part-a".into(),
                value: json!(1),
            }],
        };
        let first = encode_message(&part)?;
        let second = encode_message(&SyncBatch {
            complete: true,
            ops: vec![SyncOp::Put {
                key: "part-b".into(),
                value: json!(2),
            }],
            ..part
        })?;
        let single = first.len().max(second.len()) - MESSAGE_PREFIX_BYTES;
        let wire = [first, second].concat();
        let body = wire.len() - 2 * MESSAGE_PREFIX_BYTES;
        assert_eq!(decode_sync_snapshot(&wire, single, body)?.len(), 2);
        assert!(decode_sync_snapshot(&wire, single, body - 1).is_err());
        assert!(decode_sync_snapshot(&wire, single - 1, body).is_err());
        Ok(())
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
        for advertised in [
            genehub_proto::WEB_PROTOCOL_VERSION - 1,
            genehub_proto::WEB_PROTOCOL_VERSION + 1,
        ] {
            let identity = serde_json::to_vec(&json!({ "webProtocol": advertised })).unwrap();
            let problem = decode_identity(&identity).unwrap_err().to_string();
            let upgrade = if advertised > genehub_proto::WEB_PROTOCOL_VERSION {
                "CLI"
            } else {
                "App"
            };
            assert!(problem.contains("WebProtocol"), "{problem}");
            assert!(
                problem.ends_with(&format!("Upgrade the {upgrade}.")),
                "{problem}"
            );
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
