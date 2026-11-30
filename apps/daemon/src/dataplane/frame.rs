use anyhow::{anyhow, Context, Result};
use bytes::Buf;

pub use genehub_proto::{
    DataFrameKind as Kind, DATA_FRAME_HEADER_BYTES as HEADER_BYTES,
    MAX_DATA_PAYLOAD_BYTES as MAX_PAYLOAD_BYTES,
};
#[cfg(test)]
use genehub_proto::{SECURE_RECORD_HEADER_BYTES, SECURE_RECORD_TAG_BYTES};

pub(crate) const MESSAGE_PREFIX_BYTES: usize = size_of::<u32>();

pub(crate) fn encode_message(message: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut wire = Vec::with_capacity(128);
    wire.extend_from_slice(&[0; MESSAGE_PREFIX_BYTES]);
    serde_json::to_writer(&mut wire, message)?;
    let length =
        u32::try_from(wire.len() - MESSAGE_PREFIX_BYTES).context("event message is too large")?;
    wire[..MESSAGE_PREFIX_BYTES].copy_from_slice(&length.to_be_bytes());
    Ok(wire)
}

/// Consume a complete message from contiguous storage (a slice or a BytesMut).
pub(crate) fn take_message<T>(
    input: &mut impl Buf,
    max: usize,
    error: &str,
    decode: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    let Some((prefix, payload)) = input.chunk().split_at_checked(MESSAGE_PREFIX_BYTES) else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(prefix.try_into()?) as usize;
    anyhow::ensure!((1..=max).contains(&length), "{error}");
    let Some(payload) = payload.get(..length) else {
        return Ok(None);
    };
    let message = decode(payload)?;
    input.advance(length + MESSAGE_PREFIX_BYTES);
    Ok(Some(message))
}

pub(crate) fn json_message<T: serde::de::DeserializeOwned>(
    input: &mut impl Buf,
    max: usize,
    error: &str,
) -> Result<Option<T>> {
    take_message(input, max, error, |payload| {
        serde_json::from_slice(payload).map_err(Into::into)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub stream_id: u32,
    pub value: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.payload.len() > MAX_PAYLOAD_BYTES {
            return Err(anyhow!("data frame payload exceeds the 16 KiB wire limit"));
        }
        if matches!(self.kind, Kind::Ping | Kind::Pong) != (self.stream_id == 0) {
            return Err(anyhow!("only endpoint control frames use stream zero"));
        }
        let mut wire = Vec::with_capacity(HEADER_BYTES + self.payload.len());
        wire.push(genehub_proto::DATA_PLANE_VERSION as u8);
        wire.push(self.kind as u8);
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&self.stream_id.to_be_bytes());
        wire.extend_from_slice(&self.value.to_be_bytes());
        wire.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        wire.extend_from_slice(&self.payload);
        Ok(wire)
    }

    pub fn decode(wire: &[u8]) -> Result<Self> {
        if wire.len() < HEADER_BYTES
            || wire[0] != genehub_proto::DATA_PLANE_VERSION as u8
            || u16::from_be_bytes(wire[2..4].try_into().unwrap()) != 0
        {
            return Err(anyhow!("invalid data frame header"));
        }
        let kind = Kind::from_byte(wire[1]).ok_or_else(|| anyhow!("unknown data frame kind"))?;
        let stream_id = u32::from_be_bytes(wire[4..8].try_into().unwrap());
        let value = u32::from_be_bytes(wire[8..12].try_into().unwrap());
        let length = u32::from_be_bytes(wire[12..16].try_into().unwrap()) as usize;
        if length > MAX_PAYLOAD_BYTES || HEADER_BYTES + length != wire.len() {
            return Err(anyhow!("invalid data frame payload length"));
        }
        if matches!(kind, Kind::Ping | Kind::Pong) != (stream_id == 0) {
            return Err(anyhow!("invalid data frame control stream"));
        }
        Ok(Self {
            kind,
            stream_id,
            value,
            payload: wire[HEADER_BYTES..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_message_framing_validates_length_before_waiting_for_payload() {
        let bytes = [0, 0, 0, 2, b'a', b'b', 0, 0, 0, 1, b'c'];
        let decode = |payload: &[u8]| Ok(payload.to_vec());
        for cut in 0..6 {
            assert_eq!(
                take_message(&mut &bytes[..cut], 2, "invalid", decode).unwrap(),
                None
            );
        }
        let mut input = bytes.as_slice();
        assert_eq!(
            take_message(&mut input, 2, "invalid", decode).unwrap(),
            Some(b"ab".to_vec())
        );
        assert_eq!(
            take_message(&mut input, 2, "invalid", decode).unwrap(),
            Some(b"c".to_vec())
        );
        assert!(input.is_empty());
        assert_eq!(
            take_message(&mut &bytes[..4], 1, "invalid", decode)
                .unwrap_err()
                .to_string(),
            "invalid"
        );
        assert!(take_message(&mut &[0; 4][..], 2, "invalid", decode).is_err());
    }

    #[test]
    fn the_message_cursor_keeps_partial_or_invalid_frames_unconsumed() -> Result<()> {
        let frame = encode_message(&23)?;
        let mut pending = bytes::BytesMut::from(&frame[..5]);
        assert_eq!(json_message::<u32>(&mut pending, 10, "invalid")?, None);
        assert_eq!(pending.as_ref(), &frame[..5]);
        pending.extend_from_slice(&frame[5..]);
        pending.extend_from_slice(&frame);
        assert!(json_message::<String>(&mut pending, 10, "invalid").is_err());
        assert_eq!(pending.len(), frame.len() * 2);
        assert_eq!(json_message::<u32>(&mut pending, 10, "invalid")?, Some(23));
        assert_eq!(pending.as_ref(), frame.as_slice());
        assert_eq!(json_message::<u32>(&mut pending, 10, "invalid")?, Some(23));
        assert!(pending.is_empty());
        Ok(())
    }

    #[test]
    fn matches_the_web_binary_golden_vector() {
        let frame = Frame {
            kind: Kind::Data,
            stream_id: 0x0102_0304,
            value: 0x0506_0708,
            payload: b"abc".to_vec(),
        };
        assert_eq!(
            frame.encode().unwrap(),
            vec![4, 3, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 3, b'a', b'b', b'c']
        );
        assert_eq!(Frame::decode(&frame.encode().unwrap()).unwrap(), frame);
    }

    #[test]
    fn secure_wire_budget_is_exact() {
        let frame = Frame {
            kind: Kind::Data,
            stream_id: 1,
            value: 1,
            payload: vec![0; MAX_PAYLOAD_BYTES],
        };
        let wire = frame;
        assert_eq!(
            wire.encode().unwrap().len() + SECURE_RECORD_HEADER_BYTES + SECURE_RECORD_TAG_BYTES,
            genehub_proto::MAX_DATA_FRAME_BYTES
        );
        let mut oversized = wire;
        oversized.payload.push(0);
        assert!(oversized.encode().is_err());
    }
}
