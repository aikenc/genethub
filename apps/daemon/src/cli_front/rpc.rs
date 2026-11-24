//! Daemon-local and Fabric CLI connections share the exchange client.

use genehub_proto::{HubTicket, LiveOpen, ProtocolError, SequencedEvent, SessionSnapshot};
use std::sync::Arc;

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
    inner: Arc<rpc_wire::Rpc>,
    shared: bool,
}

impl std::ops::Deref for Rpc {
    type Target = rpc_wire::Rpc;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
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
        let inner = rpc_wire::Rpc::connect_local(state, super::caller_principal()).await?;
        Ok(Self {
            inner: Arc::new(inner),
            shared: false,
        })
    }

    pub async fn connect_remote(machine: &PairedMachine) -> Result<Self, ConnectError> {
        let machine = machine.clone();
        match tokio::spawn(async move { rpc_wire::Rpc::connect_remote(&machine).await }).await {
            Ok(Ok(remote)) => Ok(Self {
                inner: Arc::new(remote),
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
            inner: remote,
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
            inner: remote,
            shared: true,
        }
    }

    pub async fn follow_live(
        &self,
        open: LiveOpen,
    ) -> Result<(SessionSnapshot, Vec<SequencedEvent>, bool), RpcError> {
        if self.shared {
            return Err(RpcError::Transport(
                "a shared connection carries no event stream; connect a dedicated one".into(),
            ));
        }
        self.inner.follow_live(open).await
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
