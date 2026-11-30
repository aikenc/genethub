//! HTTP messages used by local CLI and desktop supervision.

use std::io::{self, Read};

use crate::proof::{
    health_proof, random_token, shutdown_proof, token_matches, unix_seconds,
    ADMISSION_LIFETIME_SECS,
};

pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub fn health_request(challenge: &str) -> String {
    format!("GET /health?challenge={challenge} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
}

pub fn shutdown_request(token: &str, pid: u32, machine_id: &str, fingerprint: &str) -> String {
    let challenge = random_token();
    let expiry = unix_seconds().saturating_add(ADMISSION_LIFETIME_SECS);
    let proof = shutdown_proof(token, &challenge, pid, machine_id, fingerprint, expiry);
    format!("POST /shutdown?challenge={challenge}&pid={pid}&expiresAt={expiry}&proof={proof} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Bound the response even if a different listener owns the reused port.
/// Partial bytes are retained on I/O failure, but an oversized response cannot
/// supply a usable prefix to a caller that tries to authenticate a partial read.
pub fn read_response(reader: &mut impl Read, answer: &mut Vec<u8>) -> io::Result<()> {
    answer.clear();
    let read = reader
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(answer);
    if answer.len() > MAX_RESPONSE_BYTES {
        answer.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "loopback supervision response exceeds 64 KiB",
        ));
    }
    read.map(drop)
}

pub fn matches_health(
    answer: &[u8],
    token: &str,
    challenge: &str,
    pid: u32,
    machine_id: &str,
    fingerprint: &str,
) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Health {
        pid: u32,
        machine_id: String,
        fingerprint: String,
        proof: String,
    }

    if !answer.starts_with(b"HTTP/1.1 200") {
        return false;
    }
    let Some(header_end) = answer.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let Ok(found) = serde_json::from_slice::<Health>(&answer[header_end + 4..]) else {
        return false;
    };
    let expected = health_proof(token, challenge, pid, machine_id, fingerprint);
    found.pid == pid
        && found.machine_id == machine_id
        && found.fingerprint == fingerprint
        && token_matches(&expected, &found.proof)
}
