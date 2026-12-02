use crate::{config::Enrollment, state::Shared};
use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

const PROTOCOL: &str = "genehub-preview-certificate-v1";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Envelope {
    pub suffix: String,
    pub expires_at_ms: i64,
    nonce: String,
    sealed: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Certificate {
    certificate: String,
    key: String,
    expires_at_ms: i64,
}

#[derive(Clone)]
pub(crate) struct Material {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub suffix: String,
    pub expires_at_ms: i64,
}

pub(crate) fn binding(enrollment: &Enrollment) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(enrollment.secret.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(PROTOCOL.as_bytes());
    mac.update(&[0]);
    mac.update(enrollment.daemon_id.as_bytes());
    mac.finalize().into_bytes().into()
}

fn directory(state: &Shared) -> PathBuf {
    state.paths.root.join("preview-tls")
}

pub(crate) fn cached(state: &Shared, enrollment: &Enrollment) -> Option<Material> {
    let path = directory(state).join("certificate.json");
    let metadata = crate::config::sensitive_metadata(&path).ok()?;
    crate::config::reject_link_or_reparse(&path, &metadata).ok()?;
    if !metadata.is_file() || metadata.len() > 112 * 1024 {
        return None;
    }
    let envelope: Envelope = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    install(state, enrollment, envelope, false).ok()
}

pub(crate) fn install(
    state: &Shared,
    enrollment: &Enrollment,
    envelope: Envelope,
    cache: bool,
) -> Result<Material> {
    if envelope.expires_at_ms <= chrono::Utc::now().timestamp_millis()
        || envelope.suffix.len() > 220
        || !envelope.suffix.contains('.')
        || !envelope.suffix.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
    {
        bail!("invalid managed preview certificate scope");
    }
    let nonce = STANDARD.decode(&envelope.nonce)?;
    if nonce.len() != 12 {
        bail!("invalid managed preview certificate nonce");
    }
    let aad = format!("{PROTOCOL}\0{}", envelope.suffix);
    let sealed = STANDARD.decode(&envelope.sealed)?;
    let cipher = Aes256Gcm::new((&binding(enrollment)).into());
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            aes_gcm::aead::Payload {
                msg: &sealed,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("managed preview certificate could not be opened"))?;
    let material: Certificate =
        serde_json::from_slice(&plain).context("invalid managed TLS material")?;
    if material.expires_at_ms != envelope.expires_at_ms {
        bail!("managed preview certificate has inconsistent expiry");
    }
    let dir = directory(state);
    crate::config::ensure_real_directory(&dir)?;
    crate::config::restrict_dir_to_owner(&dir)?;
    let version = format!("{:x}", Sha256::digest(&plain));
    let cert = dir.join(format!("{version}.crt"));
    let key = dir.join(format!("{version}.key"));
    // Versioned paths keep a running TLS worker on the last complete pair.
    for (path, contents) in [(&cert, material.certificate), (&key, material.key)] {
        let present = crate::config::sensitive_metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && crate::config::reject_link_or_reparse(path, &metadata).is_ok()
        });
        if !present || fs::read(path).ok().as_deref() != Some(contents.as_bytes()) {
            crate::config::save_private(path, contents.as_bytes())?;
        }
    }
    if cache {
        crate::config::save_private(
            &dir.join("certificate.json"),
            &serde_json::to_vec(&envelope)?,
        )?;
    }
    Ok(Material {
        cert,
        key,
        suffix: envelope.suffix,
        expires_at_ms: envelope.expires_at_ms,
    })
}
