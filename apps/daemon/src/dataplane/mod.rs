//! Endpoint-neutral E2EE logical streams.

mod authenticated_channel;
pub mod client;
pub mod endpoint;
pub(crate) mod sync;
pub(crate) mod workspace_views;
pub mod exec;
pub mod file_read;
mod live;
mod pty;
pub mod frame;
pub mod handshake;
pub mod preview;
pub mod rtc;
pub mod service_preview;

mod logical_connection;
pub(crate) mod logical_registry;
mod logical_wire;
