use std::io::{self, Write};
use std::ops::Range;

use anyhow::{ensure, Result};
use genehub_proto::{SyncBatch, SyncOp};
use serde::Serialize;

const TARGET_FRAME_BYTES: usize = 128 * 1024;

struct ByteCount(usize);
impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encoded_len(value: &impl Serialize) -> Result<usize> {
    let mut bytes = ByteCount(0);
    serde_json::to_writer(&mut bytes, value)?;
    Ok(bytes.0)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Frame<'a> {
    version: &'a str,
    base_version: Option<&'a str>,
    reset: bool,
    complete: bool,
    ops: &'a [SyncOp],
}

impl<'a> Frame<'a> {
    fn new(batch: &'a SyncBatch, complete: bool, ops: &'a [SyncOp]) -> Self {
        Self {
            version: &batch.version,
            base_version: batch.base_version.as_deref(),
            reset: batch.reset,
            complete,
            ops,
        }
    }
}

pub(crate) struct Publication<'a> {
    batch: &'a SyncBatch,
    ranges: Vec<Range<usize>>,
}

impl<'a> Publication<'a> {
    /// Check both capacity limits before writing the first frame. All ranges
    /// describe the same immutable version and base.
    pub(crate) async fn prepare(
        batch: &'a SyncBatch,
        frame_limit: usize,
        total_limit: usize,
    ) -> Result<Self> {
        let header = encoded_len(&Frame::new(batch, false, &[]))?;
        ensure!(
            header <= frame_limit && header <= total_limit,
            "sync publication header exceeds byte budget"
        );
        let target = TARGET_FRAME_BYTES.min(frame_limit);
        let mut from = 0;
        let mut size = header;
        let mut total = 0;
        let mut ranges = Vec::new();
        let mut budget = crate::blocking::WorkBudget::new();
        for (index, op) in batch.ops.iter().enumerate() {
            budget.checkpoint().await;
            let length = encoded_len(op)?;
            ensure!(
                header + length <= frame_limit,
                "sync object exceeds frame budget"
            );
            if index > from && size + length + 1 > target {
                ranges.push(from..index);
                total += size;
                from = index;
                size = header;
            }
            size += length + usize::from(index > from);
            ensure!(
                total + size <= total_limit,
                "sync publication exceeds total budget"
            );
        }
        ranges.push(from..batch.ops.len());
        Ok(Self { batch, ranges })
    }

    pub(crate) fn frames(&self) -> impl Iterator<Item = Result<Vec<u8>>> + '_ {
        self.ranges.iter().enumerate().map(|(index, range)| {
            let complete = self.batch.complete && index == self.ranges.len() - 1;
            super::endpoint::encode_message(&Frame::new(
                self.batch, complete, &self.batch.ops[range.clone()],
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn batch(width: usize) -> SyncBatch {
        SyncBatch {
            version: "current".into(),
            base_version: Some("previous".into()),
            reset: false,
            complete: true,
            ops: (0..3)
                .map(|index| SyncOp::Put {
                    key: index.to_string(),
                    value: json!("界🗺".repeat(width)),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn encoded_frames_share_a_version_and_preserve_multibyte_objects() {
        let input = batch(15_000);
        let limit = 160_000;
        let publication = Publication::prepare(&input, limit, 400_000).await.unwrap();
        let frames = publication.frames().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|message| message.len() <= limit + 4));
        let mut ops = Vec::new();
        for (index, message) in frames.iter().enumerate() {
            assert_eq!(
                u32::from_be_bytes(message[..4].try_into().unwrap()) as usize,
                message.len() - 4,
            );
            let part: SyncBatch = serde_json::from_slice(&message[4..]).unwrap();
            assert_eq!(part.version, input.version);
            assert_eq!(part.base_version, input.base_version);
            assert_eq!(part.complete, index == frames.len() - 1);
            ops.extend(part.ops);
        }
        assert_eq!(ops, input.ops);
    }

    #[tokio::test]
    async fn admission_rejects_an_oversize_object_or_publication_before_a_frame_exists() {
        let input = batch(15_000);
        assert!(Publication::prepare(&input, 90_000, 400_000).await.is_err());
        assert!(Publication::prepare(&input, 160_000, 200_000)
            .await
            .is_err());
    }
}
