//! `file.read`: one file's bytes on this machine, from an offset, for a peer
//! that is downloading it.
//!
//! The receiver drives the transfer, so this side stays stateless: it answers
//! "what is this file now" and "give me the bytes from here", and refuses to
//! continue a transfer whose source changed underneath it rather than letting
//! the receiver splice two versions together.

use std::io::{Read, Seek, SeekFrom};

use anyhow::Result;
use genehub_proto::{ErrorCode, ExchangeResponseHead};
use sha2::{Digest, Sha256};

use super::endpoint::{send_error, PeerServices, ServerStream};
use crate::transfer::wire::{FileIdentity, FileReadHead, FileReadRequest};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceFile {
    workspace_id: String,
    path: Option<String>,
}

pub(super) async fn git_diff(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    stream.read_body(0).await?;
    let query: WorkspaceFile = match serde_json::from_value(stream.head.metadata.clone()) {
        Ok(query) => query,
        Err(error) => {
            return send_error(stream, 400, ErrorCode::BadRequest, error.to_string()).await
        }
    };
    let diff = async {
        let workspace = services.state.workspaces.get(&query.workspace_id).await?;
        crate::git::diff(&workspace.root, query.path.as_deref()).await
    }
    .await;
    if !services.admission_valid() {
        return send_error(stream, 401, ErrorCode::Unauthorized, "connection authorization revoked").await;
    }
    super::endpoint::send_reply(
        stream,
        diff.map(String::into_bytes).map_err(crate::router::protocol_failure),
    )
    .await
}

pub(super) async fn write(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    let (workspace_id, path) = match serde_json::from_value(stream.head.metadata.clone()) {
        Ok(WorkspaceFile { workspace_id, path: Some(path) }) if stream.head.body_length.is_some() => (workspace_id, path),
        _ => return send_error(stream, 400, ErrorCode::BadRequest, "invalid file.write target or length").await,
    };
    let bytes = stream.read_body(genehub_proto::MAX_RPC_BODY_BYTES).await?;
    let content = match std::str::from_utf8(&bytes) {
        Ok(content) => content,
        Err(_) => return send_error(stream, 400, ErrorCode::BadRequest, "file.write requires UTF-8").await,
    };
    let state = &services.state;
    let result = match state.workspaces.resolve(&workspace_id, &path).await {
        Ok(path) if services.admission_valid() => {
            let result = crate::files::write(&path.root, &path.absolute, content);
            state.workspace_views.changed(&workspace_id);
            result.map(|()| Vec::new()).map_err(crate::router::protocol_failure)
        }
        Ok(_) => return send_error(stream, 401, ErrorCode::Unauthorized, "connection authorization revoked").await,
        Err(error) => Err(crate::router::protocol_failure(error)),
    };
    super::endpoint::send_reply(stream, result).await
}

const READ_STEP_BYTES: usize = 256 * 1024;

pub(super) async fn handle(stream: &mut ServerStream, _services: &PeerServices) -> Result<()> {
    stream.read_body(0).await?;
    let request: FileReadRequest = match serde_json::from_value(stream.head.metadata.clone()) {
        Ok(request) => request,
        Err(error) => {
            return send_error(
                stream,
                400,
                ErrorCode::BadRequest,
                format!("invalid file.read: {error}"),
            )
            .await
        }
    };
    let Some(path) = crate::guest_paths::inbound_absolute(&request.path) else {
        return send_error(
            stream,
            400,
            ErrorCode::BadRequest,
            "the source path must be absolute",
        )
        .await;
    };
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return send_error(
                stream,
                404,
                ErrorCode::NotFound,
                "the source file does not exist",
            )
            .await
        }
        Err(error) => {
            return send_error(
                stream,
                403,
                ErrorCode::Forbidden,
                format!("cannot open the source: {error}"),
            )
            .await
        }
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return send_error(
            stream,
            400,
            ErrorCode::BadRequest,
            "the source is not a regular file",
        )
        .await;
    }
    let identity = FileIdentity::of(&metadata);
    if request
        .expect
        .as_ref()
        .is_some_and(|expected| *expected != identity)
    {
        return send_error(
            stream,
            409,
            ErrorCode::Conflict,
            "sourceChanged: the source file changed since this transfer began",
        )
        .await;
    }

    let (remaining, sha256) = if request.digest {
        let mut hasher = Sha256::new();
        let mut step = vec![0u8; READ_STEP_BYTES];
        let mut total = 0u64;
        loop {
            let read = file.read(&mut step)?;
            if read == 0 {
                break;
            }
            total += read as u64;
            hasher.update(&step[..read]);
            // A multi-GB hash must not hold the runtime for its whole length.
            tokio::task::yield_now().await;
        }
        let after = FileIdentity::of(&file.metadata()?);
        if total != identity.size || after != identity {
            return send_error(
                stream,
                409,
                ErrorCode::Conflict,
                "sourceChanged: the source file changed while it was hashed",
            )
            .await;
        }
        (0, Some(format!("{:x}", hasher.finalize())))
    } else {
        if request.offset > identity.size {
            return send_error(stream, 416, ErrorCode::BadRequest,
                "the requested offset is past the end of the source").await;
        }
        file.seek(SeekFrom::Start(request.offset))?;
        (identity.size - request.offset, None)
    };
    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: serde_json::to_value(&FileReadHead { identity, sha256 })?,
            // Large files use the existing streaming envelope; the receiver
            // still checks the advertised file identity, final size and hash.
            // Keep the finite-exchange limit for bounded response heads.
            body_length: (remaining <= genehub_proto::MAX_FINITE_EXCHANGE_BODY_BYTES as u64)
                .then_some(remaining),
            error: None,
        })
        .await?;
    if remaining == 0 {
        return stream.finish().await;
    }
    let mut step = vec![0u8; READ_STEP_BYTES];
    let mut sent = 0u64;
    while sent < remaining {
        let want = usize::try_from(remaining - sent)
            .unwrap_or(usize::MAX)
            .min(READ_STEP_BYTES);
        let read = file.read(&mut step[..want])?;
        if read == 0 {
            anyhow::bail!("the source file shrank while it was streamed");
        }
        stream.write(&step[..read]).await?;
        sent += read as u64;
    }
    stream.finish().await
}
