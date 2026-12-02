//! Newline-delimited JSON on a child process pipe. The caller owns the schema
//! and can require a complete frame or accept an EOF-terminated line.

use std::io;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub(crate) struct StdioSyncBridge<R> {
    reader: BufReader<R>,
    buffer: Vec<u8>,
    limit: u64,
}

impl<R: AsyncRead + Unpin> StdioSyncBridge<R> {
    pub(crate) fn new(reader: R, limit: u64) -> Self {
        Self {
            reader: BufReader::new(reader),
            buffer: Vec::new(),
            limit,
        }
    }

    pub(crate) async fn read(&mut self, require_newline: bool) -> io::Result<Option<&[u8]>> {
        self.buffer.clear();
        let size = (&mut self.reader)
            .take(self.limit)
            .read_until(b'\n', &mut self.buffer)
            .await?;
        if size == 0 {
            return Ok(None);
        }
        if self.buffer.last() == Some(&b'\n') {
            self.buffer.pop();
        } else if require_newline || size as u64 == self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete or oversized stdio frame",
            ));
        }
        if self.buffer.last() == Some(&b'\r') {
            self.buffer.pop();
        }
        Ok(Some(&self.buffer))
    }
}

pub(crate) async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &impl Serialize,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(frame)?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .context("writing stdio frame")?;
    writer.flush().await?;
    Ok(())
}
