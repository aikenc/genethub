//! Load and run a guest Component.
//!
//! Syscall: `read(2)` the wasm bytes once. WASI gap: Component cannot
//! instantiate itself. Deletion: none — this is the shell.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::p2::bindings::Command;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};
use wasmtime_wasi_tls::{WasiTlsCtx, WasiTlsCtxBuilder, WasiTlsCtxView, WasiTlsView};

/// `wasmtime::Error` deliberately does not implement `std::error::Error` — it
/// would collide with `anyhow`'s blanket conversion — so `anyhow::Context` does
/// not apply to it. `?` alone works; anything wanting `.context` needs this hop.
trait Anyhow<T> {
    fn anyhow(self) -> std::result::Result<T, anyhow::Error>;
}

impl<T> Anyhow<T> for std::result::Result<T, wasmtime::Error> {
    fn anyhow(self) -> std::result::Result<T, anyhow::Error> {
        self.map_err(anyhow::Error::from)
    }
}

pub struct Host {
    pub table: ResourceTable,
    pub wasi: WasiCtx,
    pub http: WasiHttpCtx,
    pub http_hooks: crate::http_hooks::Hooks,
    pub tls: WasiTlsCtx,
    pub(crate) worker: crate::worker::State,
    pub(crate) limits: wasmtime::StoreLimits,
}

impl Host {
    pub(crate) fn require_primary_instance(&self) -> Result<(), String> {
        if matches!(self.worker, crate::worker::State::Worker(_)) {
            return Err("host operation requires a primary component entry".into());
        }
        Ok(())
    }
}

impl WasiView for Host {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for Host {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.http_hooks,
        }
    }
}

impl WasiTlsView for Host {
    fn tls(&mut self) -> WasiTlsCtxView<'_> {
        WasiTlsCtxView {
            ctx: &mut self.tls,
            table: &mut self.table,
        }
    }
}

/// Which of the one component's entries this process exists to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// The resident daemon (`run`). May ask to reload in place.
    Daemon,
    /// One agent process (`agent-run`). Its return value is the exit code.
    Agent,
}

/// What the daemon entry said about the process' future.
enum DaemonExit {
    Shutdown,
    Reload,
}

/// Read bytes, compile in this process, instantiate, run the entry.
///
/// Derived (precompiled) artifacts are persisted per §5.1.6: the update flow
/// derives after signature verification and before the reload, and loads
/// deserialize from memory — never `deserialize_file`. A derived artifact
/// that fails any check is deleted and the bytes are recompiled, so a bad
/// artifact costs one slow start, never a wrong one.
///
/// Dev does not verify. Never `from_file`: that re-opens a path after the
/// buffer was inspected and is the TOCTOU the contract forbids.
pub fn run_component(path: &Path, guest_args: &[String], entry: Entry) -> Result<i32> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("host current_thread runtime")?
        .block_on(run_component_async(path, guest_args, entry))
}

/// The engine configuration shared by the daemon loop and the update flow's
/// precompile step. Derived artifacts are only compatible when both sides
/// agree on every setting, so there is exactly one source of truth.
///
/// Cranelift stays at its default opt level: on a release-profile guest,
/// dropping to `None` saves ~0.04s of compile and costs guest code quality.
pub(crate) fn engine_config() -> Config {
    let mut config = Config::new();
    config.wasm_component_model(true);
    config.epoch_interruption(true);
    // This standalone host spawns and reaps native children. On macOS their
    // SIGCHLD can interrupt Wasmtime's Mach-port receive (MACH_RCV_INTERRUPTED),
    // whose handler aborts instead of retrying. Use Wasmtime's supported Unix
    // signal trap handler so stopping an Agent cannot kill the daemon during
    // reload. The host does not embed a competing Mach-port crash handler.
    #[cfg(target_os = "macos")]
    config.macos_use_mach_ports(false);
    config
}

async fn run_component_async(path: &Path, guest_args: &[String], entry: Entry) -> Result<i32> {
    let mut config = engine_config();
    // Wasmtime's own compile cache stays off (§5.1.6): a cache the runtime
    // trusts implicitly is an exec path, so released channels never get one.
    // The single exception is the local tree under a test harness that names
    // an explicit directory: hundreds of environments each compiling the same
    // component on every daemon start is the gate's dominant cost.
    if crate::channel::CHANNEL == "local" {
        if let Ok(dir) = std::env::var("GENEHUB_TEST_COMPONENT_CACHE_DIR") {
            if !dir.is_empty() {
                let mut cache = wasmtime::CacheConfig::new();
                cache.with_directory(dir);
                config.cache(Some(wasmtime::Cache::new(cache)?));
            }
        }
    }
    let engine = Engine::new(&config)?;
    match entry {
        Entry::Agent => {
            let component = load_component(&engine, path)?;
            let (store, linker) = build_instance(&engine, guest_args, None)?;
            run_agent(&engine, store, &linker, &component, path).await
        }
        Entry::Daemon => loop {
            // Bytes are re-read every round: "reload" exists so an update can
            // replace the artifact on disk and continue in this same pid.
            let component = load_component(&engine, path)?;
            let (mut store, linker) = build_instance(&engine, guest_args, Some(path))?;
            store.data_mut().worker = crate::worker::State::Manager(crate::worker::Manager::new(
                engine.clone(),
                component.clone(),
            ));
            match run_daemon(&engine, store, &linker, &component).await? {
                DaemonExit::Shutdown => return Ok(0),
                DaemonExit::Reload => debug_log("guest asked to reload; re-instantiating"),
            }
        },
    }
}

/// The daemon entry: the v2 `run` export when the component has one, or
/// `wasi:cli/run` for a plain command component (the component-health probe).
async fn run_daemon(
    engine: &Engine,
    mut store: Store<Host>,
    linker: &Linker<Host>,
    component: &Component,
) -> Result<DaemonExit> {
    if exports(engine, component).iter().any(|name| name == "run") {
        let guest = match crate::bindings::Daemon::instantiate_async(&mut store, component, linker)
            .await
            .anyhow()
            .context("instantiate guest")
        {
            Ok(guest) => guest,
            Err(error) => return abandon_store(store, error),
        };
        match guest.call_run(&mut store).await {
            Ok(Ok(action)) => {
                return Ok(if action == "reload" {
                    DaemonExit::Reload
                } else {
                    DaemonExit::Shutdown
                });
            }
            Ok(Err(error)) => {
                return abandon_store(store, anyhow::anyhow!("guest run failed: {error}"))
            }
            Err(error) => {
                return abandon_store(store, anyhow::Error::from(error).context("guest run"))
            }
        }
    }
    let command = match Command::instantiate_async(&mut store, component, linker)
        .await
        .anyhow()
        .context("instantiate guest")
    {
        Ok(command) => command,
        Err(error) => return abandon_store(store, error),
    };
    match command.wasi_cli_run().call_run(&mut store).await {
        Ok(Ok(())) => Ok(DaemonExit::Shutdown),
        Ok(Err(())) => abandon_store(store, anyhow::anyhow!("guest wasi:cli/run returned error")),
        Err(error) => abandon_store(store, anyhow::Error::from(error).context("wasi:cli/run")),
    }
}

/// The agent entry. There is no command fallback here: an agent that is not
/// the v2 component is a packaging bug, not a shape to accommodate.
async fn run_agent(
    engine: &Engine,
    mut store: Store<Host>,
    linker: &Linker<Host>,
    component: &Component,
    path: &Path,
) -> Result<i32> {
    if !exports(engine, component)
        .iter()
        .any(|name| name == "agent-run")
    {
        bail!(
            "{} has no agent-run export; the agent entry needs the v2 component",
            path.display()
        );
    }
    let guest = match crate::bindings::Daemon::instantiate_async(&mut store, component, linker)
        .await
        .anyhow()
        .context("instantiate guest")
    {
        Ok(guest) => guest,
        Err(error) => return abandon_store(store, error),
    };
    match guest.call_agent_run(&mut store).await {
        Ok(Ok(code)) => Ok(code as i32),
        Ok(Err(error)) => abandon_store(store, anyhow::anyhow!("guest agent-run failed: {error}")),
        Err(error) => abandon_store(store, anyhow::Error::from(error).context("guest agent-run")),
    }
}

/// A trap can leave the resource table inconsistent. Dropping that Store
/// often traps again (`resource has children`). The process is exiting;
/// forgetting the table lets the OS reclaim fds and child pids.
fn abandon_store<T>(mut store: Store<Host>, error: anyhow::Error) -> Result<T> {
    store.data_mut().worker = crate::worker::State::Disabled;
    std::mem::forget(store);
    let message = format!("{error:#}");
    if message.contains("resource has children") {
        bail!(
            "guest dropped a host resource while child handles were still live; exiting so the supervisor can restart cleanly: {message}"
        );
    }
    Err(error)
}

/// The export names a component was built with, so the shell drives the entry
/// the artifact actually has instead of erroring opaquely out of instantiate.
fn exports(engine: &Engine, component: &Component) -> Vec<String> {
    component
        .component_type()
        .exports(engine)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// A fresh Store and Linker. Every round of a reload gets its own: a Store
/// that already ran a guest holds that guest's state, and reload exists to
/// let go of it.
fn build_instance(
    engine: &Engine,
    guest_args: &[String],
    component_file: Option<&Path>,
) -> Result<(Store<Host>, Linker<Host>)> {
    let mut wasi = WasiCtxBuilder::new();
    wasi.inherit_stdio();
    // argv[0] is the guest's own name, not the shell's path: the guest parses
    // its arguments the same way it does when it runs as a native binary.
    wasi.arg("genehub-guest");
    for arg in guest_args {
        wasi.arg(arg);
    }
    // Not `inherit_env`: these names are the shell's own assertions about
    // itself, and an inherited copy wins over one set afterwards. Whoever
    // launched us must not be able to pre-set them.
    for (key, value) in std::env::vars() {
        if !matches!(
            key.as_str(),
            "GENEHUB_CLI"
                | crate::channel::ENV_HOST_PID
                | crate::channel::ENV_CWD
                | crate::channel::ENV_CLI
                | crate::channel::ENV_COMPONENT_FILE
                | crate::channel::ENV_DATA_DIR
                | "GENEHUB_COMPONENT_SHA256"
                | "GENEHUB_COMPONENT_VERSION"
                | "GENEHUB_APP_VERSION"
                | "GENEHUB_BUNDLED_RELEASE_VERSION"
        ) {
            wasi.env(key, crate::guest_paths::env_value_for_guest(value));
        }
    }
    wasi.inherit_network();
    // Separate switch from `inherit_network`, which only installs a permissive
    // address check. Without this the guest's listener bind fails outright.
    wasi.allow_tcp(true);
    wasi.allow_ip_name_lookup(true);
    // Preopen is a Store lifetime constant. Host root on Unix; each Windows
    // volume as `/c`, `/d`, … so a tempfile on C: is reachable when the
    // checkout lives on D:. Cannot add dirs later.
    crate::guest_paths::preopen_host_filesystem(&mut wasi)?;
    // GENEHUB_CLI names the front-door CLI, so the guest can reach product
    // surface (`genet session context`, `genet agent-serve`). Whoever launched
    // the shell says which CLI that is; a shell launched by hand answers for
    // itself.
    let cli = std::env::var(crate::channel::ENV_CLI)
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    if let Some(cli) = cli {
        wasi.env(
            "GENEHUB_CLI",
            crate::guest_paths::env_value_for_guest(cli.to_string_lossy()),
        );
    }
    // The guest has no pid of its own, and the process a local client can see
    // holding the listening socket is this one. See the v2 proposal §6.9.
    wasi.env(crate::channel::ENV_HOST_PID, std::process::id().to_string());
    // WASI reaches the filesystem through preopens, so a component has no
    // working directory and inherits none. Whoever launched the shell did pick
    // one, though, and relative paths in a request are meant against it.
    if let Ok(cwd) = std::env::current_dir() {
        wasi.env(
            crate::channel::ENV_CWD,
            crate::guest_paths::env_value_for_guest(cwd.to_string_lossy()),
        );
    }
    // The daemon watches this file and asks for an in-place reload when it
    // changes — the dev rebuild loop and a replaced install both ride it.
    if let Some(component) = component_file {
        wasi.env(
            crate::channel::ENV_COMPONENT_FILE,
            crate::guest_paths::env_value_for_guest(component.to_string_lossy()),
        );
    }
    // Version facts the guest cannot learn on its own: the product version is
    // the loaded component envelope's release version (a Live release moves
    // it without touching any binary), and the App version is this binary's
    // own. Both are this process' assertions about itself, set after the
    // inheritance pass so a pre-set value never wins.
    wasi.env(
        "GENEHUB_COMPONENT_VERSION",
        crate::update::running_version_string(),
    );
    if let Some(hash) = crate::update::running_sha256() {
        wasi.env("GENEHUB_COMPONENT_SHA256", hash);
    }
    wasi.env("GENEHUB_APP_VERSION", crate::version::app_version());
    // The data directory is another fact the guest cannot learn on its own:
    // WASI has no platform dirs, so `Paths::discover` in there only works
    // when this process hands the answer over. Resolve it natively — the
    // desktop shell sets the channel override when it spawns us, the CLI
    // does not, and a native fallback always exists here.
    let data_dir = genet_frontdoor::paths::Paths::discover()
        .context("locate the data directory for the guest")?
        .root;
    wasi.env(
        crate::channel::ENV_DATA_DIR,
        crate::guest_paths::env_value_for_guest(data_dir.to_string_lossy()),
    );

    let (store, mut linker) = worker_capable_instance(engine, wasi)?;
    add_daemon_imports(&mut linker)?;
    Ok((store, linker))
}

pub(crate) fn worker_capable_instance(
    engine: &Engine,
    mut wasi: WasiCtxBuilder,
) -> Result<(Store<Host>, Linker<Host>)> {
    let mut store = Store::new(
        engine,
        Host {
            table: ResourceTable::new(),
            wasi: wasi.build(),
            http: WasiHttpCtx::new(),
            http_hooks: crate::http_hooks::Hooks,
            tls: WasiTlsCtxBuilder::new().build(),
            worker: crate::worker::State::Disabled,
            limits: wasmtime::StoreLimitsBuilder::new().build(),
        },
    );
    store.epoch_deadline_callback(|_| Ok(wasmtime::UpdateDeadline::Continue(1)));
    store.set_epoch_deadline(1);
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)
        .anyhow()
        .context("wasi linker")?;
    // TLS, DNS and the socket all live out here; the guest gets the protocol
    // only. This is the §6.5 split.
    crate::http_hooks::add_http_to_linker(&mut linker)
        .anyhow()
        .context("wasi:http linker")?;
    // Same split one layer down, for the wire `wasi:http` does not cover:
    // WebSocket has no upgrade in `wasi:http` 0.2, so Fabric's `wss://` is a
    // socket the guest opens and a handshake the host performs. `wasi:tls` is
    // still gated as an unstable proposal, so the feature has to be asked for
    // by name.
    let mut tls = wasmtime_wasi_tls::p2::LinkOptions::default();
    tls.tls(true);
    wasmtime_wasi_tls::p2::add_to_linker(&mut linker, &tls)
        .anyhow()
        .context("wasi:tls linker")?;
    crate::bindings::genehub::host::worker::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
        state
    })
    .anyhow()
    .context("worker linker")?;
    crate::bindings::genehub::host::scoped_fs::add_to_linker::<_, HasSelf<_>>(
        &mut linker,
        |state| state,
    )
    .anyhow()
    .context("scoped filesystem linker")?;
    crate::bindings::genehub::host::tls_server::add_to_linker::<_, HasSelf<_>>(
        &mut linker,
        |state| state,
    )
    .anyhow()
    .context("TLS server linker")?;
    Ok((store, linker))
}

pub(crate) fn add_daemon_imports(linker: &mut Linker<Host>) -> Result<()> {
    crate::bindings::genehub::host::process::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .anyhow()
        .context("process linker")?;
    crate::bindings::genehub::host::file_lock::add_to_linker::<_, HasSelf<_>>(linker, |state| {
        state
    })
    .anyhow()
    .context("file-lock linker")?;
    crate::bindings::genehub::host::process_exit::add_to_linker::<_, HasSelf<_>>(linker, |state| {
        state
    })
    .anyhow()
    .context("process-exit linker")?;
    crate::bindings::genehub::host::fs_perms::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .anyhow()
        .context("fs-perms linker")?;
    crate::bindings::genehub::host::fs_watch::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .anyhow()
        .context("fs-watch linker")?;
    crate::bindings::genehub::host::pty::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .anyhow()
        .context("pty linker")?;
    crate::bindings::genehub::host::isolation::add_to_linker::<_, HasSelf<_>>(linker, |state| {
        state
    })
    .anyhow()
    .context("isolation linker")?;
    crate::bindings::genehub::host::rtc::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .anyhow()
        .context("rtc linker")?;
    crate::bindings::genehub::host::component_update::add_to_linker::<_, HasSelf<_>>(
        linker,
        |state| state,
    )
    .anyhow()
    .context("component-update linker")?;
    crate::bindings::genehub::host::image_preview::add_to_linker::<_, HasSelf<_>>(
        linker,
        |state| state,
    )
    .anyhow()
    .context("image-preview linker")?;
    Ok(())
}

/// Compile in memory from the bytes we just read, or deserialize a derived
/// artifact that was precompiled from those exact bytes (§5.1.6).
fn load_component(engine: &Engine, path: &Path) -> Result<Component> {
    // Builds without an update source keep their file-watcher loop and never
    // consult a release activation store. Naming an update source — stamped
    // on released channels, an explicit debug-build variable otherwise — is
    // what lets a downloaded signed guest override the file on disk.
    let active = if crate::update::has_update_source() {
        crate::update::load_active_bytes()?
    } else {
        None
    };
    let bytes = match active {
        Some(active) => active,
        None => std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
    };
    crate::update::note_running_component(&bytes);
    crate::abi::assert_digest_if_present(&bytes)?;
    // §5.1.6: a derived artifact exists when the update flow precompiled
    // these exact bytes. Any mismatch or corruption is fail-closed — the
    // artifact is deleted and we compile from scratch.
    if let Some(component) = crate::derived::try_load(engine, &bytes) {
        debug_log("loaded component from derived artifact");
        require_product_digest(&bytes, engine, &component)?;
        return Ok(component);
    }
    debug_log(&format!("compiling {}-byte component", bytes.len()));
    // Precompile once, then deserialize from the in-memory result: the same
    // bytes serve both this instantiation and the derived artifact on disk,
    // so a compile is never paid twice.
    let precompiled = engine
        .precompile_component(&bytes)
        .map_err(anyhow::Error::from)
        .context("precompile_component")?;
    if let Err(error) = crate::derived::store_precompiled(&bytes, &precompiled) {
        debug_log(&format!("derived artifact store failed: {error:#}"));
    }
    // Safety: these bytes are the output of `precompile_component` on this
    // engine, produced above in this same call.
    let component = unsafe { Component::deserialize(engine, &precompiled) }
        .anyhow()
        .context("Component::deserialize after precompile")?;
    require_product_digest(&bytes, engine, &component)?;
    Ok(component)
}

/// The v2 product guest exports `agent-run`. A plain `wasi:cli/run` probe
/// does not, and must not be forced through the ABI stamp.
fn require_product_digest(bytes: &[u8], engine: &Engine, component: &Component) -> Result<()> {
    if exports(engine, component)
        .iter()
        .any(|name| name == "agent-run")
    {
        crate::abi::assert_paired(bytes)?;
    }
    Ok(())
}

/// Progress is silent by default: this process' stderr belongs to the guest's
/// owner, and a daemon adapter that reads a crashed agent's last words should
/// never find the shell's compile log there. `GENEHUB_HOST_DEBUG=1` opts in.
pub(crate) fn debug_log(message: &str) {
    if std::env::var_os("GENEHUB_HOST_DEBUG").is_some_and(|value| !value.is_empty()) {
        eprintln!("genehub-host: {message}");
    }
}
