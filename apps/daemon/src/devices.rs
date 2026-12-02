//! Who is allowed to reach this machine from outside.
//!
//! The list lives here, on the machine, in the shape `authorized_keys` has:
//! one line per device, revoked by deleting it. No server is consulted, which
//! is the point — a control plane that is down, or hostile, must not be able to
//! decide who gets in (`docs/security-model.md` §4).
//!
//! A device never sends its secret after the exchange that created it. Both
//! sides prove knowledge of it over a fresh nonce instead, so occupying the
//! rendezvous slot in front of a client buys nothing: the impostor cannot
//! answer, and the client refuses to go on.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration, Utc};
use genehub_proto::{DeviceAuth, DeviceCredential, DeviceInfo, DeviceInvite, InviteAuth};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::channel_auth::{self, SessionKey};

// One generator for every secret and nonce in the product, front door included:
// device secrets, RTC capabilities and handshake nonces all have to come out of
// the same CSPRNG, and a second implementation is how one of them silently
// becomes weaker than the rest.
pub use genet_frontdoor::proof::random_token;

/// How long a freshly minted one-time pairing invite stays valid.
const INVITE_LIFETIME_MINUTES: i64 = 24 * 60;

/// How many recently used nonces to remember. Generous next to the handful of
/// connections a machine actually gets, and bounded so it cannot grow forever.
const NONCE_MEMORY: usize = 1024;
const MAX_INVITES: usize = 32;
const MAX_DEVICES: usize = 128;
const MAX_DEVICE_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    name: String,
    /// Stored in the clear, deliberately: this side has to compute its half of
    /// the mutual proof, which a hash of the secret cannot do. It sits in a
    /// 0600 file next to the machine identity, which is the same exposure.
    secret: String,
    paired_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    connections: usize,
}

/// Invites are not persisted. An invite means "right now I am waiting for a new
/// device"; surviving a restart would turn it into a standing offer.
struct Invite {
    id: String,
    secret: String,
    expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Persisted<'a> {
    authority_version: u8,
    devices: &'a [Device],
}

struct State {
    devices: Vec<Device>,
    invites: Vec<Invite>,
    seen_nonces: VecDeque<String>,
}

pub struct Devices {
    path: PathBuf,
    state: Mutex<State>,
    pub(crate) projection: crate::dataplane::sync::Projection,
    /// False when the file exists but could not be read at startup. Pairing
    /// then fails instead of persisting an empty list over the real one.
    writable: bool,
}

impl Devices {
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let (mut devices, writable) = match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(file) => match migrate_devices(&path, &raw, file) {
                    Ok(devices) => (devices, true),
                    Err(error) => {
                        tracing::error!(%error, "device authority migration failed; preserving original and denying access");
                        (Vec::new(), false)
                    }
                },
                Err(error) => {
                    // Keep the bytes: starting from an empty list is fine,
                    // but the next pairing must not overwrite the only copy.
                    let backup = path.with_extension(format!(
                        "corrupt-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_secs())
                            .unwrap_or_default()
                    ));
                    let moved = std::fs::rename(&path, &backup);
                    tracing::error!(
                        %error,
                        backup = %backup.display(),
                        kept = moved.is_ok(),
                        "devices.json is unreadable; starting from an empty list"
                    );
                    (Vec::new(), moved.is_ok())
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
            Err(error) => {
                tracing::error!(
                    %error,
                    "devices.json could not be read; refusing to overwrite it"
                );
                (Vec::new(), false)
            }
        };
        devices = devices.into_iter().take(MAX_DEVICES).collect();
        Devices {
            path,
            state: Mutex::new(State {
                devices,
                invites: Vec::new(),
                seen_nonces: VecDeque::new(),
            }),
            writable,
            projection: Default::default(),
        }
    }

    pub fn list(&self) -> Vec<DeviceInfo> {
        let state = self.state.lock().unwrap();
        state
            .devices
            .iter()
            .map(|device| DeviceInfo {
                id: device.id.clone(),
                name: device.name.clone(),
                paired_at: device.paired_at.to_rfc3339(),
                last_seen_at: device.last_seen_at.map(|at| at.to_rfc3339()),
                connected: device.connections != 0,
            })
            .collect()
    }

    pub fn authorized(&self, device_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .devices
            .iter()
            .any(|device| device.id == device_id)
    }

    /// Mints a one-time code. `rendezvous_url` is filled in by the caller,
    /// which is the only part of the system that knows whether this machine is
    /// currently reachable from outside.
    pub fn invite(&self) -> DeviceInvite {
        let id = format!("inv_{}", uuid::Uuid::new_v4().simple());
        let secret = random_token();
        let code = format!("{id}.{secret}");
        let expires_at = Utc::now() + Duration::minutes(INVITE_LIFETIME_MINUTES);
        let mut state = self.state.lock().unwrap();
        let now = Utc::now();
        state.invites.retain(|invite| invite.expires_at > now);
        if state.invites.len() >= MAX_INVITES {
            state.invites.remove(0);
        }
        state.invites.push(Invite {
            id,
            secret,
            expires_at,
        });
        DeviceInvite {
            code,
            rendezvous_url: None,
            expires_at: expires_at.to_rfc3339(),
        }
    }

    /// Authenticates a pairing-link PSK without consuming it. Consumption is
    /// the later encrypted claim, so a Relay cannot steal the invite merely by
    /// replaying or racing the public Hello.
    pub fn authenticate_invite(
        &self,
        auth: &InviteAuth,
        server_nonce: &str,
    ) -> Result<(String, String, SessionKey)> {
        validate_nonce(&auth.nonce)?;
        let mut state = self.state.lock().unwrap();
        let now = Utc::now();
        state.invites.retain(|invite| invite.expires_at > now);
        let invite = state
            .invites
            .iter()
            .find(|invite| invite.id == auth.invite_id)
            .ok_or_else(|| anyhow!("this pairing link is no longer valid"))?;
        let context = format!("invite:{}", auth.invite_id);
        let (answer, key) = channel_auth::accept_proof(
            &invite.secret,
            &context,
            &auth.nonce,
            server_nonce,
            &auth.proof,
        )?;
        self.remember_nonce(&mut state, &auth.nonce)?;
        Ok((auth.invite_id.clone(), answer, key))
    }

    /// Atomically consumes a previously authenticated invite on the encrypted
    /// bootstrap channel and creates the real long-lived device credential.
    pub fn claim_authenticated(
        &self,
        invite_id: &str,
        device_name: &str,
    ) -> Result<(DeviceCredential, String)> {
        let device_name = validate_device_name(device_name)?;
        let mut state = self.state.lock().unwrap();
        let now = Utc::now();
        state.invites.retain(|invite| invite.expires_at > now);
        let position = state
            .invites
            .iter()
            .position(|invite| invite.id == invite_id)
            .ok_or_else(|| anyhow!("this pairing link is no longer valid"))?;
        if state.devices.len() >= MAX_DEVICES {
            return Err(anyhow!(
                "this machine has reached its authorized-device limit"
            ));
        }
        let device = Device {
            id: format!("d_{}", random_token()),
            name: device_name,
            secret: random_token(),
            paired_at: now,
            last_seen_at: None,
            connections: 0,
        };
        let credential = DeviceCredential {
            device_id: device.id.clone(),
            machine_id: String::new(),
            secret: device.secret.clone(),
            machine_name: String::new(),
            fingerprint: String::new(),
        };
        let id = device.id.clone();
        self.commit_devices(&mut state, |devices| devices.push(device))?;
        state.invites.remove(position);
        Ok((credential, id))
    }

    /// Authenticates a device and derives a connection-specific key.
    ///
    /// Both fresh nonces and the device id are bound into the transcript. A
    /// relay that records one whole connection
    /// therefore cannot replay its signed requests after reconnect or on a
    /// different device channel.
    pub fn authenticate_session(
        &self,
        auth: &DeviceAuth,
        server_nonce: &str,
    ) -> Result<(String, String, SessionKey)> {
        let mut state = self.state.lock().unwrap();
        validate_nonce(&auth.nonce)?;
        let position = state
            .devices
            .iter()
            .position(|device| device.id == auth.device_id)
            .ok_or_else(|| anyhow!("this device is not authorized on this machine"))?;
        let device_id = auth.device_id.clone();
        let context = channel_auth::device_context(&device_id);
        let (answer, key) = channel_auth::accept_proof(
            &state.devices[position].secret,
            &context,
            &auth.nonce,
            server_nonce,
            &auth.proof,
        )?;
        self.remember_nonce(&mut state, &auth.nonce)?;
        self.commit_devices(&mut state, |devices| {
            devices[position].last_seen_at = Some(Utc::now())
        })?;
        Ok((device_id, answer, key))
    }

    /// Removes the durable authorization and publishes its committed version.
    pub fn revoke(&self, device_id: &str) -> Result<bool> {
        let mut state = self.state.lock().unwrap();
        if !state.devices.iter().any(|device| device.id == device_id) {
            return Ok(false);
        }
        self.commit_devices(&mut state, |devices| {
            devices.retain(|device| device.id != device_id)
        })?;
        Ok(true)
    }

    /// Track carrier lifetime and publish transitions across zero connections.
    pub(crate) fn connection_changed(&self, device_id: &str, opened: bool) {
        let mut state = self.state.lock().unwrap();
        self.projection.confirm_observation(|| {
            let mut changed = false;
            let devices = state.devices.iter_mut();
            for device in devices.filter(|device| device.id == device_id) {
                let before = device.connections;
                device.connections = if opened {
                    before + 1
                } else {
                    before.saturating_sub(1)
                };
                changed |= (before == 0) != (device.connections == 0);
            }
            changed
        });
    }

    /// Rejects a nonce that has been used before.
    ///
    /// Without this, a proof observed once could be replayed forever, and the
    /// whole point of not sending the secret would be lost.
    fn remember_nonce(&self, state: &mut State, nonce: &str) -> Result<()> {
        if state.seen_nonces.iter().any(|seen| seen == nonce) {
            return Err(anyhow!("this challenge has already been used"));
        }
        if state.seen_nonces.len() >= NONCE_MEMORY {
            state.seen_nonces.pop_front();
        }
        state.seen_nonces.push_back(nonce.to_string());
        Ok(())
    }

    fn commit_devices(
        &self,
        state: &mut State,
        change: impl FnOnce(&mut Vec<Device>),
    ) -> Result<()> {
        if !self.writable {
            anyhow::bail!("devices.json could not be read at startup; refusing to overwrite it");
        }
        let mut devices = state.devices.clone();
        change(&mut devices);
        self.projection.commit_confirmed(
            || save_devices(&self.path, &devices).map(|()| devices),
            |devices| state.devices = devices,
        )
    }
}

fn save_devices(path: &std::path::Path, devices: &[Device]) -> Result<()> {
    crate::dataplane::file_table::FileTableAdapter(path).replace(
        &Persisted {
            authority_version: 1,
            devices,
        },
        true,
    )
}

/// Only the old on-disk reader knows grant names. Restricted or unknown old
/// credentials are removed, never upgraded into full machine authorization.
fn migrate_devices(
    path: &std::path::Path,
    raw: &str,
    mut file: serde_json::Value,
) -> Result<Vec<Device>> {
    let version = match file.get("authorityVersion") {
        None => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| anyhow!("invalid device authority version"))?,
    };
    anyhow::ensure!(version <= 1, "unsupported device authority format");
    let Some(serde_json::Value::Array(rows)) = file.get_mut("devices").map(serde_json::Value::take)
    else {
        anyhow::bail!("invalid devices list");
    };
    let needs_migration = version == 0
        || rows
            .iter()
            .any(|r| r.get("grants").is_some() || r.get("grantsVersion").is_some());
    let mut devices = Vec::new();
    for row in rows {
        let grant_version = match row.get("grantsVersion") {
            None => 0,
            Some(v) => match v.as_u64() {
                Some(v) => v,
                None => continue,
            },
        };
        let full = grant_version <= 1
            && match row.get("grants") {
                None => version == 1 || row.get("grantsVersion").is_none(),
                Some(serde_json::Value::Array(values)) => {
                    let names: Option<std::collections::BTreeSet<_>> =
                        values.iter().map(|v| v.as_str()).collect();
                    names.is_some_and(|names| {
                        let current = [
                            "handshake",
                            "read",
                            "session",
                            "files",
                            "git",
                            "pty",
                            "pty:unconfined",
                            "devices",
                            "settings",
                            "speech",
                            "services",
                            "update",
                        ]
                        .into_iter()
                        .collect();
                        let old: std::collections::BTreeSet<_> = [
                            "handshake",
                            "read",
                            "session",
                            "files",
                            "git",
                            "pty",
                            "devices",
                            "settings",
                            "update",
                        ]
                        .into_iter()
                        .collect();
                        let mut old_speech = old.clone();
                        old_speech.insert("speech");
                        names == current
                            || (grant_version == 0 && (names == old || names == old_speech))
                    })
                }
                _ => false,
            };
        if full {
            devices.push(serde_json::from_value::<Device>(row)?);
        }
    }
    if needs_migration {
        // Each attempt gets its own private original, including failed writes.
        let backup = path.with_extension(format!(
            "pre-full-access-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        crate::config::save_private(&backup, raw.as_bytes())?;
        save_devices(path, &devices)?;
        tracing::info!(
            retained = devices.len(),
            "device authority migrated; restricted legacy credentials require pairing again"
        );
    }
    Ok(devices)
}

fn validate_device_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(anyhow!(
            "the device name must contain 1 through {MAX_DEVICE_NAME_CHARS} characters"
        ));
    }
    if name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
    }) {
        return Err(anyhow!(
            "the device name cannot contain control or bidirectional-formatting characters"
        ));
    }
    Ok(name.to_string())
}

fn validate_nonce(nonce: &str) -> Result<()> {
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(anyhow!(
            "the challenge must be exactly 16 random bytes in lowercase hexadecimal"
        ));
    }
    Ok(())
}

/// Where clients meet this machine.
///
/// Derived from the machine identity so it survives restarts, and from the
/// secret so it cannot be guessed by anyone who merely knows the machine id.
pub fn rendezvous_id(machine_id: &str, machine_secret: &str) -> String {
    let digest =
        Sha256::digest(format!("genehub-rendezvous:{machine_id}:{machine_secret}").as_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> (Devices, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let devices = Devices::load(dir.path().join("devices.json"));
        (devices, dir)
    }

    fn nonce() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Completes the protocol-v3 invitation handshake and its one encrypted
    /// claim RPC, which is the shape every other test leans on.
    fn claim(devices: &Devices, name: &str) -> (String, String) {
        let invite = devices.invite();
        let (invite_id, invite_secret) = invite.code.split_once('.').unwrap();
        let client_nonce = nonce();
        let server_nonce = nonce();
        let context = format!("invite:{invite_id}");
        devices
            .authenticate_invite(
                &InviteAuth {
                    invite_id: invite_id.to_string(),
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof(invite_secret, &context, &client_nonce),
                },
                &server_nonce,
            )
            .expect("a fresh invitation authenticates");
        let (credential, _) = devices
            .claim_authenticated(invite_id, name)
            .expect("the authenticated invitation is redeemable");
        (credential.device_id, credential.secret)
    }

    #[test]
    fn a_corrupt_device_file_is_kept_aside_before_an_empty_list_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        std::fs::write(&path, "{not json").unwrap();

        let devices = Devices::load(&path);

        assert!(devices.writable, "a backed-up file can be replaced safely");
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("devices.corrupt-")
            })
            .expect("the unreadable file is kept aside");
        assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), "{not json");
    }

    #[test]
    fn a_claimed_device_establishes_a_fresh_mutually_authenticated_session() {
        let (devices, _dir) = devices();
        let (device_id, secret) = claim(&devices, "phone");

        let client_nonce = nonce();
        let server_nonce = nonce();
        let context = channel_auth::device_context(&device_id);
        let (_, answer, _key) = devices
            .authenticate_session(
                &DeviceAuth {
                    device_id,
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof(&secret, &context, &client_nonce),
                },
                &server_nonce,
            )
            .expect("an authorized device gets in");
        channel_auth::verify_proof(
            &channel_auth::server_proof(&secret, &context, &client_nonce, &server_nonce),
            &answer,
        )
        .unwrap();
    }

    #[test]
    fn invalid_device_names_do_not_consume_the_invite_or_touch_disk() {
        let (devices, dir) = devices();
        let invite = devices.invite();
        let (invite_id, _) = invite.code.split_once('.').unwrap();
        let invalid = format!("phone\u{202e}{}", "x".repeat(80));
        let error = devices
            .claim_authenticated(invite_id, &invalid)
            .unwrap_err();
        assert!(format!("{error:#}").contains("device name"));
        assert!(!dir.path().join("devices.json").exists());
        assert!(devices.claim_authenticated(invite_id, "手机浏览器").is_ok());
    }

    #[test]
    fn invite_and_device_collections_have_hard_limits() {
        let (devices, _dir) = devices();
        for _ in 0..MAX_INVITES + 5 {
            devices.invite();
        }
        assert_eq!(devices.state.lock().unwrap().invites.len(), MAX_INVITES);
    }

    #[test]
    fn an_invite_works_exactly_once() {
        let (devices, _dir) = devices();
        let invite = devices.invite();
        let (invite_id, _) = invite.code.split_once('.').unwrap();
        devices
            .claim_authenticated(invite_id, "phone")
            .expect("the first use is the one that counts");
        let error = devices
            .claim_authenticated(invite_id, "laptop")
            .expect_err("a spent invite is worthless");
        assert!(format!("{error:#}").contains("no longer valid"));
    }

    #[test]
    fn an_invitation_id_without_its_secret_cannot_open_the_bootstrap_channel() {
        let (devices, _dir) = devices();
        let invite = devices.invite();
        let (invite_id, _) = invite.code.split_once('.').unwrap();
        let client_nonce = nonce();
        assert!(devices
            .authenticate_invite(
                &InviteAuth {
                    invite_id: invite_id.to_string(),
                    nonce: client_nonce,
                    proof: "not-the-proof".into(),
                },
                &nonce(),
            )
            .is_err());
    }

    #[test]
    fn a_forged_credential_is_refused() {
        let (devices, _dir) = devices();
        let (device_id, _) = claim(&devices, "phone");

        let client_nonce = nonce();
        let context = channel_auth::device_context(&device_id);
        assert!(devices
            .authenticate_session(
                &DeviceAuth {
                    device_id,
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof("a-guess", &context, &client_nonce),
                },
                &nonce(),
            )
            .is_err());
    }

    #[test]
    fn an_unknown_device_is_refused() {
        let (devices, _dir) = devices();
        let client_nonce = nonce();
        assert!(
            devices
                .authenticate_session(
                    &DeviceAuth {
                        device_id: "d_nobody".into(),
                        nonce: client_nonce.clone(),
                        proof: channel_auth::client_proof(
                            "whatever",
                            "device:d_nobody",
                            &client_nonce,
                        ),
                    },
                    &nonce(),
                )
                .is_err()
        );
    }

    /// An observed proof is bound to its nonce, and a nonce is good once. This
    /// is what keeps the exchange safe on a wire someone else can read.
    #[test]
    fn replaying_a_proof_does_not_work() {
        let (devices, _dir) = devices();
        let (device_id, secret) = claim(&devices, "phone");

        let client_nonce = nonce();
        let context = channel_auth::device_context(&device_id);
        let auth = DeviceAuth {
            device_id,
            nonce: client_nonce.clone(),
            proof: channel_auth::client_proof(&secret, &context, &client_nonce),
        };
        devices
            .authenticate_session(&auth, &nonce())
            .expect("the first use is fine");
        assert!(devices.authenticate_session(&auth, &nonce()).is_err());
    }

    #[test]
    fn revoking_removes_the_device_and_announces_it() {
        let (devices, _dir) = devices();
        let (device_id, secret) = claim(&devices, "phone");
        let offline = devices.projection.revision();
        devices.connection_changed(&device_id, true);
        devices.connection_changed(&device_id, true);
        devices.connection_changed(&device_id, false);
        assert_eq!(devices.projection.revision(), offline + 1);
        assert!(devices.list()[0].connected);
        devices.connection_changed(&device_id, false);
        assert_eq!(devices.projection.revision(), offline + 2);
        assert!(!devices.list()[0].connected);
        devices.connection_changed(&device_id, true);
        devices.connection_changed(&device_id, true);
        let mut changes = devices.projection.subscribe();
        let revision = *changes.borrow();

        assert!(devices.revoke(&device_id).unwrap());
        assert!(changes.has_changed().unwrap());
        assert_eq!(*changes.borrow(), revision + 1);
        assert!(!devices.authorized(&device_id));
        assert!(devices.list().is_empty());
        changes.borrow_and_update();
        devices.connection_changed(&device_id, false);
        devices.connection_changed(&device_id, false);
        devices.connection_changed(&device_id, true);
        assert!(!changes.has_changed().unwrap());
        assert!(devices.list().is_empty());

        let client_nonce = nonce();
        let context = channel_auth::device_context(&device_id);
        assert!(devices
            .authenticate_session(
                &DeviceAuth {
                    device_id,
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof(&secret, &context, &client_nonce),
                },
                &nonce(),
            )
            .is_err());
    }

    #[test]
    fn failed_device_write_keeps_the_last_committed_roster() {
        let (devices, _dir) = devices();
        let (device_id, secret) = claim(&devices, "phone");
        devices.connection_changed(&device_id, true);
        let before = devices.projection.revision();
        let changes = devices.projection.subscribe();
        crate::config::fail_next_private_save(&devices.path);
        assert!(devices.revoke(&device_id).is_err());
        let challenge = nonce();
        let auth = DeviceAuth {
            device_id: device_id.clone(),
            nonce: challenge.clone(),
            proof: channel_auth::client_proof(
                &secret,
                &channel_auth::device_context(&device_id),
                &challenge,
            ),
        };
        crate::config::fail_next_private_save(&devices.path);
        assert!(devices.authenticate_session(&auth, &nonce()).is_err());
        assert!(devices.authorized(&device_id));
        assert!(devices.list()[0].connected);
        assert_eq!(devices.list()[0].last_seen_at, None);
        assert!(!changes.has_changed().unwrap());
        assert_eq!(devices.projection.revision(), before);
    }

    #[test]
    fn device_revoke_confirms_a_replacement_reported_as_failed() {
        for step in [
            crate::config::tests::file_replace_test_hooks::Step::Replaced,
            crate::config::tests::file_replace_test_hooks::Step::DirectorySynced,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("devices.json");
            let devices = Devices::load(&path);
            let (device_id, _) = claim(&devices, "phone");
            let revision = devices.projection.revision();
            let changes = devices.projection.subscribe();
            crate::config::tests::file_replace_test_hooks::fail_next_file_replace_at(&path, step);

            assert!(devices.revoke(&device_id).unwrap());

            assert!(!devices.authorized(&device_id));
            assert!(devices.list().is_empty());
            assert_eq!(*changes.borrow(), revision + 1);
            assert!(changes.has_changed().unwrap());
            let reopened = Devices::load(&path);
            assert!(!reopened.authorized(&device_id));
            assert!(reopened.list().is_empty());
        }
    }

    #[test]
    fn revoking_something_that_is_not_there_is_not_an_error() {
        let (devices, _dir) = devices();
        assert!(!devices.revoke("d_nobody").unwrap());
    }

    #[test]
    fn revocation_removes_all_persisted_rows_for_the_same_device() {
        let (devices, _dir) = devices();
        let (revoked, _) = claim(&devices, "phone");
        let (retained, _) = claim(&devices, "tablet");
        {
            let mut state = devices.state.lock().unwrap();
            let duplicate = state
                .devices
                .iter()
                .find(|device| device.id == revoked)
                .unwrap()
                .clone();
            state.devices.push(duplicate);
            save_devices(&devices.path, &state.devices).unwrap();
        }
        let devices = Devices::load(&devices.path);
        let revision = devices.projection.revision();
        assert_eq!(devices.list().len(), 3);

        assert!(devices.revoke(&revoked).unwrap());
        assert!(!devices.authorized(&revoked));
        assert!(devices.authorized(&retained));
        assert_eq!(devices.projection.revision(), revision + 1);

        let reopened = Devices::load(&devices.path);
        assert!(!reopened.authorized(&revoked));
        assert!(reopened.authorized(&retained));
        assert_eq!(reopened.list().len(), 1);
    }

    #[test]
    fn the_list_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let (device_id, secret) = {
            let devices = Devices::load(&path);
            let paired = claim(&devices, "phone");
            devices.connection_changed(&paired.0, true);
            assert!(devices.list()[0].connected);
            let challenge = nonce();
            let proof = channel_auth::client_proof(
                &paired.1,
                &channel_auth::device_context(&paired.0),
                &challenge,
            );
            let auth = DeviceAuth {
                device_id: paired.0.clone(),
                nonce: challenge,
                proof,
            };
            devices.authenticate_session(&auth, &nonce()).unwrap();
            paired
        };

        let devices = Devices::load(&path);
        assert_eq!(devices.list().len(), 1);
        assert!(!devices.list()[0].connected);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved["devices"][0].get("connections").is_none());
        let client_nonce = nonce();
        let context = channel_auth::device_context(&device_id);
        assert!(devices
            .authenticate_session(
                &DeviceAuth {
                    device_id,
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof(&secret, &context, &client_nonce),
                },
                &nonce(),
            )
            .is_ok());
    }

    #[test]
    fn an_expired_invite_is_gone() {
        let (devices, _dir) = devices();
        let invite = devices.invite();
        let (invite_id, invite_secret) = invite.code.split_once('.').unwrap();
        {
            let mut state = devices.state.lock().unwrap();
            for entry in state.invites.iter_mut() {
                entry.expires_at = Utc::now() - Duration::minutes(1);
            }
        }
        let client_nonce = nonce();
        let context = format!("invite:{invite_id}");
        assert!(devices
            .authenticate_invite(
                &InviteAuth {
                    invite_id: invite_id.to_string(),
                    nonce: client_nonce.clone(),
                    proof: channel_auth::client_proof(invite_secret, &context, &client_nonce,),
                },
                &nonce(),
            )
            .is_err());
    }

    /// Two machines must not share a slot, and knowing a machine id must not be
    /// enough to work out where it meets its clients.
    #[test]
    fn the_rendezvous_id_is_stable_and_depends_on_the_secret() {
        assert_eq!(rendezvous_id("m1", "s1"), rendezvous_id("m1", "s1"));
        assert_ne!(rendezvous_id("m1", "s1"), rendezvous_id("m1", "s2"));
        assert_eq!(rendezvous_id("m1", "s1").len(), 32);
    }
}
