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

pub(super) async fn git_diff(stream: &mut ServerStream, services: &PeerServices) -> Result<()> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DiffQuery {
        workspace_id: String,
        path: Option<String>,
    }
    stream.read_body(0).await?;
    let query: DiffQuery = match serde_json::from_value(stream.head.metadata.clone()) {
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

const READ_STEP_BYTES: usize = 256 * 1024;

pub(super) async fn handle(stream: &mut ServerStream, _services: &PeerServices) -> Result<()> {
    if !stream.read_body(0).await?.is_empty() {
        anyhow::bail!("file.read accepts no request body");
    }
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

    if request.digest {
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
        let head = FileReadHead {
            identity,
            sha256: Some(hex(&hasher.finalize())),
        };
        stream
            .respond(&ExchangeResponseHead {
                status: 200,
                metadata: serde_json::to_value(&head)?,
                body_length: Some(0),
                error: None,
            })
            .await?;
        return stream.finish().await;
    }

    if request.offset > identity.size {
        return send_error(
            stream,
            416,
            ErrorCode::BadRequest,
            "the requested offset is past the end of the source",
        )
        .await;
    }
    let remaining = identity.size - request.offset;
    file.seek(SeekFrom::Start(request.offset))?;
    stream
        .respond(&ExchangeResponseHead {
            status: 200,
            metadata: serde_json::to_value(&FileReadHead {
                identity: identity.clone(),
                sha256: None,
            })?,
            // Large files use the existing streaming envelope; the receiver
            // still checks the advertised file identity, final size and hash.
            // Keep the finite-exchange limit for bounded response heads.
            body_length: (remaining <= genehub_proto::MAX_FINITE_EXCHANGE_BODY_BYTES as u64)
                .then_some(remaining),
            error: None,
        })
        .await?;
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
