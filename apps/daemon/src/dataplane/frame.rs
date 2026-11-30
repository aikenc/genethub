use anyhow::{anyhow, Context, Result};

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

/// A complete length-prefixed message, or a prefix waiting for more bytes.
pub(crate) fn message_payload<'a>(
    input: &'a [u8],
    max: usize,
    error: &str,
) -> Result<Option<&'a [u8]>> {
    let Some((prefix, payload)) = input.split_at_checked(MESSAGE_PREFIX_BYTES) else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(prefix.try_into()?) as usize;
    anyhow::ensure!((1..=max).contains(&length), "{error}");
    Ok(payload.get(..length))
}

pub(crate) fn json_message<T: serde::de::DeserializeOwned>(
    input: &[u8],
    max: usize,
    error: &str,
) -> Result<Option<(T, usize)>> {
    message_payload(input, max, error)?
        .map(|payload| {
            Ok((
                serde_json::from_slice(payload)?,
                payload.len() + MESSAGE_PREFIX_BYTES,
            ))
        })
        .transpose()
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
        for cut in 0..6 {
            assert_eq!(message_payload(&bytes[..cut], 2, "invalid").unwrap(), None);
        }
        assert_eq!(
            message_payload(&bytes, 2, "invalid").unwrap(),
            Some(&b"ab"[..])
        );
        assert_eq!(
            message_payload(&bytes[6..], 2, "invalid").unwrap(),
            Some(&b"c"[..])
        );
        assert_eq!(
            message_payload(&bytes[..4], 1, "invalid")
                .unwrap_err()
                .to_string(),
            "invalid"
        );
        assert!(message_payload(&[0; 4], 2, "invalid").is_err());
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
