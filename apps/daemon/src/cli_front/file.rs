//! `genet file`: download one file from another machine to this one.
//!
//! The download is a daemon-owned task, not part of the CLI invocation that
//! asked for it. A caller that disconnects — including a `--machine … shell`
//! that started it on another machine and then hit its own timeout — does not
//! stop the transfer, and `file transfer status` finds it again.
//!
//! The receiver decides completion: bytes land in a partial file beside the
//! destination, the source's SHA-256 is compared with what was written, and
//! only then is the partial renamed into place. A transfer that loses its
//! connection retries from what is already on disk; one that outlives the
//! daemon is marked `interrupted` and resumes when the same download is asked
//! for again. A source that changes in between is refused, never spliced.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::output::{self, CliFailure};
use super::rpc::{Rpc, RpcError};
use super::target::Selection;
use super::{query, EXIT_FAILED, EXIT_OK};
use crate::session::store::now_ms;
use crate::transfer::wire::{FileIdentity, FileReadHead, FileReadRequest};

/// Consecutive failed connections before a transfer stops retrying on its own
/// and waits, `interrupted`, for someone to ask for it again.
const MAX_RETRIES: u32 = 6;
const PROGRESS_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferState {
    Running,
    Verifying,
    Completed,
    Failed,
    Canceled,
    Interrupted,
}

impl TransferState {
    fn active(self) -> bool {
        matches!(self, TransferState::Running | TransferState::Verifying)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub transfer_id: String,
    /// The machine the file comes from.
    pub from_machine_id: String,
    /// Absolute path on that machine.
    pub source: String,
    /// Absolute path on this machine.
    pub destination: String,
    /// Where bytes accumulate until verification passes.
    pub partial: String,
    pub overwrite: bool,
    pub state: TransferState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<FileIdentity>,
    pub received_bytes: u64,
    /// What was already on disk when the latest run of this transfer began.
    pub resumed_from: u64,
    pub retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
}

struct Live {
    record: tokio::sync::watch::Sender<Transfer>,
    cancel: tokio::sync::watch::Sender<bool>,
}

struct Registry {
    dir: PathBuf,
    live: Mutex<HashMap<String, Arc<Live>>>,
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

fn registry() -> Result<&'static Registry, CliFailure> {
    if let Some(registry) = REGISTRY.get() {
        return Ok(registry);
    }
    let state = super::local_state().map_err(CliFailure::protocol)?;
    Ok(REGISTRY.get_or_init(|| Registry {
        dir: state.paths.root.join("transfers"),
        live: Mutex::new(HashMap::new()),
    }))
}

fn persist(registry: &Registry, transfer: &Transfer) -> anyhow::Result<()> {
    let path = registry.dir.join(format!("{}.json", transfer.transfer_id));
    crate::config::save_private(&path, &serde_json::to_vec_pretty(transfer)?)
}

/// A running receipt without its in-memory owner is an interrupted download.
fn stored_transfer(registry: &Registry, id: &str) -> Option<Transfer> {
    let suffix = id.strip_prefix("tr_")?;
    if suffix.len() != 32 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let path = registry.dir.join(format!("{id}.json"));
    let mut transfer: Transfer = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if transfer.transfer_id != id {
        return None;
    }
    if transfer.state.active() {
        transfer.state = TransferState::Interrupted;
        transfer.error = Some("the daemon stopped during this transfer".into());
        if let (Some(source), Ok(partial)) = (&transfer.source_identity, std::fs::metadata(&transfer.partial)) {
            transfer.received_bytes = partial.len().min(source.size);
        }
    }
    Some(transfer)
}

fn lookup_transfer(registry: &Registry, live: &HashMap<String, Arc<Live>>, id: &str) -> Option<Transfer> {
    live.get(id).map(|live| live.record.borrow().clone()).or_else(|| stored_transfer(registry, id))
}

fn load_all(registry: &Registry, live: &HashMap<String, Arc<Live>>) -> Vec<Transfer> {
    let mut all: Vec<_> = live.values().map(|live| live.record.borrow().clone()).collect();
    if let Ok(entries) = std::fs::read_dir(&registry.dir) {
        all.extend(entries.flatten().filter_map(|entry| {
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".json")?;
            if live.contains_key(id) { None } else { stored_transfer(registry, id) }
        }));
    }
    all.sort_by_key(|transfer| std::cmp::Reverse(transfer.started_at_ms));
    all
}

fn update(registry: &Registry, live: &Live, change: impl FnOnce(&mut Transfer)) -> anyhow::Result<()> {
    let mut next = live.record.borrow().clone();
    change(&mut next);
    next.updated_at_ms = now_ms();
    persist(registry, &next)?;
    live.record.send_replace(next);
    Ok(())
}

/// The verified file is already in place but its completion was never
/// recorded: the daemon stopped between the final rename and the receipt.
fn already_published(transfer: &Transfer) -> bool {
    transfer.source_identity.is_some()
        && !Path::new(&transfer.partial).exists()
        && Path::new(&transfer.destination).is_file()
}

struct Ask {
    from: String,
    source: String,
    destination: PathBuf,
    overwrite: bool,
}

fn start(ask: Ask) -> Result<(Transfer, Arc<Live>), CliFailure> {
    let registry = registry()?;
    if ask.destination.is_dir() {
        return Err(CliFailure::invalid_args(
            "the destination is a directory; name the file to create",
        ));
    }
    let parent = ask
        .destination
        .parent()
        .filter(|parent| parent.is_dir())
        .ok_or_else(|| CliFailure::invalid_args("the destination's directory does not exist"))?;
    let destination = ask.destination.to_string_lossy().into_owned();
    let mut live_map = registry.live.lock().expect("transfer registry");
    let resumable = load_all(registry, &live_map).into_iter().find(|transfer| {
        transfer.from_machine_id == ask.from
            && transfer.source == ask.source
            && transfer.destination == destination
            && matches!(
                transfer.state,
                TransferState::Running | TransferState::Verifying | TransferState::Interrupted
            )
    });
    let recovering = resumable.as_ref().is_some_and(already_published);
    if ask.destination.exists() && !ask.overwrite && !recovering {
        return Err(CliFailure::business(
            "destinationExists",
            format!("{destination} already exists; pass --overwrite to replace it"),
            Some(json!({"destination": destination})),
        ));
    }
    if let Some(existing) = &resumable {
        if let Some(live) = live_map.get(&existing.transfer_id) {
            let current = live.record.borrow().clone();
            if current.state.active() {
                return Ok((current, live.clone()));
            }
        }
    }
    // One destination has one writer at a time; checked under the registry
    // lock so two downloads cannot both pass it.
    let resumed_id = resumable
        .as_ref()
        .map(|transfer| transfer.transfer_id.clone());
    if let Some(busy) = live_map.values().find_map(|live| {
        let record = live.record.borrow();
        (record.state.active()
            && record.destination == destination
            && Some(&record.transfer_id) != resumed_id.as_ref())
        .then(|| record.transfer_id.clone())
    }) {
        return Err(CliFailure::business(
            "destinationBusy",
            format!("transfer {busy} is already writing {destination}"),
            Some(json!({"destination": destination, "transferId": busy})),
        ));
    }
    let now = now_ms();
    let transfer = match resumable {
        Some(mut transfer) => {
            let on_disk = std::fs::metadata(&transfer.partial)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            transfer.state = TransferState::Running;
            transfer.error = None;
            transfer.overwrite = ask.overwrite;
            transfer.received_bytes = on_disk;
            transfer.resumed_from = on_disk;
            transfer.retries = 0;
            transfer.updated_at_ms = now;
            transfer
        }
        None => {
            let transfer_id = format!("tr_{}", uuid::Uuid::new_v4().simple());
            let name = ask
                .destination
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "download".into());
            let partial = parent.join(format!(".{name}.genet-partial-{transfer_id}"));
            Transfer {
                transfer_id,
                from_machine_id: ask.from,
                source: ask.source,
                destination,
                partial: partial.to_string_lossy().into_owned(),
                overwrite: ask.overwrite,
                state: TransferState::Running,
                source_identity: None,
                received_bytes: 0,
                resumed_from: 0,
                retries: 0,
                sha256: None,
                error: None,
                started_at_ms: now,
                updated_at_ms: now,
            }
        }
    };
    persist(registry, &transfer).map_err(record_unwritable)?;
    let live = Arc::new(Live {
        record: tokio::sync::watch::channel(transfer.clone()).0,
        cancel: tokio::sync::watch::channel(false).0,
    });
    live_map.insert(transfer.transfer_id.clone(), live.clone());
    drop(live_map);
    super::spawn_detached(run(registry, live.clone()));
    Ok((transfer, live))
}

enum Stop {
    Retry(String),
    Fatal(String),
    SourceChanged,
    Canceled,
}

fn classify(error: RpcError) -> Stop {
    match error {
        RpcError::Remote(error) if error.message.starts_with("sourceChanged") => {
            Stop::SourceChanged
        }
        RpcError::Remote(error)
            if matches!(
                error.code,
                genehub_proto::ErrorCode::NotFound
                    | genehub_proto::ErrorCode::Forbidden
                    | genehub_proto::ErrorCode::BadRequest
                    | genehub_proto::ErrorCode::Unauthorized
            ) =>
        {
            Stop::Fatal(error.message)
        }
        other => Stop::Retry(other.to_string()),
    }
}

impl Live {
    fn check_canceled(&self) -> Result<(), Stop> {
        if *self.cancel.borrow() { Err(Stop::Canceled) } else { Ok(()) }
    }

    async fn canceled(&self) {
        let _ = self.cancel.subscribe().wait_for(|canceled| *canceled).await;
    }
}

fn local(error: std::io::Error) -> Stop {
    Stop::Fatal(format!("writing on this machine failed: {error}"))
}

/// The connection is returned with the stream: dropping it would close the
/// endpoint the stream's bytes arrive on.
struct Opened {
    head: FileReadHead,
    stream: crate::dataplane::client::ClientStream,
    connection: Arc<Rpc>,
}

async fn open(from: &str, request: &FileReadRequest) -> Result<Opened, Stop> {
    let rpc = query::connect_selected(&Selection {
        machine: Some(from.to_string()),
        cwd: None,
    })
    .await
    .map_err(|error| Stop::Retry(error.message))?;
    open_on(rpc, request).await
}

async fn open_on(rpc: Arc<Rpc>, request: &FileReadRequest) -> Result<Opened, Stop> {
    let metadata = serde_json::to_value(request).map_err(|error| Stop::Fatal(error.to_string()))?;
    let (head, stream) = rpc
        .open_exchange("file.read", metadata, Vec::new())
        .await
        .map_err(classify)?;
    let parsed = serde_json::from_value(head.metadata)
        .map_err(|error| Stop::Fatal(format!("unreadable file.read answer: {error}")))?;
    Ok(Opened {
        head: parsed,
        stream,
        connection: rpc,
    })
}

async fn receive(registry: &Registry, live: &Live) -> Result<Arc<Rpc>, Stop> {
    let (from, source, partial, expected) = {
        let record = live.record.borrow();
        (
            record.from_machine_id.clone(),
            record.source.clone(),
            PathBuf::from(&record.partial),
            record.source_identity.clone(),
        )
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&partial)
        .map_err(local)?;
    let mut offset = file.metadata().map_err(local)?.len();
    // Bytes of unknown provenance are not a starting point.
    if expected
        .as_ref()
        .is_none_or(|identity| offset > identity.size)
    {
        file.set_len(0).map_err(local)?;
        offset = 0;
    }
    let request = FileReadRequest {
        path: source,
        offset,
        expect: expected.clone(),
        digest: false,
    };
    let Opened {
        head,
        mut stream,
        connection,
    } = open(&from, &request).await?;
    if expected
        .as_ref()
        .is_some_and(|identity| *identity != head.identity)
    {
        return Err(Stop::SourceChanged);
    }
    let total = head.identity.size;
    update(registry, live, |record| {
        record.source_identity = Some(head.identity);
        record.received_bytes = offset;
    }).map_err(unwritable_stop)?;
    file.seek(SeekFrom::Start(offset)).map_err(local)?;
    let mut received = offset;
    while received < total {
        live.check_canceled()?;
        // A stalled stream must not keep a cancel waiting for its next byte.
        let next = tokio::select! {
            next = stream.next_chunk() => next,
            () = live.canceled() => return Err(Stop::Canceled),
        };
        let bytes = match next {
            Some(Ok(bytes)) => bytes,
            Some(Err(error)) => return Err(Stop::Retry(format!("{error:#}"))),
            None => {
                return Err(Stop::Retry(format!(
                    "the connection ended after {received} of {total} bytes"
                )))
            }
        };
        received += bytes.len() as u64;
        if received > total {
            return Err(Stop::SourceChanged);
        }
        file.write_all(&bytes).map_err(local)?;
        live.record.send_if_modified(|record| {
            record.received_bytes = received;
            false
        });
    }
    file.sync_all().map_err(local)?;
    // Verification is another stream on this authenticated peer, rather than
    // a new connection after successfully receiving the whole file.
    Ok(connection)
}

/// Compares the file at `received` with the source's SHA-256.
async fn verify(
    live: &Live,
    received: &Path,
    connection: Option<Arc<Rpc>>,
) -> Result<String, Stop> {
    let (from, source, identity) = {
        let record = live.record.borrow();
        (
            record.from_machine_id.clone(),
            record.source.clone(),
            record.source_identity.clone(),
        )
    };
    let request = FileReadRequest {
        path: source,
        offset: 0,
        expect: identity,
        digest: true,
    };
    let opened = match connection {
        Some(rpc) => match open_on(rpc, &request).await {
            Ok(opened) => opened,
            // A peer can disappear after its last body byte. Preserve the
            // previous reconnect path only for a retryable transport failure.
            Err(Stop::Retry(_)) => open(&from, &request).await?,
            Err(stop) => return Err(stop),
        },
        None => open(&from, &request).await?,
    };
    let remote = opened
        .head
        .sha256
        .ok_or_else(|| Stop::Fatal("the source did not report a digest".into()))?;
    let mut file = std::fs::File::open(received).map_err(local)?;
    let (_, local_digest) = crate::transfer::digest(&mut file).await.map_err(local)?;
    if local_digest != remote {
        return Err(Stop::Fatal(format!(
            "integrityMismatch: received sha256 {local_digest} but the source has {remote}"
        )));
    }
    Ok(remote)
}

fn discard_partial(live: &Live) {
    let partial = live.record.borrow().partial.clone();
    let _ = std::fs::remove_file(partial);
}

async fn run(registry: &'static Registry, live: Arc<Live>) {
    let outcome = complete(registry, &live).await;
    confirm_terminal(registry, &live, outcome);
}

fn confirm_terminal(registry: &Registry, live: &Live, outcome: Result<String, Stop>) {
    let discard = matches!(outcome, Err(Stop::Canceled | Stop::SourceChanged));
    if let Err(error) = update(registry, live, |record| match outcome {
        Ok(digest) => {
            record.state = TransferState::Completed;
            record.sha256 = Some(digest);
            record.error = None;
        }
        Err(stop) => record.stop(stop),
    }) {
        // A physical rename may already have succeeded. A later run can
        // verify that file and record completion without repeating the copy.
        live.record.send_modify(|record| record.stop(unwritable_stop(error)));
    } else if discard {
        discard_partial(live);
    }
}

async fn complete(registry: &Registry, live: &Live) -> Result<String, Stop> {
    let (partial, destination, overwrite, published) = {
        let record = live.record.borrow();
        (
            PathBuf::from(&record.partial),
            PathBuf::from(&record.destination),
            record.overwrite,
            already_published(&record),
        )
    };
    let connection = if published {
        None
    } else {
        Some(receive_with_retries(registry, live).await?)
    };
    live.check_canceled()?;
    update(registry, live, |record| {
        record.state = TransferState::Verifying;
        record.error = None;
    }).map_err(unwritable_stop)?;
    let received = if published { &destination } else { &partial };
    let digest = verify(live, received, connection).await.inspect_err(|stop| {
        // A published file that fails verification is not ours to delete.
        if !published && matches!(stop, Stop::Fatal(message) if message.starts_with("integrityMismatch")) {
            discard_partial(live);
        }
    })?;
    if !published {
        live.check_canceled()?;
        publish(&partial, &destination, overwrite)?;
    }
    Ok(digest)
}

async fn receive_with_retries(registry: &Registry, live: &Live) -> Result<Arc<Rpc>, Stop> {
    let mut failures = 0u32;
    loop {
        match receive(registry, live).await {
            Ok(connection) => return Ok(connection),
            Err(Stop::Retry(message)) => {
                failures += 1;
                if failures > MAX_RETRIES {
                    return Err(Stop::Retry(message));
                }
                update(registry, live, |record| {
                    record.retries += 1;
                    record.error = Some(message);
                }).map_err(unwritable_stop)?;
                tokio::select! {
                    biased;
                    () = live.canceled() => return Err(Stop::Canceled),
                    () = tokio::time::sleep(Duration::from_secs(1 << failures.min(5))) => {}
                }
            }
            Err(other) => return Err(other),
        }
    }
}

/// Moves the verified partial into place. Without `overwrite` the destination
/// is claimed with an exclusive create first, so a file that appeared in the
/// meantime is refused instead of replaced.
fn publish(partial: &Path, destination: &Path, overwrite: bool) -> Result<(), Stop> {
    if !overwrite {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(Stop::Fatal(format!(
                    "destinationExists: {} appeared during the transfer",
                    destination.display()
                )))
            }
            Err(error) => return Err(local(error)),
        }
    }
    std::fs::rename(partial, destination).map_err(|error| {
        if !overwrite {
            let _ = std::fs::remove_file(destination);
        }
        local(error)
    })
}

impl Transfer {
    fn stop(&mut self, stop: Stop) {
        (self.state, self.error) = match stop {
            Stop::Canceled => (TransferState::Canceled, None),
            Stop::SourceChanged => (TransferState::Failed, Some(
                "sourceChanged: the source file changed during the transfer; start again".into(),
            )),
            Stop::Fatal(message) => (TransferState::Failed, Some(message)),
            Stop::Retry(message) => (TransferState::Interrupted, Some(message)),
        };
    }
}

fn receipt_write_error(error: anyhow::Error) -> String {
    format!("cannot record the transfer: {error}")
}

fn unwritable_stop(error: anyhow::Error) -> Stop {
    Stop::Retry(receipt_write_error(error))
}

fn record_unwritable(error: anyhow::Error) -> CliFailure {
    CliFailure::business("transferStateUnwritable", receipt_write_error(error), None)
}

// ---------------------------------------------------------------- verbs

pub async fn file(args: &[String], selection: &Selection) -> i32 {
    if selection.machine.is_some() {
        return output::fail(CliFailure::invalid_args(
            "`file` runs on the receiving machine; to receive elsewhere, run it there (for example with `--machine <id> shell -- genet file download …`)",
        ));
    }
    match args.first().map(String::as_str) {
        Some("download") => download(&args[1..]).await,
        Some("transfer") => match args.get(1).map(String::as_str) {
            Some("status") => status(&args[2..]),
            Some("cancel") => cancel(&args[2..]),
            _ => output::fail(CliFailure::invalid_args(
                "usage: genet file transfer status [<transferId>] | genet file transfer cancel <transferId>",
            )),
        },
        _ => output::fail(CliFailure::invalid_args(
            "usage: genet file download --from <machineId> <source> <destination> [--overwrite] [--no-wait] [--timeout <s>]",
        )),
    }
}

struct DownloadArgs {
    ask: Ask,
    wait: bool,
    timeout: Option<Duration>,
}

fn parse_download(args: &[String]) -> Result<DownloadArgs, CliFailure> {
    #[derive(serde::Deserialize)]
    struct Args {
        from: String,
        source: String,
        destination: String,
        #[serde(default)]
        overwrite: bool,
        wait: Option<bool>,
        timeout: Option<u64>,
    }
    let Args {
        from,
        source,
        destination,
        overwrite,
        wait,
        timeout,
    } = super::generic::command_arguments("file.download", args)?;
    if crate::guest_paths::inbound_absolute(&source).is_none() {
        return Err(CliFailure::invalid_args(
            "the source must be an absolute path on the source machine",
        ));
    }
    let destination = match crate::guest_paths::inbound_absolute(&destination) {
        Some(path) => path,
        None => super::caller_cwd().join(destination),
    };
    Ok(DownloadArgs {
        ask: Ask {
            from,
            source,
            destination,
            overwrite,
        },
        wait: wait.unwrap_or(true),
        timeout: timeout.map(Duration::from_secs),
    })
}

async fn download(args: &[String]) -> i32 {
    let (started, live, wait, timeout) = match parse_download(args).and_then(|parsed| {
        let (started, live) = start(parsed.ask)?;
        Ok((started, live, parsed.wait, parsed.timeout))
    }) {
        Ok(transfer) => transfer,
        Err(error) => return output::fail(error),
    };
    output::succeed("transfer.started", json!(started));
    if !wait {
        return EXIT_OK;
    }
    let deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
    let mut completion = live.record.subscribe();
    let mut next_progress = tokio::time::Instant::now() + PROGRESS_EVERY;
    loop {
        let current = live.record.borrow().clone();
        if !current.state.active() {
            return finish(current);
        }
        let now = tokio::time::Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return output::succeed(
                "transfer.result",
                json!({"transfer": current, "waited": false}),
            );
        }
        if now >= next_progress {
            next_progress = now + PROGRESS_EVERY;
            output::succeed("transfer.progress", json!(current));
        }
        tokio::select! {
            _ = completion.wait_for(|record| !record.state.active()) => {}
            () = tokio::time::sleep_until(next_progress.min(deadline.unwrap_or(next_progress))) => {}
        }
    }
}

fn finish(transfer: Transfer) -> i32 {
    if transfer.state == TransferState::Completed {
        return output::succeed(
            "transfer.result",
            json!({"transfer": transfer, "waited": true}),
        );
    }
    let code = match transfer.state {
        TransferState::Canceled => "transferCanceled",
        TransferState::Interrupted => "transferInterrupted",
        _ => "transferFailed",
    };
    let message = transfer
        .error
        .clone()
        .unwrap_or_else(|| format!("the transfer ended {:?}", transfer.state));
    let mut failure = CliFailure::business(code, message, Some(json!({"transfer": transfer})));
    failure.exit = EXIT_FAILED;
    output::fail(failure)
}

fn status(args: &[String]) -> i32 {
    let id = match args {
        [] => None,
        [id] if !id.starts_with('-') && !id.is_empty() => Some(id),
        _ => return output::fail(CliFailure::invalid_args(
            "usage: genet file transfer status [<transferId>]; unknown options and extra arguments are not accepted",
        )),
    };
    registry().map(|registry| {
        let live = registry.live.lock().expect("transfer registry");
        match id {
            Some(id) => lookup_transfer(registry, &live, id)
                .map(|transfer| output::succeed("transfer", json!(transfer)))
                .unwrap_or_else(|| output::fail(CliFailure::target_not_found("transfer", id))),
            None => output::succeed("transfers", json!({"transfers": load_all(registry, &live)})),
        }
    }).unwrap_or_else(output::fail)
}

fn cancel(args: &[String]) -> i32 {
    let [id] = args else {
        return output::fail(CliFailure::invalid_args(
            "genet file transfer cancel <transferId>",
        ));
    };
    if id.starts_with('-') || id.is_empty() {
        return output::fail(CliFailure::invalid_args("name the transfer to cancel"));
    }
    if let Err(error) = registry().and_then(|registry| cancel_transfer(registry, id)) {
        return output::fail(error);
    }
    output::succeed("transfer.cancel", json!({"transferId": id, "requested": true}))
}

fn cancel_transfer(registry: &Registry, id: &str) -> Result<(), CliFailure> {
    let running = registry.live.lock().expect("transfer registry");
    let live = running.get(id);
    let mut transfer = lookup_transfer(registry, &running, id)
        .ok_or_else(|| CliFailure::target_not_found("transfer", id))?;
    if transfer.state.active() {
        live.expect("only a live transfer is active").cancel.send_replace(true);
    } else if transfer.state == TransferState::Interrupted {
        transfer.stop(Stop::Canceled);
        transfer.updated_at_ms = now_ms();
        persist(registry, &transfer).map_err(record_unwritable)?;
        let _ = std::fs::remove_file(&transfer.partial);
        if let Some(live) = live {
            live.record.send_replace(transfer);
        }
    } else {
        return Err(CliFailure::business(
            "transferNotActive", format!("the transfer already ended {:?}", transfer.state),
            Some(json!({"transfer": transfer})),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_receipt_failure_cannot_report_completion_or_discard_resume_bytes() {
        for outcome in [Ok("digest".into()), Err(Stop::Canceled)] {
            let directory = tempfile::tempdir().unwrap();
            let dir = directory.path();
            let registry = Registry { dir: dir.join("transfers"), live: Mutex::new(HashMap::new()) };
            let partial = dir.join("partial");
            std::fs::write(&partial, b"resume").unwrap();
            let id = "tr_0123456789abcdef0123456789abcdef";
            let record = Transfer {
                transfer_id: id.into(), from_machine_id: "source".into(), source: "/example".into(),
                destination: dir.join("destination").to_string_lossy().into_owned(),
                partial: partial.to_string_lossy().into_owned(), overwrite: false,
                state: TransferState::Verifying, source_identity: None, received_bytes: 6,
                resumed_from: 0, retries: 0, sha256: None, error: None, started_at_ms: 1, updated_at_ms: 1,
            };
            persist(&registry, &record).unwrap();
            let live = Live { record: tokio::sync::watch::channel(record).0, cancel: tokio::sync::watch::channel(false).0 };
            let path = registry.dir.join(format!("{id}.json"));
            let durable = std::fs::read(&path).unwrap();
            crate::config::fail_next_private_save(&path);
            confirm_terminal(&registry, &live, outcome);
            assert_eq!(live.record.borrow().state, TransferState::Interrupted);
            assert!(live.record.borrow().sha256.is_none());
            assert!(live.record.borrow().error.as_deref().unwrap().starts_with("cannot record the transfer"));
            assert_eq!(std::fs::read(&path).unwrap(), durable);
            assert_eq!(std::fs::read(&partial).unwrap(), b"resume");
        }
    }

    #[test]
    fn an_interrupted_transfer_cancels_only_after_the_receipt_is_durable() {
        for in_memory in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let dir = directory.path();
            let registry = Registry { dir: dir.join("transfers"), live: Mutex::new(HashMap::new()) };
            let partial = dir.join("partial");
            std::fs::write(&partial, b"already-received bytes").unwrap();
            let id = "tr_0123456789abcdef0123456789abcdef";
            let previous = if in_memory { TransferState::Interrupted } else { TransferState::Running };
            let record = Transfer {
                transfer_id: id.into(), from_machine_id: "source".into(), source: "/example".into(),
                destination: dir.join("destination").to_string_lossy().into_owned(),
                partial: partial.to_string_lossy().into_owned(), overwrite: false,
                state: previous, source_identity: None,
                received_bytes: b"already-received bytes".len() as u64, resumed_from: 0, retries: 0, sha256: None,
                error: Some("connection interrupted".into()), started_at_ms: 1, updated_at_ms: 1,
            };
            persist(&registry, &record).unwrap();
            if in_memory {
                registry.live.lock().unwrap().insert(id.into(), Arc::new(Live {
                    record: tokio::sync::watch::channel(record).0,
                    cancel: tokio::sync::watch::channel(false).0,
                }));
            }
            let path = registry.dir.join(format!("{id}.json"));
            let saved = std::fs::read(&path).unwrap();
            crate::config::fail_next_private_save(&path);
            assert!(cancel_transfer(&registry, id).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), saved);
            assert_eq!(std::fs::read(&partial).unwrap(), b"already-received bytes");
            let current = || lookup_transfer(&registry, &registry.live.lock().unwrap(), id).unwrap();
            assert_eq!(current().state, TransferState::Interrupted);
            let prior_error = if in_memory { "connection interrupted" } else { "the daemon stopped during this transfer" };
            assert_eq!(current().error.as_deref(), Some(prior_error));

            cancel_transfer(&registry, id).unwrap();
            assert!(!partial.exists());
            assert_eq!(current().state, TransferState::Canceled);
            assert!(current().error.is_none());
            assert_eq!(stored_transfer(&registry, id).unwrap().state, TransferState::Canceled);
        }
    }
}
