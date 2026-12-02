//! The GeneHub daemon.
//!
//! Exposed as a library as well as a binary so integration tests can start a
//! real daemon in-process instead of asserting against a mock of one.

pub(crate) mod access;
pub mod adapter;
pub(crate) mod agent_routing;
pub mod agent_space;
pub mod authz;
pub(crate) mod blocking;
pub mod builtin_expert;
pub mod capabilities;
pub mod channel_auth;
pub mod cli_front;
pub mod client_debug;
pub mod config;
pub mod dataplane;
pub mod devices;
pub mod diagnostics;
pub(crate) mod file_access;
pub mod files;
pub(crate) mod fs_cap;
pub(crate) mod fs_stamp;
pub mod git;
pub(crate) mod guest_paths;
pub mod hooks;
pub mod host_pid;
pub(crate) mod host_update;
pub(crate) mod http;
pub mod hub;
pub(crate) mod image_preview;
pub mod isolation;
pub mod link;
pub(crate) mod os_process;
mod preview_certificate;
pub(crate) mod preview_feedback;

#[cfg(test)]
#[path = "../build_support.rs"]
mod build_support;

// The native front door owns the build identity, the on-disk layout, the
// daemon's own lock and the loopback control-plane proofs. Re-exported at the
// paths this crate has always used, so that being a component again is the only
// difference the rest of the code sees (`docs/cli-thin-forwarder.md` §6).
pub use genet_frontdoor::channel;
pub use genet_frontdoor::fs_lock;
pub use genet_frontdoor::lifecycle;
#[cfg(target_family = "wasm")]
pub mod background_worker;
pub mod logs;
#[cfg(target_family = "wasm")]
mod preview_data;
mod preview_directories;
pub mod process;
pub mod processes;
pub mod provider;
pub(crate) mod provider_control;
pub mod pty;
pub mod remote;
pub mod router;
pub mod run;
pub mod session;
pub mod skills;
pub mod space_descriptor;
pub mod speech;
pub mod state;
mod static_preview;
pub mod transfer;
pub mod transport;
pub mod updates;
pub mod version;
pub mod workspace;

use anyhow::Result;

pub use state::{AppState, Shared};

/// A running daemon.
pub struct Daemon {
    pub state: Shared,
    pub port: u16,
    listener: tokio::task::JoinHandle<()>,
    session_deliveries: tokio::task::JoinHandle<()>,
    hook_timer: tokio::task::JoinHandle<()>,
    agent_pushes: tokio::task::JoinHandle<()>,
    space_discovery: tokio::task::JoinHandle<()>,
    static_preview: Option<tokio::task::JoinHandle<()>>,
}

impl Daemon {
    pub async fn start(paths: config::Paths) -> Result<Self> {
        let (state, pty_rx) = AppState::build(paths).await?;
        state
            .diagnostics
            .record("daemon", "lifecycle", "started", None);
        // The machine's administrator is a Space on disk like any other; put it there first.
        builtin_expert::ensure_admin(&state).await;
        // Preserve startup registration: existing on-disk Spaces are available
        // when the endpoint opens. Subsequent discovery never blocks list RPCs.
        state
            .workspaces
            .scan_spaces(&state.paths.root.join("spaces"), true)
            .await;
        let pty = transport::local::pty_fanout(pty_rx);
        // Terminal output only. What the machine volunteers (download
        // progress, Agents, processes) has its own `machine_events` channel,
        // so a burst of output cannot push it out of a slow client's queue.
        let _ = state.fanout.set(pty.clone());
        state.processes.announce_to(state.machine_events.clone());
        let listener = transport::local::serve(state.clone(), pty.clone()).await?;
        state.publish_endpoint(listener.port)?;

        let mut link = link::Link::new(state.paths.clone(), pty.clone());
        link.attach(&state).await;
        let _ = state.link.set(link);
        let static_preview = static_preview::Manager::supervise(&state);

        let mut remote = remote::Remote::new(state.paths.clone(), pty);
        remote.attach(&state).await;
        let _ = state.remote.set(remote);

        // One per-Session dispatcher delivers chat and Human decisions. Slow
        // native handovers run independently rather than blocking other Sessions.
        let session_deliveries = tokio::spawn({
            let state = state.clone();
            async move {
                if let Err(error) = state.sessions.recover_deliveries().await {
                    tracing::error!(%error, "recovering accepted messages failed");
                }
                if let Err(error) = state.sessions.recover_updates(&state).await {
                    tracing::error!(%error, "recovering update handoffs failed");
                }
                // Warm every Agent before the first dispatch: the first tick comes 250ms after a restart,
                // and a route lookup that beats a script's first `state` frame marks the Session paused
                // with `agentTagRouteUnavailable` for a problem that does not exist.
                let _ = state.registry.list(&state.providers().await).await;
                let mut ticks = tokio::time::interval(std::time::Duration::from_millis(250));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticks.tick().await;
                    state.sessions.dispatch_deliveries(&state).await;
                }
            }
        });
        let hook_timer = tokio::spawn(hooks::run_timer(state.clone()));
        let agent_pushes = tokio::spawn(push_agent_changes(state.clone()));
        let space_discovery = tokio::spawn({
            let state = state.clone();
            async move {
                let wake = state.sessions.catalog_wake();
                let mut next_discovery = tokio::time::Instant::now();
                loop {
                    if tokio::time::Instant::now() >= next_discovery {
                        let report = state
                            .workspaces
                            .scan_spaces(&state.paths.root.join("spaces"), false)
                            .await;
                        if !report.terminated.is_empty() {
                            state.hooks.stop(&report.terminated);
                            if let Err(error) =
                                state.sessions.stop_workspaces(&report.terminated).await
                            {
                                tracing::warn!(%error, "stopping a project terminated elsewhere failed");
                            }
                            tracing::info!(
                                members = report.terminated.len(),
                                "a project terminated elsewhere stopped here"
                            );
                        }
                        next_discovery =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                    }
                    if let Err(error) = state.sessions.refresh_catalog(&state.workspaces).await {
                        tracing::warn!(%error, "refreshing directory projection failed");
                    }
                    tokio::select! {
                        _ = tokio::time::sleep_until(next_discovery) => {},
                        _ = wake.notified() => {
                            // Coalesce state boundaries, never token-by-token
                            // fanout or a queue on the Agent's publish path.
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        });
        Ok(Daemon {
            session_deliveries,
            hook_timer,
            agent_pushes,
            space_discovery,
            static_preview,
            state,
            port: listener.port,
            listener: listener.handle,
        })
    }

    pub fn websocket_url(&self) -> String {
        self.websocket_admission().url
    }

    pub fn websocket_admission(&self) -> genet_frontdoor::proof::LocalWebSocketAdmission {
        genet_frontdoor::proof::websocket_admission(
            self.port,
            &self.state.token,
            crate::host_pid::current(),
            &self.state.machine.machine_id,
            &self.state.machine.fingerprint(),
        )
    }

    /// Stops accepting connections and tears down every child process.
    ///
    /// Ordering matters: sessions first, so agents get their shutdown before
    /// the runtime goes away and leaves them orphaned.
    pub async fn shutdown(self) {
        // Registry shutdown can end an Agent before its Live is visited below.
        // Fence every Session first so those events cannot persist a crash pause.
        self.state.sessions.prepare_shutdown().await;
        self.session_deliveries.abort();
        let _ = self.session_deliveries.await;
        self.space_discovery.abort();
        let _ = self.space_discovery.await;
        self.hook_timer.abort();
        let _ = self.hook_timer.await;
        self.agent_pushes.abort();
        let _ = self.agent_pushes.await;
        if let Some(supervisor) = self.static_preview {
            supervisor.abort();
            let _ = supervisor.await;
            self.state.static_preview.stop().await;
        }
        // Fence expected Agent exits before either concurrent shutdown branch
        // can close a script host. Otherwise the pump records AgentCrashed,
        // pauses durable inputs, and a successful self-update cannot resume.
        self.state.sessions.prepare_shutdown().await;
        // Script Agents first and alongside: stopping one takes the process
        // away before anything waits on it, so closing its sessions fails
        // fast instead of spending a deadline on a script that stopped
        // reading — longer than the host waits for this daemon to exit.
        tokio::join!(
            self.state.registry.shutdown(),
            self.state.sessions.shutdown()
        );
        self.state.terminals.close_all().await;
        if let Some(link) = self.state.link.get() {
            link.stop().await;
        }
        if let Some(remote) = self.state.remote.get() {
            remote.stop().await;
        }
        self.listener.abort();
        let _ = std::fs::remove_file(self.state.paths.endpoint_file());
    }
}

/// Tells every connected client when an Agent's state changes, and hands an
/// Agent-level request to the clients allowed to answer it. Bursts (a job
/// streaming its log) collapse into one list push per interval.
async fn push_agent_changes(state: Shared) {
    use adapter::script::RegistryEvent;
    use sha2::{Digest, Sha256};
    let mut events = state.registry.subscribe();
    // Keep one fixed-size fingerprint, not another full catalog per peer.
    // Request open/close events below retain their independent delivery.
    let mut last_snapshot: Option<[u8; 32]> = None;
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => RegistryEvent::Changed,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        };
        match event {
            RegistryEvent::RequestOpened(request) => {
                state.push(genehub_proto::ServerFrame::AgentRequestOpened { request });
            }
            RegistryEvent::RequestClosed {
                agent_id,
                request_id,
            } => {
                state.push(genehub_proto::ServerFrame::AgentRequestClosed {
                    agent_id,
                    request_id,
                });
            }
            RegistryEvent::Changed => {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                while let Ok(next) = events.try_recv() {
                    match next {
                        RegistryEvent::RequestOpened(request) => {
                            state.push(genehub_proto::ServerFrame::AgentRequestOpened { request })
                        }
                        RegistryEvent::RequestClosed {
                            agent_id,
                            request_id,
                        } => state.push(genehub_proto::ServerFrame::AgentRequestClosed {
                            agent_id,
                            request_id,
                        }),
                        RegistryEvent::Changed => {}
                    }
                }
                let agents = router::agent_infos(&state, false).await;
                // Registry changes can yield the same public snapshot again.
                // Repeated full catalogs compete with RPCs on every peer.
                if let Ok(encoded) = serde_json::to_vec(&agents) {
                    let fingerprint: [u8; 32] = Sha256::digest(&encoded).into();
                    if last_snapshot == Some(fingerprint) {
                        continue;
                    }
                    last_snapshot = Some(fingerprint);
                } else {
                    // Fingerprinting must not suppress the normal publication
                    // path if serialization is unavailable.
                    last_snapshot = None;
                }
                state.push(genehub_proto::ServerFrame::AgentsChanged { agents });
            }
        }
    }
}
