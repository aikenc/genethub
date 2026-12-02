//! Endpoint-neutral E2EE logical streams.

mod authenticated_channel;
pub mod client;
pub mod endpoint;
pub mod exec;
pub mod file_read;
pub(crate) mod file_table;
pub mod frame;
pub mod handshake;
pub(crate) mod live;
pub(crate) mod object_versions;
pub mod preview;
mod pty;
pub mod rtc;
pub mod service_preview;
pub(crate) mod stdio_sync;
pub(crate) mod sync;
pub(crate) mod sync_publication;
pub(crate) mod workspace_views;

mod logical_connection;
pub(crate) mod logical_registry;
mod logical_wire;
