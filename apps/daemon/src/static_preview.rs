//! Control plane for independent static previews. The native worker owns the
//! TLS private key, browser connections and a dedicated Fabric uplink.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(target_family = "wasm"))]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(not(target_family = "wasm"))]
use crate::dataplane::stdio_sync::{write_frame, StdioSyncBridge};
use anyhow::{bail, Context, Result};
use genehub_proto::StaticPreviewGrant;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use uuid::Uuid;

use crate::authz::Principal;
use crate::config::Enrollment;
use crate::dataplane::endpoint::PeerAccess;
use crate::hub;
#[cfg(not(target_family = "wasm"))]
use crate::os_process::{Child, ChildStdin, ChildStdout, Command};
use crate::preview_certificate::{self, Material};
use crate::state::Shared;
use crate::workspace::ResolvedWorkspacePath;
#[cfg(target_family = "wasm")]
use genet_wasi::wit::genehub::host::worker as background;

const START_TIMEOUT: Duration = Duration::from_secs(12);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const VIEW_SECONDS: u64 = 900;
const MAX_VIEWS: usize = 64;

#[derive(Clone)]
struct LocalConfig {
    #[cfg(not(target_family = "wasm"))]
    cli: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    managed_suffix: Option<String>,
    certificate_expiry: Option<i64>,
    #[cfg(target_family = "wasm")]
    static_threads: usize,
    #[cfg(target_family = "wasm")]
    run_threads: bool,
}

impl LocalConfig {
    fn read() -> Option<Self> {
        if std::env::var("GENEHUB_PREVIEW_ENABLED").as_deref() != Ok("1") {
            return None;
        }
        let file = |name| {
            let path = PathBuf::from(std::env::var_os(name)?);
            path.is_absolute().then_some(path)
        };
        Self::with_files(
            file("GENEHUB_PREVIEW_TLS_CERT")?,
            file("GENEHUB_PREVIEW_TLS_KEY")?,
        )
    }

    fn with_files(cert: PathBuf, key: PathBuf) -> Option<Self> {
        #[cfg(not(target_family = "wasm"))]
        let cli = PathBuf::from(std::env::var_os("GENEHUB_CLI")?);
        #[cfg(not(target_family = "wasm"))]
        if !cli.is_absolute() {
            return None;
        }
        #[cfg(target_family = "wasm")]
        let static_threads = std::env::var("GENEHUB_PREVIEW_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&value| value <= 5)
            .unwrap_or(1);
        Some(Self {
            // The native host injects the verified front door into the guest
            // as GENEHUB_CLI. Its own startup override is host-only.
            #[cfg(not(target_family = "wasm"))]
            cli,
            cert,
            key,
            managed_suffix: None,
            certificate_expiry: None,
            #[cfg(target_family = "wasm")]
            static_threads,
            #[cfg(target_family = "wasm")]
            run_threads: match std::env::var("GENEHUB_PREVIEW_SERVICE_THREADS").as_deref() {
                Ok("0") => false,
                Ok("1") => true,
                _ => static_threads > 0,
            },
        })
    }

    fn managed(material: Material) -> Option<Self> {
        let mut config = Self::with_files(material.cert, material.key)?;
        config.managed_suffix = Some(material.suffix);
        config.certificate_expiry = Some(material.expires_at_ms);
        Some(config)
    }
}

pub(crate) fn enabled(state: &Shared) -> bool {
    LocalConfig::read().is_some() || automatic(state)
}

pub(crate) fn automatic(state: &Shared) -> bool {
    state
        .static_preview
        .managed_available
        .load(Ordering::Acquire)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Uplink {
    url: String,
    ticket: String,
    suffix: String,
    workbench_origin: String,
    port: u16,
}

pub(crate) struct Site {
    workspace: PathBuf,
    absolute_root: PathBuf,
    root: String,
    entry: String,
}

pub(crate) struct OpenOptions<'a> {
    pub(crate) share: Option<(&'a str, i64, ShareScope)>,
    pub(crate) peer: Option<PeerAccess>,
    pub(crate) principal: Principal,
    pub(crate) service: Option<serde_json::Value>,
    pub(crate) document_suffix: Option<&'a str>,
    pub(crate) review: bool,
}

pub(crate) enum ShareScope {
    Files(Vec<String>),
    Directories(Vec<String>),
}

pub(crate) fn wire_path(path: &Path) -> Result<String> {
    let mut components = Vec::new();
    for piece in path.components() {
        let std::path::Component::Normal(name) = piece else {
            bail!("invalid preview path");
        };
        let name = name.to_str().context("preview path is not UTF-8")?;
        if name.starts_with('.') || name.contains('\\') {
            bail!("invalid preview path");
        }
        components.push(name);
    }
    Ok(components.join("/"))
}

impl Site {
    pub(crate) fn resolve(file: ResolvedWorkspacePath) -> Result<Self> {
        let parent = file
            .relative
            .parent()
            .context("preview entry is missing its parent")?
            .to_owned();
        Self::with_root(file, &parent)
    }

    pub(crate) fn with_root(file: ResolvedWorkspacePath, root: &Path) -> Result<Self> {
        let entry = file
            .relative
            .strip_prefix(root)
            .context("entry outside preview site")?;
        if !entry
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                ["html", "htm"]
                    .iter()
                    .any(|value| extension.eq_ignore_ascii_case(value))
            })
        {
            bail!("独立预览需要 HTML 入口");
        }
        Ok(Self {
            absolute_root: file.root.join(root),
            workspace: file.root,
            root: wire_path(root)?,
            entry: wire_path(entry)?,
        })
    }

    pub(crate) fn resource(&self, absolute: &Path) -> Result<String> {
        wire_path(
            absolute
                .strip_prefix(&self.absolute_root)
                .context("资源超出预览目录")?,
        )
    }
}

struct Worker {
    #[cfg(target_family = "wasm")]
    instance: Execution,
    #[cfg(target_family = "wasm")]
    extra_workers: HashMap<Executor, Execution>,
    #[cfg(target_family = "wasm")]
    config: LocalConfig,
    #[cfg(not(target_family = "wasm"))]
    child: Child,
    #[cfg(not(target_family = "wasm"))]
    input: ChildStdin,
    #[cfg(not(target_family = "wasm"))]
    output: StdioSyncBridge<ChildStdout>,
    suffix: String,
    workbench_origin: String,
    port: u16,
    enrollment: Enrollment,
    cert: PathBuf,
    certificate_expiry: Option<i64>,
    views: HashMap<String, Lease>,
    usable: bool,
}

#[cfg(target_family = "wasm")]
enum Execution {
    Thread(background::Instance),
    Inline {
        outgoing: tokio::sync::mpsc::Sender<Vec<u8>>,
        incoming: tokio::sync::mpsc::Receiver<Vec<u8>>,
    },
}

#[cfg(target_family = "wasm")]
impl Execution {
    fn start(config: &LocalConfig, suffix: &str, role: &str) -> Result<Self> {
        let cert = config.cert.to_string_lossy().into_owned();
        let key = config.key.to_string_lossy().into_owned();
        if config.static_threads == 0 && role == "preview" {
            let (outgoing, commands) = tokio::sync::mpsc::channel(2);
            let (replies, incoming) = tokio::sync::mpsc::channel(2);
            let suffix = suffix.to_owned();
            tokio::spawn(async move {
                let _ = crate::preview_data::run_guest(
                    &cert,
                    &key,
                    &suffix,
                    crate::preview_data::guest_control::Port::Local {
                        incoming: commands,
                        outgoing: replies,
                    },
                    true,
                )
                .await;
            });
            return Ok(Self::Inline { outgoing, incoming });
        }
        background::start(role, &[cert, key, suffix.to_owned()])
            .map(Self::Thread)
            .map_err(anyhow::Error::msg)
    }

    fn closed(&self) -> bool {
        match self {
            Self::Thread(instance) => instance.closed(),
            Self::Inline { outgoing, .. } => outgoing.is_closed(),
        }
    }

    fn id(&self) -> Option<u64> {
        match self {
            Self::Thread(instance) => Some(instance.id()),
            Self::Inline { .. } => None,
        }
    }

    async fn command(&mut self, command: &Value) -> Result<bool> {
        self.send(serde_json::to_vec(command)?)?;
        let reply = tokio::time::timeout(START_TIMEOUT, self.receive()).await??;
        let reply: Value = serde_json::from_slice(&reply)?;
        reply
            .get("ok")
            .and_then(Value::as_bool)
            .context("invalid preview worker response")
    }

    fn send(&self, bytes: Vec<u8>) -> Result<()> {
        match self {
            Self::Thread(instance) => instance.send(&bytes).map_err(anyhow::Error::msg),
            Self::Inline { outgoing, .. } => outgoing
                .try_send(bytes)
                .map_err(|_| anyhow::anyhow!("inline preview mailbox closed or full")),
        }
    }

    async fn receive(&mut self) -> Result<Vec<u8>> {
        match self {
            Self::Thread(instance) => loop {
                if let Some(bytes) = instance.receive().map_err(anyhow::Error::msg)? {
                    return Ok(bytes);
                }
                genet_wasi::poll::idle().await;
            },
            Self::Inline { incoming, .. } => {
                incoming.recv().await.context("inline preview stopped")
            }
        }
    }
}

#[cfg(target_family = "wasm")]
#[derive(Clone, PartialEq, Eq, Hash)]
enum Executor {
    Static(usize),
    Service(String),
}

struct Lease {
    #[cfg(target_family = "wasm")]
    executor: Option<(Executor, u64)>,
    share: Option<String>,
    expires: Instant,
    peer: Option<PeerAccess>,
    principal: Principal,
    code_digest: [u8; 32],
}

fn view_lifetime(
    state: &Shared,
    share_expires_at: Option<i64>,
    peer: Option<&PeerAccess>,
) -> Result<Duration> {
    let mut ttl = Duration::from_secs(VIEW_SECONDS);
    if let Some(deadline) = share_expires_at {
        let remaining = deadline.saturating_sub(chrono::Utc::now().timestamp_millis());
        if remaining <= 0 {
            bail!("分享链接已到期");
        }
        ttl = ttl.min(Duration::from_millis(remaining as u64));
    }
    if let Some(peer) = peer {
        if revoked(peer, state) {
            bail!("预览授权已失效");
        }
        if let Some(deadline) = peer.authorization_expires_at {
            ttl = ttl.min(deadline.saturating_duration_since(std::time::Instant::now()));
        }
    }
    Ok(ttl)
}

fn revoked(peer: &PeerAccess, state: &Shared) -> bool {
    peer.hosted_authority
        .as_ref()
        .is_some_and(|active| !active.load(Ordering::Acquire))
        || peer
            .device_id
            .as_deref()
            .is_some_and(|id| !state.devices.authorized(id))
        || peer
            .authorization_expires_at
            .is_some_and(|deadline| deadline <= std::time::Instant::now())
}

// Each hostname owns a single grant for its entire lifetime.
fn grant_batch(host: &str, grant: Option<Value>) -> Value {
    let reset = grant.is_some();
    let key = host.to_owned();
    let (version, base_version, op) = match grant {
        Some(value) => (
            host.to_owned(),
            None,
            genehub_proto::SyncOp::Put { key, value },
        ),
        None => (
            format!("{host}:closed"),
            Some(host.to_owned()),
            genehub_proto::SyncOp::Remove { key },
        ),
    };
    json!(genehub_proto::SyncBatch {
        version,
        base_version,
        reset,
        complete: true,
        ops: vec![op]
    })
}

impl Worker {
    async fn start(config: &LocalConfig, enrollment: Enrollment, uplink: &Uplink) -> Result<Self> {
        #[cfg(target_family = "wasm")]
        let instance = Execution::start(config, &uplink.suffix, "preview")?;
        #[cfg(not(target_family = "wasm"))]
        let (child, input, output) = {
            let mut command = Command::new(crate::guest_paths::host_path(&config.cli));
            command
                .arg("static-preview-worker")
                .arg(crate::guest_paths::host_path(&config.cert))
                .arg(crate::guest_paths::host_path(&config.key))
                .arg(&uplink.suffix)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = command.spawn().context("启动独立预览服务失败")?;
            let input = child.stdin.take().context("missing preview worker input")?;
            let output = StdioSyncBridge::new(
                child
                    .stdout
                    .take()
                    .context("missing preview worker output")?,
                64 * 1024,
            );
            (child, input, output)
        };
        let mut worker = Self {
            #[cfg(target_family = "wasm")]
            instance,
            #[cfg(target_family = "wasm")]
            extra_workers: HashMap::new(),
            #[cfg(target_family = "wasm")]
            config: config.clone(),
            #[cfg(not(target_family = "wasm"))]
            child,
            #[cfg(not(target_family = "wasm"))]
            input,
            #[cfg(not(target_family = "wasm"))]
            output,
            suffix: uplink.suffix.clone(),
            workbench_origin: uplink.workbench_origin.clone(),
            port: uplink.port,
            enrollment,
            cert: config.cert.clone(),
            certificate_expiry: config.certificate_expiry,
            views: HashMap::new(),
            usable: true,
        };
        if worker
            .read()
            .await?
            .get("port")
            .and_then(Value::as_u64)
            .is_none_or(|port| port == 0 || port > 65535)
        {
            bail!("独立预览服务未就绪");
        }
        #[cfg(target_family = "wasm")]
        for index in 1..config.static_threads {
            worker.prepare_executor(&Executor::Static(index)).await?;
        }
        worker.join(uplink).await?;
        Ok(worker)
    }

    #[cfg(not(target_family = "wasm"))]
    async fn read(&mut self) -> Result<Value> {
        let line = tokio::time::timeout(START_TIMEOUT, self.output.read(true))
            .await??
            .context("独立预览服务已退出")?;
        Ok(serde_json::from_slice(line)?)
    }

    #[cfg(target_family = "wasm")]
    async fn read(&mut self) -> Result<Value> {
        let bytes = tokio::time::timeout(START_TIMEOUT, self.instance.receive()).await??;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn exited(&mut self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        return !matches!(self.child.try_wait(), Ok(None));
        #[cfg(target_family = "wasm")]
        return self.instance.closed();
    }

    async fn command(&mut self, command: Value) -> Result<bool> {
        self.usable = false;
        #[cfg(target_family = "wasm")]
        let ok = self.instance.command(&command).await?;
        #[cfg(not(target_family = "wasm"))]
        let ok = {
            tokio::time::timeout(START_TIMEOUT, write_frame(&mut self.input, &command)).await??;
            self.read()
                .await?
                .get("ok")
                .and_then(Value::as_bool)
                .context("invalid preview worker response")?
        };
        self.usable = true;
        Ok(ok)
    }

    #[cfg(target_family = "wasm")]
    async fn prepare_executor(&mut self, executor: &Executor) -> Result<&mut Execution> {
        if !self.extra_workers.contains_key(executor) {
            let mut execution = Execution::start(&self.config, &self.suffix, "preview-executor")?;
            let ready = tokio::time::timeout(START_TIMEOUT, execution.receive()).await??;
            let ready: Value = serde_json::from_slice(&ready)?;
            if ready.get("port").and_then(Value::as_u64) != Some(0) {
                bail!("预览工作线程尚未就绪");
            }
            self.extra_workers.insert(executor.clone(), execution);
        }
        self.extra_workers
            .get_mut(executor)
            .context("预览工作线程尚未就绪")
    }

    #[cfg(target_family = "wasm")]
    fn executor_for(&self, site: &Site, service: Option<&Value>) -> Option<Executor> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        if self.config.run_threads {
            if let Some(run) = service.and_then(|value| value["runId"].as_str()) {
                return Some(Executor::Service(run.to_owned()));
            }
        }
        if self.config.static_threads <= 1 {
            return None;
        }
        let mut hash = DefaultHasher::new();
        site.absolute_root.hash(&mut hash);
        let index = (hash.finish() % self.config.static_threads as u64) as usize;
        (index != 0).then_some(Executor::Static(index))
    }

    #[cfg(target_family = "wasm")]
    async fn open_routed(
        &mut self,
        executor: &Executor,
        host: &str,
        command: &Value,
    ) -> Result<u64> {
        let target = self.prepare_executor(executor).await?;
        match target.command(command).await {
            Ok(true) => {}
            result => {
                if result.is_err() {
                    self.extra_workers.remove(executor);
                }
                bail!("预览工作线程拒绝了视图");
            }
        }
        let id = target.id().context("预览工作线程没有路由句柄")?;
        if !self
            .command(json!({"op":"route","host":host,"target":id}))
            .await?
        {
            if let Some(target) = self.extra_workers.get_mut(executor) {
                let _ = target.command(&grant_batch(host, None)).await;
            }
            bail!("独立预览无法路由到工作线程");
        }
        Ok(id)
    }

    fn serving_lease(&self, lease: &Lease) -> bool {
        #[cfg(target_family = "wasm")]
        return lease.executor.as_ref().is_none_or(|(executor, id)| {
            self.extra_workers
                .get(executor)
                .is_some_and(|worker| worker.id() == Some(*id) && !worker.closed())
        });
        #[cfg(not(target_family = "wasm"))]
        {
            let _ = lease;
            true
        }
    }

    fn collect_idle(&mut self) {
        #[cfg(target_family = "wasm")]
        self.extra_workers.retain(|executor, _| {
            matches!(executor, Executor::Static(_))
                || self.views.values().any(|lease| {
                    lease
                        .executor
                        .as_ref()
                        .is_some_and(|(key, _)| key == executor)
                })
        });
    }

    async fn join(&mut self, uplink: &Uplink) -> Result<()> {
        if uplink.suffix != self.suffix
            || uplink.workbench_origin != self.workbench_origin
            || uplink.port != self.port
        {
            self.usable = false;
            bail!("独立预览入口配置已经变更");
        }
        if !self
            .command(json!({"op":"join_relay","url":uplink.url,"ticket":uplink.ticket}))
            .await?
        {
            bail!("独立预览中转未接通");
        }
        Ok(())
    }

    fn belongs_to(&self, enrollment: &Enrollment) -> bool {
        self.enrollment.daemon_id == enrollment.daemon_id
            && self.enrollment.hub_url == enrollment.hub_url
            && self.enrollment.secret == enrollment.secret
    }

    async fn close_view(&mut self, host: &str) -> Result<()> {
        let command = grant_batch(host, None);
        #[cfg(target_family = "wasm")]
        if let Some((executor, id)) = self
            .views
            .get(host)
            .and_then(|lease| lease.executor.clone())
        {
            if let Some(target) = self
                .extra_workers
                .get_mut(&executor)
                .filter(|target| target.id() == Some(id))
            {
                if !matches!(target.command(&command).await, Ok(true)) {
                    self.extra_workers.remove(&executor);
                }
            }
        }
        if !self.command(command).await? {
            self.usable = false;
            bail!("独立预览服务无法关闭视图");
        }
        self.views.remove(host);
        self.collect_idle();
        Ok(())
    }

    async fn retire(self) {
        let enrollment = self.enrollment.clone();
        let hosts = self.views.keys().cloned().collect();
        // Drop the IPC and kill the worker before waiting on Hub cleanup.
        drop(self);
        remove_routes(&enrollment, hosts).await;
    }
}

async fn remove_routes(enrollment: &Enrollment, hosts: Vec<String>) {
    use futures_util::StreamExt;
    if hosts.is_empty() {
        return;
    }
    let hub = hub::Client::new(&enrollment.hub_url);
    let requests = futures_util::stream::iter(hosts)
        .map(|host| {
            let hub = &hub;
            async move {
                let _ = hub.remove_preview_view(enrollment, &host).await;
            }
        })
        .buffer_unordered(8)
        .for_each(|_| std::future::ready(()));
    let _ = tokio::time::timeout(Duration::from_secs(3), requests).await;
}

async fn current_enrollment(state: &Shared) -> Option<Enrollment> {
    state.link.get()?.preview_enrollment().await.ok()
}

#[derive(Default)]
pub(crate) struct Manager {
    worker: Mutex<Option<Worker>>,
    enrollment_changed: Notify,
    managed_available: AtomicBool,
}

impl Manager {
    pub(crate) fn supervise(state: &Shared) -> Option<tokio::task::JoinHandle<()>> {
        if std::env::var("GENEHUB_PREVIEW_ENABLED").as_deref() == Ok("0") {
            return None;
        }
        let state = state.clone();
        Some(tokio::spawn(async move {
            let mut retry_delay = MAINTENANCE_INTERVAL;
            let mut cached = None;
            let mut identity = None;
            let mut check_at = Instant::now();
            loop {
                let manager = &state.static_preview;
                let enrollment = current_enrollment(&state).await;
                let current_identity = enrollment.as_ref().map(preview_certificate::binding);
                if current_identity != identity {
                    cached = enrollment
                        .as_ref()
                        .and_then(|enrollment| preview_certificate::cached(&state, enrollment));
                    identity = current_identity;
                    check_at = Instant::now();
                    manager
                        .managed_available
                        .store(cached.is_some(), Ordering::Release);
                }
                let legacy = LocalConfig::read();
                if legacy.is_none() && Instant::now() >= check_at {
                    if let Some(enrollment) = &enrollment {
                        match hub::Client::new(&enrollment.hub_url)
                            .preview_certificate(enrollment)
                            .await
                        {
                            Ok(Some(Some(envelope))) => {
                                manager.managed_available.store(true, Ordering::Release);
                                if let Ok(material) =
                                    preview_certificate::install(&state, enrollment, envelope, true)
                                {
                                    let remaining = material.expires_at_ms
                                        - chrono::Utc::now().timestamp_millis();
                                    let near_expiry = remaining < 7 * 86_400_000;
                                    cached = Some(material);
                                    check_at = Instant::now()
                                        + Duration::from_secs(if near_expiry { 60 } else { 1800 });
                                }
                            }
                            Ok(Some(None)) => {
                                manager.managed_available.store(true, Ordering::Release);
                                check_at = Instant::now() + MAINTENANCE_INTERVAL;
                            }
                            Ok(None) => {
                                manager
                                    .managed_available
                                    .store(cached.is_some(), Ordering::Release);
                                check_at = Instant::now() + Duration::from_secs(60);
                            }
                            Err(error) => {
                                tracing::debug!(%error, "managed preview certificate refresh deferred");
                                check_at = Instant::now() + MAX_RETRY_DELAY;
                            }
                        }
                    }
                }
                let now = chrono::Utc::now().timestamp_millis();
                let config = legacy.or_else(|| {
                    cached
                        .clone()
                        .filter(|cert| cert.expires_at_ms > now)
                        .and_then(LocalConfig::managed)
                });
                let delay = match manager.maintain(&state, config.as_ref()).await {
                    Ok(()) => {
                        retry_delay = MAINTENANCE_INTERVAL;
                        MAINTENANCE_INTERVAL
                    }
                    Err(error) => {
                        tracing::warn!(%error, "maintaining independent preview worker failed");
                        let delay = retry_delay;
                        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                        delay
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = state.static_preview.enrollment_changed.notified() => {
                        retry_delay = MAINTENANCE_INTERVAL;
                        check_at = Instant::now();
                    }
                }
            }
        }))
    }

    pub(crate) fn enrollment_changed(&self) {
        self.enrollment_changed.notify_one();
    }

    async fn maintain(&self, state: &Shared, config: Option<&LocalConfig>) -> Result<()> {
        let enrollment = current_enrollment(state).await;
        let mut slot = self.worker.lock().await;
        if slot.as_mut().is_some_and(|worker| {
            !worker.usable
                || enrollment
                    .as_ref()
                    .is_none_or(|enrollment| !worker.belongs_to(enrollment))
                || worker.exited()
                || worker
                    .certificate_expiry
                    .is_some_and(|until| until <= chrono::Utc::now().timestamp_millis())
                || (worker.views.is_empty()
                    && config.is_some_and(|config| worker.cert != config.cert))
        }) {
            let retired = slot.take();
            drop(slot);
            if let Some(worker) = retired {
                worker.retire().await;
            }
            slot = self.worker.lock().await;
        }
        let Some(enrollment) = enrollment else {
            return Ok(());
        };
        let Some(config) = config else {
            return Ok(());
        };
        if let Some(worker) = slot.as_mut() {
            #[cfg(target_family = "wasm")]
            worker
                .extra_workers
                .retain(|_, executor| !executor.closed());
            let now = Instant::now();
            let expired_or_revoked: Vec<_> = worker
                .views
                .iter()
                .filter_map(|(host, lease)| {
                    let expired = lease.expires <= now;
                    (expired
                        || !worker.serving_lease(lease)
                        || lease.peer.as_ref().is_some_and(|peer| revoked(peer, state)))
                    .then(|| (host.clone(), !expired))
                })
                .collect();
            let mut revoked_routes = Vec::new();
            for (host, revoke_route) in expired_or_revoked {
                if let Err(error) = worker.close_view(&host).await {
                    let retired = slot.take();
                    drop(slot);
                    if let Some(worker) = retired {
                        worker.retire().await;
                    }
                    remove_routes(&enrollment, revoked_routes).await;
                    return Err(error);
                }
                if revoke_route {
                    revoked_routes.push(host);
                }
            }
            worker.collect_idle();
            #[cfg(target_family = "wasm")]
            for index in 1..worker.config.static_threads {
                worker.prepare_executor(&Executor::Static(index)).await?;
            }
            let online = worker.command(json!({"op":"relay_status"})).await;
            drop(slot);
            remove_routes(&enrollment, revoked_routes).await;
            if online? {
                return Ok(());
            }
        } else {
            drop(slot);
        }

        let uplink = hub::Client::new(&enrollment.hub_url)
            .preview_uplink(&enrollment, config.managed_suffix.as_deref())
            .await?;
        let mut slot = self.worker.lock().await;
        if let Some(worker) = slot.as_mut() {
            if worker.usable {
                return worker.join(&uplink).await;
            }
            // A concurrent open or revoke lost the worker while we fetched the ticket.
            return Ok(());
        }
        // Keep control requests free to report readiness while the worker starts.
        drop(slot);
        let worker = Worker::start(config, enrollment, &uplink).await?;
        let mut slot = self.worker.lock().await;
        if current_enrollment(state)
            .await
            .as_ref()
            .is_some_and(|current| worker.belongs_to(current))
        {
            *slot = Some(worker);
        }
        Ok(())
    }

    pub(crate) async fn stop(&self) {
        let worker = self.worker.lock().await.take();
        drop(worker);
    }

    pub(crate) async fn open(
        &self,
        state: &Shared,
        enrollment: Enrollment,
        site: Site,
        options: OpenOptions<'_>,
    ) -> Result<StaticPreviewGrant> {
        let OpenOptions {
            share,
            peer,
            principal,
            service,
            document_suffix,
            review,
        } = options;
        let storage_scope = peer.as_ref().map(|peer| {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(peer.principal.as_bytes()))
        });
        let (share, allowed) = match share {
            Some((id, deadline, files)) => (Some((id, deadline)), Some(files)),
            None => (None, None),
        };
        let hub = hub::Client::new(&enrollment.hub_url);
        let wait_until = Instant::now() + Duration::from_secs(105);
        let mut slot = loop {
            let slot = self.worker.lock().await;
            if slot
                .as_ref()
                .is_some_and(|worker| worker.usable && worker.belongs_to(&enrollment))
                || !automatic(state)
                || Instant::now() >= wait_until
            {
                break slot;
            }
            drop(slot);
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let worker = slot
            .as_mut()
            .filter(|worker| worker.usable && worker.belongs_to(&enrollment))
            .context("独立预览正在恢复，请稍后重试")?;
        if !worker.command(json!({"op":"relay_status"})).await? {
            bail!("独立预览中转暂未接通，请稍后重试");
        }
        let now = chrono::Utc::now().timestamp_millis();
        let ttl =
            view_lifetime(state, share.map(|(_, deadline)| deadline), peer.as_ref())?.as_secs();
        if ttl == 0 {
            bail!("预览授权已到期");
        }
        if worker.views.len() >= MAX_VIEWS {
            bail!("该机器的独立预览视图已满");
        }
        let host = format!("{}.{}", Uuid::new_v4().simple(), worker.suffix);
        let code = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let digest = Sha256::digest(code.as_bytes());
        let expires_at = now + ttl as i64 * 1000;
        let scope = match allowed {
            Some(ShareScope::Files(paths)) => json!({"kind":"files","paths":paths}),
            Some(ShareScope::Directories(paths)) => json!({"kind":"directories","paths":paths}),
            None => json!({"kind":"site"}),
        };
        let expires = Instant::now() + Duration::from_secs(ttl);
        #[cfg(target_family = "wasm")]
        let workspace = &site.workspace;
        #[cfg(not(target_family = "wasm"))]
        let workspace = crate::guest_paths::host_path(&site.workspace);
        #[cfg(target_family = "wasm")]
        let executor = worker.executor_for(&site, service.as_ref());
        let command = grant_batch(
            &host,
            Some(json!({
                "workspace":workspace,
                "root":site.root,"entry":site.entry,"workbench_origin":worker.workbench_origin,
                "ttl_seconds":ttl,"expires_at_ms":expires_at,"scope":scope,"bootstrap_digest":format!("{digest:x}"),
                "https_port":worker.port,"service":service,"review":review,"document_suffix":document_suffix,
            })),
        );
        #[cfg(target_family = "wasm")]
        let executor = if let Some(executor) = executor {
            let id = worker.open_routed(&executor, &host, &command).await?;
            Some((executor, id))
        } else {
            if !worker.command(command).await? {
                bail!("独立预览服务拒绝了文件或租约");
            }
            None
        };
        #[cfg(not(target_family = "wasm"))]
        if !worker.command(command).await? {
            bail!("独立预览服务拒绝了文件或租约");
        }
        worker.views.insert(
            host.clone(),
            Lease {
                #[cfg(target_family = "wasm")]
                executor,
                share: share.map(|(id, _)| id.to_owned()),
                expires,
                peer,
                principal,
                code_digest: digest.into(),
            },
        );
        let port = worker.port;
        drop(slot);
        let registration_started = std::time::Instant::now();
        let registered = hub
            .register_preview_view(&enrollment, &host, expires_at, false)
            .await;
        tracing::debug!(
            elapsed_ms = registration_started.elapsed().as_millis() as u64,
            success = registered.is_ok(),
            "registered independent preview route"
        );
        let mut slot = self.worker.lock().await;
        let worker = slot
            .as_mut()
            .filter(|worker| worker.belongs_to(&enrollment) && worker.views.contains_key(&host));
        if let Err(error) = registered {
            if let Some(worker) = worker {
                let _ = worker.close_view(&host).await;
            }
            return Err(error);
        }
        if worker.is_none() {
            drop(slot);
            hub.remove_preview_view(&enrollment, &host).await?;
            bail!("预览授权已失效，请重试");
        }
        let authority = if port == 443 {
            host
        } else {
            format!("{host}:{port}")
        };
        Ok(StaticPreviewGrant {
            action: format!("https://{authority}/.well-known/genehub/preview-bootstrap"),
            code,
            storage_scope,
            expires_at_ms: Some(expires_at),
        })
    }

    pub(crate) async fn renew(
        &self,
        state: &Shared,
        principal: &Principal,
        peer: Option<&PeerAccess>,
        host: &str,
        code: &str,
        share_expires_at: Option<i64>,
    ) -> Result<i64> {
        use subtle::ConstantTimeEq;
        let digest = Sha256::digest(code.as_bytes());
        let check = |worker: &Worker| -> Result<()> {
            let lease = worker.views.get(host).context("预览视图已关闭")?;
            if lease.expires <= Instant::now()
                || lease.principal != *principal
                || !bool::from(lease.code_digest.as_slice().ct_eq(digest.as_slice()))
            {
                bail!("预览授权已失效");
            }
            Ok(())
        };
        let enrollment = {
            let slot = self.worker.lock().await;
            let worker = slot.as_ref().context("独立预览正在恢复")?;
            check(worker)?;
            worker.enrollment.clone()
        };
        let ttl = view_lifetime(state, share_expires_at, peer)?;
        if ttl.is_zero() {
            bail!("预览授权已到期");
        }
        let expires_at_ms = chrono::Utc::now().timestamp_millis() + ttl.as_millis() as i64;
        let expires = Instant::now() + ttl;
        hub::Client::new(&enrollment.hub_url)
            .register_preview_view(&enrollment, host, expires_at_ms, true)
            .await?;
        let mut slot = self.worker.lock().await;
        let worker = slot
            .as_mut()
            .filter(|worker| worker.belongs_to(&enrollment))
            .context("独立预览正在恢复")?;
        check(worker)?;
        let command = json!({"op":"extend","host":host,"expires_at_ms":expires_at_ms});
        #[cfg(target_family = "wasm")]
        let executor = worker
            .views
            .get(host)
            .and_then(|lease| lease.executor.clone());
        #[cfg(not(target_family = "wasm"))]
        let executor: Option<()> = None;
        let extended = match executor {
            #[cfg(target_family = "wasm")]
            Some((executor, id)) => {
                let target = worker
                    .extra_workers
                    .get_mut(&executor)
                    .filter(|target| target.id() == Some(id))
                    .context("预览视图已结束")?;
                target.command(&command).await?
            }
            #[cfg(not(target_family = "wasm"))]
            Some(()) => unreachable!(),
            None => worker.command(command).await?,
        };
        if !extended {
            bail!("源机无法续期预览视图");
        }
        let lease = worker.views.get_mut(host).expect("validated preview view");
        lease.expires = lease.expires.max(expires);
        lease.peer = peer.cloned();
        Ok(expires_at_ms)
    }

    pub(crate) async fn revoke_share(&self, share: &str) {
        let mut slot = self.worker.lock().await;
        let Some(worker) = slot.as_mut() else {
            return;
        };
        let hosts: Vec<_> = worker
            .views
            .iter()
            .filter(|(_, lease)| lease.share.as_deref() == Some(share))
            .map(|(host, _)| host.clone())
            .collect();
        let enrollment = worker.enrollment.clone();
        for host in &hosts {
            if worker.close_view(host).await.is_err() {
                let retired = slot.take();
                drop(slot);
                if let Some(worker) = retired {
                    worker.retire().await;
                }
                remove_routes(&enrollment, hosts).await;
                return;
            }
        }
        drop(slot);
        remove_routes(&enrollment, hosts).await;
    }
}
