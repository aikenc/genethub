//! In-process RPC used by `cli_front` verbs.
//!
//! Local calls go through `router::handle` on this daemon. They never open a
//! second loopback WebSocket. Remote calls (`--machine`, Hub ticket, pairing)
//! leave this machine as Fabric peer links — the same client on a native build
//! and inside the component, because the guest opens its own `wss://` now
//! (`transport/ws.rs`). The CLI process is not an endpoint on either path.

use genehub_proto::{
    HelloResult, HubTicket, ProtocolError, Reply, Request, SequencedEvent, ShellFrame,
    ShellRunRequest, TransportKind,
};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::router::{self, SideEffect};
use crate::state::Shared;

use super::machines::PairedMachine;
use super::rpc_wire;
pub use super::rpc_wire::Pairing;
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

pub struct Rpc {
    inner: Inner,
    /// Other commands may be using the same connection. Its event stream
    /// belongs to the peer, not to one command, so a shared one never opens it.
    shared: bool,
}

enum Inner {
    Local(Box<Local>),
    Remote(Arc<rpc_wire::Rpc>),
}

struct Local {
    state: Shared,
    hello: HelloResult,
    events: Mutex<mpsc::UnboundedReceiver<Payload>>,
    event_tx: mpsc::UnboundedSender<Payload>,
}

impl Rpc {
    pub async fn connect_or_exit() -> Result<Self, i32> {
        match Self::connect().await {
            Ok(rpc) => Ok(rpc),
            Err(error) => Err(fail(
                "daemon_unreachable",
                &format!("{error}; run `{} daemon start`", crate::channel::CLI_BINARY),
                EXIT_UNREACHABLE,
            )),
        }
    }

    pub async fn connect() -> Result<Self, ConnectError> {
        let state = super::local_state().map_err(ConnectError::Unavailable)?;
        let principal = super::caller_principal();
        let handled = tokio::spawn({
            let state = state.clone();
            let principal = principal.clone();
            async move {
                router::handle(
                    &state,
                    TransportKind::Loopback,
                    &principal,
                    Request::ConnectionIdentity,
                )
                .await
            }
        })
        .await
        .map_err(|error| ConnectError::Unavailable(format!("identity task failed: {error}")))?;
        let hello = match handled.reply {
            Ok(Reply::Hello(hello)) => hello,
            Ok(other) => {
                return Err(ConnectError::Protocol(format!(
                    "unexpected identity reply: {other:?}"
                )))
            }
            Err(error) => return Err(ConnectError::Rejected(error)),
        };
        let (event_tx, events) = mpsc::unbounded_channel();
        Ok(Self {
            inner: Inner::Local(Box::new(Local {
                state,
                hello,
                events: Mutex::new(events),
                event_tx,
            })),
            shared: false,
        })
    }

    pub async fn connect_remote(machine: &PairedMachine) -> Result<Self, ConnectError> {
        let machine = machine.clone();
        match tokio::spawn(async move { rpc_wire::Rpc::connect_remote(&machine).await }).await {
            Ok(Ok(remote)) => Ok(Self {
                inner: Inner::Remote(Arc::new(remote)),
                shared: false,
            }),
            Ok(Err(error)) => Err(error),
            Err(join) => Err(ConnectError::Unavailable(format!(
                "remote connect task failed: {join}"
            ))),
        }
    }

    pub(super) fn from_hosted(remote: Arc<rpc_wire::Rpc>) -> Self {
        Self {
            inner: Inner::Remote(remote),
            shared: false,
        }
    }

    pub(super) async fn dial_hosted(
        ticket: &HubTicket,
    ) -> Result<Arc<rpc_wire::Rpc>, ConnectError> {
        let ticket = ticket.clone();
        match tokio::spawn(async move { rpc_wire::Rpc::connect_hosted(&ticket).await }).await {
            Ok(Ok(remote)) => Ok(Arc::new(remote)),
            Ok(Err(error)) => Err(error),
            Err(join) => Err(ConnectError::Unavailable(format!(
                "remote connect task failed: {join}"
            ))),
        }
    }

    pub(super) fn shared(remote: Arc<rpc_wire::Rpc>) -> Self {
        Self {
            inner: Inner::Remote(remote),
            shared: true,
        }
    }

    pub fn hello(&self) -> &HelloResult {
        match &self.inner {
            Inner::Local(local) => &local.hello,
            Inner::Remote(remote) => remote.hello(),
        }
    }

    pub async fn call(&self, request: Request) -> Result<Reply, RpcError> {
        match &self.inner {
            Inner::Local(local) => {
                let state = local.state.clone();
                let principal = super::caller_principal();
                let observe = crate::diagnostics::work::enabled();
                let started = observe.then(std::time::Instant::now);
                let operation = match &request {
                    Request::WorkspaceList => "workspace.list",
                    Request::SessionList { .. } => "session.list",
                    Request::SessionPage { .. } => "session.page",
                    Request::SessionChanges { .. } => "session.changes",
                    _ => "other",
                };
                let handled = tokio::spawn(async move {
                    router::handle(&state, TransportKind::Loopback, &principal, request).await
                })
                .await
                .map_err(|error| RpcError::Transport(format!("rpc task failed: {error}")))?;
                if let Some(elapsed) = started.map(|started| started.elapsed()) {
                    if elapsed.as_secs() >= 1 {
                        tracing::warn!(
                            event = "cli_rpc_slow",
                            operation,
                            elapsed_ms = elapsed.as_millis() as u64,
                            "local CLI request exceeded one second"
                        );
                    }
                }
                if let SideEffect::Subscribe {
                    session_id,
                    receiver,
                } = handled.effect
                {
                    pump_subscription(session_id, receiver, local.event_tx.clone());
                }
                handled.reply.map_err(RpcError::Remote)
            }
            Inner::Remote(remote) => remote.call(request).await,
        }
    }

    pub async fn watch_events(&self) -> Result<(), RpcError> {
        match &self.inner {
            Inner::Local(_) => Ok(()),
            Inner::Remote(_) if self.shared => Err(RpcError::Transport(
                "a shared connection carries no event stream; connect a dedicated one".into(),
            )),
            Inner::Remote(_) => Ok(()),
        }
    }

    pub async fn next_event(&self) -> Option<Payload> {
        match &self.inner {
            Inner::Local(local) => local.events.lock().await.recv().await,
            Inner::Remote(remote) => remote.next_event().await,
        }
    }

    /// A data stream on another machine. This daemon is never its own
    /// source: a local file needs no transfer.
    pub async fn open_data_stream(
        &self,
        method: &str,
        metadata: serde_json::Value,
    ) -> Result<
        (
            genehub_proto::ExchangeResponseHead,
            crate::dataplane::client::ClientStream,
        ),
        RpcError,
    > {
        match &self.inner {
            Inner::Local(_) => Err(RpcError::Transport(format!(
                "{method} needs another machine; this one is local"
            ))),
            Inner::Remote(remote) => remote.open_data_stream(method, metadata).await,
        }
    }

    pub async fn run_command(
        &self,
        request: &ShellRunRequest,
        stdin: Vec<u8>,
    ) -> Result<Running, RpcError> {
        match &self.inner {
            Inner::Local(local) => {
                let principal = super::caller_principal();
                let started =
                    crate::dataplane::exec::start(&local.state, &principal, request.clone(), stdin)
                        .await
                        .map_err(RpcError::Remote)?;
                Ok(Running {
                    inner: RunningInner::Local {
                        frames: started.frames,
                    },
                })
            }
            Inner::Remote(remote) => {
                let running = remote.run_command(request, stdin).await?;
                Ok(Running {
                    inner: RunningInner::Remote(running),
                })
            }
        }
    }
}

fn pump_subscription(
    session_id: String,
    mut receiver: broadcast::Receiver<SequencedEvent>,
    events: mpsc::UnboundedSender<Payload>,
) {
    tokio::spawn(async move {
        loop {
            let payload = match receiver.recv().await {
                Ok(event) => Payload::Event(event),
                Err(broadcast::error::RecvError::Lagged(missed)) => Payload::Desync {
                    session_id: session_id.clone(),
                    missed,
                },
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if events.send(payload).is_err() {
                return;
            }
        }
    });
}

pub struct Running {
    inner: RunningInner,
}

enum RunningInner {
    Local { frames: mpsc::Receiver<ShellFrame> },
    Remote(rpc_wire::Running),
}

impl Running {
    pub async fn next(&mut self) -> Option<ShellFrame> {
        match &mut self.inner {
            RunningInner::Local { frames } => frames.recv().await,
            RunningInner::Remote(running) => running.next().await,
        }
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
