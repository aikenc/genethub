use std::io::{self, Write};

use anyhow::{ensure, Result};
use genehub_proto::{registry::ViewRegistration, SyncBatch};
use serde::Serialize;

pub(crate) fn frame_limit(view: Option<&ViewRegistration>) -> usize {
    if view.is_some_and(ViewRegistration::bulk_read) {
        genehub_proto::MAX_SYNC_READ_BYTES
    } else {
        genehub_proto::MAX_SYNC_MESSAGE_BYTES
    }
}

const TARGET_FRAME_BYTES: usize = 128 * 1024;

/// Greedy partitioning fills at least one target's worth of payload in each
/// pair of adjacent parts. Reserve their prefixes outside the payload budget.
pub(crate) fn wire_limit(payload: usize) -> usize {
    let maximum_parts = 2 * (payload / TARGET_FRAME_BYTES) + 1;
    payload + maximum_parts * super::frame::MESSAGE_PREFIX_BYTES
}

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

fn encoded_len(value: &impl Serialize) -> Result<usize> {
    let mut bytes = ByteCount(0);
    serde_json::to_writer(&mut bytes, value)?;
    Ok(bytes.0)
}

/// Check both capacity limits before producing any frame. Large directory
/// changes can end cleanly so the next stream reopens from its confirmed base.
pub(super) async fn prepare_frames(
    batch: &SyncBatch,
    frame_limit: usize,
    total_limit: usize,
    reconnect_limit: Option<usize>,
) -> Result<Option<impl Iterator<Item = Result<Vec<u8>>> + '_>> {
    let template = SyncBatch {
        version: batch.version.as_str(),
        base_version: batch.base_version.as_deref(),
        reset: batch.reset,
        complete: false,
        ops: &[][..],
    };
    let header = encoded_len(&template)?;
    ensure!(
        header <= frame_limit && header <= total_limit,
        "sync publication header exceeds byte budget"
    );
    let target = TARGET_FRAME_BYTES.min(frame_limit);
    let mut from = 0;
    let mut size = header;
    let mut total = header;
    // "true" is one byte shorter than the conservative multipart header.
    let mut unframed = header - usize::from(batch.complete);
    let mut ranges = Vec::new();
    let mut budget = crate::blocking::WorkBudget::new();
    for (index, op) in batch.ops.iter().enumerate() {
        budget.checkpoint().await;
        let length = encoded_len(op)?;
        unframed += length + usize::from(index > 0);
        if reconnect_limit.is_some_and(|limit| unframed > limit) {
            return Ok(None);
        }
        ensure!(
            header + length <= frame_limit,
            "sync object exceeds frame budget"
        );
        if index > from && size + length + 1 > target {
            ranges.push(from..index);
            total += header;
            from = index;
            size = header;
        }
        let bytes = length + usize::from(index > from);
        size += bytes;
        total += bytes;
        ensure!(
            total <= total_limit,
            "sync publication exceeds total budget"
        );
    }
    ranges.push(from..batch.ops.len());
    let last = ranges.len() - 1;
    Ok(Some(ranges.into_iter().enumerate().map(
        move |(index, range)| {
            super::frame::encode_message(&SyncBatch {
                complete: batch.complete && index == last,
                ops: &batch.ops[range],
                ..template
            })
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use genehub_proto::SyncOp;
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
        let frames = prepare_frames(&input, limit, 400_000, None)
            .await
            .unwrap()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(frames.len(), 3);
        let wire: usize = frames.iter().map(Vec::len).sum();
        let prefix = super::super::frame::MESSAGE_PREFIX_BYTES;
        // The sender counts a conservative header (final "true" is one byte shorter).
        let ceiling = wire - frames.len() * prefix + 1;
        assert!(prepare_frames(&input, limit, ceiling, None)
            .await
            .unwrap()
            .is_some());
        assert!(wire > ceiling + prefix);
        assert!(wire <= wire_limit(ceiling));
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
        assert!(prepare_frames(&input, 90_000, 400_000, None).await.is_err());
        assert!(prepare_frames(&input, 160_000, 200_000, None)
            .await
            .is_err());
        let exact = serde_json::to_vec(&input).unwrap().len();
        assert!(prepare_frames(&input, 160_000, 400_000, Some(exact - 1))
            .await
            .unwrap()
            .is_none());
        assert!(prepare_frames(&input, 160_000, 400_000, Some(exact))
            .await
            .unwrap()
            .is_some());
    }
}
