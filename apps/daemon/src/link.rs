//! This machine's relationship with a Hub.
//!
//! Pairing has to work while the daemon is running, not only at startup: the
//! user pairs from the app they already have open, and the uplink must come up
//! right then rather than after a restart nobody told them to do. So the
//! enrollment lives here, behind a lock, together with the uplink it owns.

use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use genehub_proto::{HubClaimResult, HubMachine, HubStatus, HubTicket};
use tokio::sync::Mutex;

use crate::config::Enrollment;
use crate::hub;
use crate::state::AppState;
use crate::transport::fabric::FabricUplink;

enum Stage {
    Unpaired,
    Pairing {
        hub_url: String,
        code: hub::PairingCode,
        /// Aborted if a second pairing starts before this one finishes.
        task: tokio::task::JoinHandle<()>,
    },
    Paired {
        enrollment: Enrollment,
        uplink: FabricUplink,
        publisher: tokio::task::JoinHandle<()>,
    },
    /// Kept until the next attempt, so the reason stays on screen rather than
    /// reverting to "unpaired" as if nothing had happened.
    Failed {
        hub_url: String,
        message: String,
    },
}

impl Stage {
    fn status(&self) -> HubStatus {
        match self {
            Stage::Unpaired => HubStatus::Unpaired,
            Stage::Pairing { hub_url, code, .. } => pairing_status(hub_url, code),
            Stage::Paired {
                enrollment, uplink, ..
            } => HubStatus::Paired {
                hub_url: enrollment.hub_url.clone(),
                machine_id: enrollment.machine_id.clone(),
                online: uplink.is_online(),
            },
            Stage::Failed { hub_url, message } => HubStatus::Failed {
                hub_url: hub_url.clone(),
                message: message.clone(),
            },
        }
    }

    fn paired(state: &Arc<AppState>, enrollment: Enrollment) -> Self {
        Self::Paired {
            uplink: FabricUplink::start(state.clone(), enrollment.clone()),
            publisher: publish_workspaces(state, &enrollment),
            enrollment,
        }
    }
}

pub struct Link {
    stage: Mutex<Stage>,
    /// Weak, because the state owns this link: an `Arc` both ways would keep
    /// the whole daemon alive after shutdown.
    state: Weak<AppState>,
}

pub type SharedLink = Arc<Link>;

impl Link {
    pub fn new() -> SharedLink {
        Arc::new(Link {
            stage: Mutex::new(Stage::Unpaired),
            state: Weak::new(),
        })
    }

    /// Called once the state exists, since the uplink needs it to serve
    /// requests. Dials the Hub straight away if this machine is already
    /// enrolled; an unenrolled machine is simply local-only, which is a
    /// perfectly good way to use the product.
    pub async fn attach(self: &mut Arc<Self>, state: &Arc<AppState>) {
        let link = Arc::get_mut(self).expect("attach happens before the link is shared");
        link.state = Arc::downgrade(state);

        if let Some(enrollment) = state.machine.enrollment.clone() {
            *link.stage.lock().await = Stage::paired(state, enrollment);
        }
    }

    pub async fn status(&self) -> HubStatus {
        self.stage.lock().await.status()
    }

    /// Asks the Hub for a code and returns as soon as there is one to show.
    ///
    /// Approval happens in someone's browser and can take minutes, so the wait
    /// runs in the background: the caller gets the code immediately and watches
    /// `status` for the rest.
    pub async fn pair(
        self: &Arc<Self>,
        hub_url: &str,
        display_name: Option<String>,
    ) -> Result<HubStatus> {
        let (status, _) = self.start(hub_url, display_name, false).await?;
        Ok(status)
    }

    /// Pairs without anyone approving anything: the Hub mints a temporary
    /// identity and approves this machine in the same breath.
    ///
    /// Returns the way back into that identity — a one-time link to open in a
    /// browser, and a recovery key. Nothing else knows them, so a caller that
    /// drops them has thrown away the only ways in.
    pub async fn trial(
        self: &Arc<Self>,
        hub_url: &str,
        display_name: Option<String>,
    ) -> Result<HubClaimResult> {
        let (status, claim) = self.start(hub_url, display_name, true).await?;
        let claim = claim.ok_or_else(|| anyhow::anyhow!("the Hub started no trial"))?;
        Ok(HubClaimResult { status, claim })
    }

    /// A fresh link into this machine's owner, for showing as a QR code.
    pub async fn claim_link(&self) -> Result<HubClaimResult> {
        let stage = self.stage.lock().await;
        let Stage::Paired { enrollment, .. } = &*stage else {
            anyhow::bail!("这台机器还没有连到 Hub，没有可分享的身份；先在设置里连一个");
        };
        let claim = hub::Client::new(&enrollment.hub_url)
            .claim_link(enrollment)
            .await?;
        Ok(HubClaimResult {
            status: stage.status(),
            claim,
        })
    }

    /// The owner's other machines, so a client can offer to switch to one.
    ///
    /// An empty list for a machine with no Hub, rather than an error: "nowhere
    /// else to go" is the truth on a self-hosted machine, and a switcher that
    /// refuses to draw is not an improvement over one with a single entry.
    pub async fn rtc_config(&self, run_id: Option<&str>) -> Result<serde_json::Value> {
        let enrollment = match &*self.stage.lock().await {
            Stage::Paired { enrollment, .. } => enrollment.clone(),
            _ => anyhow::bail!("No paired Channel ICE provider"),
        };
        hub::Client::new(&enrollment.hub_url)
            .rtc_config(&enrollment, run_id)
            .await
    }

    pub async fn machines(&self) -> Result<Vec<HubMachine>> {
        let enrollment = match &*self.stage.lock().await {
            Stage::Paired { enrollment, .. } => enrollment.clone(),
            _ => return Ok(Vec::new()),
        };
        hub::Client::new(&enrollment.hub_url)
            .machines(&enrollment)
            .await
    }

    /// A one-time address for reaching one of them.
    pub async fn connect(&self, machine_id: &str) -> Result<HubTicket> {
        match &*self.stage.lock().await {
            Stage::Paired { enrollment, .. } => {
                hub::Client::new(&enrollment.hub_url)
                    .ticket(enrollment, machine_id)
                    .await
            }
            _ => anyhow::bail!("这台机器还没有连到 Hub，没法替你去连别的机器"),
        }
    }

    pub async fn preview_share(
        &self,
        id: &str,
        expires_at_ms: i64,
    ) -> Result<genehub_proto::PreviewShareLink> {
        match &*self.stage.lock().await {
            Stage::Paired { enrollment, .. } => {
                hub::Client::new(&enrollment.hub_url)
                    .preview_share(enrollment, id, expires_at_ms)
                    .await
            }
            _ => anyhow::bail!("这台机器尚未连接 Hub，无法生成分享链接"),
        }
    }

    pub(crate) async fn preview_enrollment(&self) -> Result<Enrollment> {
        match &*self.stage.lock().await {
            Stage::Paired { enrollment, .. } => Ok(enrollment.clone()),
            _ => anyhow::bail!("这台机器尚未连接 Hub，无法开启独立预览"),
        }
    }

    async fn start(
        self: &Arc<Self>,
        hub_url: &str,
        display_name: Option<String>,
        trial: bool,
    ) -> Result<(HubStatus, Option<hub::Trial>)> {
        if let Stage::Paired { enrollment, .. } = &*self.stage.lock().await {
            anyhow::bail!(
                "this machine is already paired with {}; unpair first",
                enrollment.hub_url
            );
        }

        let client = hub::Client::new(hub_url);
        let name = display_name.unwrap_or_else(default_display_name);
        let code = client.start_pairing(&name).await?;
        // Claimed before the waiting starts, so a failure here is reported to
        // the caller rather than disappearing into a background task.
        let claimed = match trial {
            true => Some(client.claim_trial(&code).await?),
            false => None,
        };

        // Nobody has to approve a trial — the Hub already did, in the call
        // above — so there is nothing to wait for in the background. Finishing
        // here is what makes the difference between handing back a machine that
        // is paired and handing back a screen that asks for a code no one will
        // ever type. It also means a failed enrollment is reported to the caller
        // instead of leaving the machine stuck half-paired.
        if let Some(claim) = claimed {
            let outcome = self.complete(&client, &code).await;
            self.settle(hub_url, outcome).await;
            return Ok((self.status().await, Some(claim)));
        }

        let mut stage = self.stage.lock().await;
        let task = tokio::spawn({
            let link = self.clone();
            let hub_url = hub_url.to_string();
            let code = code.clone();
            async move {
                let outcome = link.complete(&client, &code).await;
                link.settle(&hub_url, outcome).await;
            }
        });
        let previous = std::mem::replace(
            &mut *stage,
            Stage::Pairing {
                hub_url: hub_url.to_string(),
                code: code.clone(),
                task,
            },
        );
        // A second attempt supersedes the first. Leaving both polling would let
        // the older one win a race and enroll under a code nobody is reading.
        if let Stage::Pairing { task, .. } = previous {
            task.abort();
        }

        self.invalidate_status();
        Ok((pairing_status(hub_url, &code), claimed))
    }

    /// Wait for approval and get the enrollment from the Hub.
    async fn complete(&self, client: &hub::Client, code: &hub::PairingCode) -> Result<Enrollment> {
        let token = client.await_approval(code).await?;
        let state = self.state()?;
        client
            .enroll(
                &token,
                &state.machine.machine_id,
                &state.machine.fingerprint(),
            )
            .await
    }

    async fn settle(&self, hub_url: &str, outcome: Result<Enrollment>) {
        let mut stage = self.stage.lock().await;
        let installed = async {
            let enrollment = outcome?;
            let state = self.state()?;
            state
                .commit_machine_state(
                    &[&state.hub_sync],
                    |machine| {
                        machine.enrollment = Some(enrollment.clone());
                        Ok(enrollment)
                    },
                    |enrollment| {
                        tracing::info!("paired with {}", enrollment.hub_url);
                        state
                            .diagnostics
                            .record("hub", "pairing.complete", "ok", None);
                        *stage = Stage::paired(&state, enrollment);
                        state.static_preview.enrollment_changed();
                    },
                )
                .await
        }
        .await;
        if let Err(error) = installed {
            tracing::warn!("pairing failed: {error:#}");
            if let Ok(state) = self.state() {
                state
                    .diagnostics
                    .record("hub", "pairing.complete", "error", Some("control"));
            }
            *stage = Stage::Failed {
                hub_url: hub_url.to_string(),
                message: format!("{error:#}"),
            };
            self.invalidate_status();
        }
    }

    fn invalidate_status(&self) {
        if let Some(state) = self.state.upgrade() {
            state.hub_sync.invalidate();
        }
    }

    /// Forgets the Hub.
    ///
    /// Best effort on the Hub's side: a machine that cannot reach the Hub must
    /// still be able to stop talking to it, so a failed call there does not
    /// keep the enrollment on disk.
    pub async fn unpair(&self) -> Result<()> {
        let mut stage = self.stage.lock().await;
        let previous = if matches!(*stage, Stage::Paired { .. }) {
            let state = self.state()?;
            state
                .commit_machine_state(
                    &[&state.hub_sync],
                    |machine| {
                        machine.enrollment = None;
                        Ok(())
                    },
                    |()| std::mem::replace(&mut *stage, Stage::Unpaired),
                )
                .await?
        } else {
            let previous = std::mem::replace(&mut *stage, Stage::Unpaired);
            if let Stage::Pairing { task, .. } = &previous {
                task.abort();
            }
            self.invalidate_status();
            previous
        };
        drop(stage);
        if let Ok(state) = self.state() {
            state.static_preview.enrollment_changed();
        }
        if let Stage::Paired {
            enrollment,
            uplink,
            publisher,
        } = previous
        {
            drop(uplink);
            publisher.abort();
            if let Err(error) = hub::Client::new(&enrollment.hub_url)
                .unenroll(&enrollment)
                .await
            {
                tracing::warn!("the Hub was not told about the unpair: {error:#}");
            }
        }
        Ok(())
    }

    /// Drops the outbound connection without forgetting the enrollment.
    pub async fn stop(&self) {
        match &*self.stage.lock().await {
            Stage::Paired {
                uplink, publisher, ..
            } => {
                uplink.stop();
                publisher.abort();
            }
            Stage::Pairing { task, .. } => task.abort(),
            _ => {}
        }
    }

    fn state(&self) -> Result<Arc<AppState>> {
        self.state
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the daemon is shutting down"))
    }
}

/// Keeps Hub discovery current without giving every workspace mutation a
/// network dependency. Only a changed revision is uploaded; failures retry and
/// never prevent the local daemon from serving the workspace.
fn publish_workspaces(
    state: &Arc<AppState>,
    enrollment: &Enrollment,
) -> tokio::task::JoinHandle<()> {
    let mut changes = state.workspaces.projection.subscribe();
    let weak_state = Arc::downgrade(state);
    let enrollment = enrollment.clone();
    tokio::spawn(async move {
        let client = hub::Client::new(&enrollment.hub_url);
        let mut published: Option<crate::workspace::WorkspaceCatalog> = None;
        let mut retry_seconds = 5u64;
        loop {
            changes.borrow_and_update();
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            let known = published
                .as_ref()
                .map(|catalog| (catalog.generation.as_str(), catalog.revision));
            let generation = known
                .map(|(generation, _)| generation)
                .or(enrollment.workspace_catalog_generation.as_deref());
            let catalog = state
                .workspaces
                .catalog_after(known)
                .await
                .context("workspace catalogue projection failed");
            drop(state);
            let uploaded = match catalog {
                Ok(Some(catalog)) => sync_catalog_version(
                    &client,
                    &weak_state,
                    &enrollment,
                    &catalog,
                    published.as_ref(),
                    generation,
                )
                .await
                .context("workspace catalogue was not published and durably acknowledged")
                .map(|_| Some(catalog)),
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            match uploaded {
                Ok(Some(version)) => {
                    published = Some(version);
                    retry_seconds = 5;
                }
                Ok(None) => {}
                Err(error) => {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    state
                        .diagnostics
                        .record("hub", "catalog.sync", "error", Some("control"));
                    drop(state);
                    tracing::warn!(error = %format_args!("{error:#}"), "workspace catalogue update failed");
                    tokio::time::sleep(std::time::Duration::from_secs(retry_seconds)).await;
                    retry_seconds = (retry_seconds * 2).min(300);
                    continue;
                }
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    })
}

/// Returns the acknowledged generation and revision together after a
/// successful publish and any required durable generation update.
/// Hub catalogue PUTs are idempotent if the saved cursor is still old.
async fn sync_catalog_version(
    client: &hub::Client,
    weak_state: &Weak<AppState>,
    enrollment: &Enrollment,
    catalog: &crate::workspace::WorkspaceCatalog,
    previous: Option<&crate::workspace::WorkspaceCatalog>,
    generation: Option<&str>,
) -> Result<crate::workspace::CatalogVersion> {
    let replaces_generation = generation.filter(|generation| *generation != catalog.generation);
    client
        .sync_workspace_catalog(enrollment, catalog, previous, replaces_generation)
        .await?;

    if generation != Some(&catalog.generation) {
        let state = weak_state
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the daemon is shutting down"))?;
        state
            .commit_machine_state(
                &[],
                |machine| set_catalog_generation(machine, enrollment, &catalog.generation),
                |()| {},
            )
            .await?;
    }

    Ok((catalog.generation.clone(), catalog.revision))
}

/// Persists the catalogue CAS cursor without letting a stale background task
/// overwrite a newer enrollment created while its HTTP request was in flight.
fn set_catalog_generation(
    machine: &mut crate::config::MachineState,
    expected: &Enrollment,
    generation: &str,
) -> Result<()> {
    let enrollment = machine
        .enrollment
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("the Hub enrollment was removed"))?;
    if enrollment.hub_url != expected.hub_url
        || enrollment.machine_id != expected.machine_id
        || enrollment.daemon_id != expected.daemon_id
        || enrollment.secret != expected.secret
    {
        anyhow::bail!("the Hub enrollment changed while publishing the catalogue");
    }
    enrollment.workspace_catalog_generation = Some(generation.to_string());
    Ok(())
}

fn pairing_status(hub_url: &str, code: &hub::PairingCode) -> HubStatus {
    HubStatus::Pairing {
        hub_url: hub_url.to_string(),
        user_code: code.user_code.clone(),
        verification_uri: code.verification_uri.clone(),
        verification_uri_complete: code.verification_uri_complete.clone(),
        expires_at: code.expires_at.clone(),
        pair_proof: code.pair_proof.clone(),
    }
}

/// What the owner will see this machine called in their list.
pub fn default_display_name() -> String {
    std::env::var(crate::channel::ENV_MACHINE_NAME)
        .ok()
        .or_else(hostname)
        .unwrap_or_else(|| crate::channel::DEFAULT_MACHINE_NAME.to_string())
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MachineState;

    fn enrollment(generation: Option<&str>) -> Enrollment {
        Enrollment {
            hub_url: "https://hub.example/subpath".into(),
            machine_id: "machine-row".into(),
            daemon_id: "daemon-stable".into(),
            secret: "node-secret".into(),
            workspace_catalog_generation: generation.map(str::to_string),
        }
    }

    fn link() -> SharedLink {
        Link::new()
    }

    #[tokio::test]
    async fn a_fresh_machine_reports_no_hub_rather_than_an_error() {
        assert!(matches!(link().status().await, HubStatus::Unpaired));
    }

    #[tokio::test]
    async fn a_hub_that_cannot_be_reached_fails_the_call_instead_of_hanging() {
        // Port 1 is not a Hub, and connecting to it fails immediately.
        let error = link()
            .pair("http://127.0.0.1:1", Some("test".into()))
            .await
            .expect_err("pairing should fail");
        assert!(format!("{error:#}").contains("pairing code"));
    }

    #[tokio::test]
    async fn unpairing_a_machine_that_was_never_paired_is_not_an_error() {
        link().unpair().await.unwrap();
    }

    #[tokio::test]
    async fn hub_route_changes_publish_only_after_confirmed_local_writes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path());
        let path = paths.state_file();
        let enrollment = Enrollment {
            hub_url: "http://127.0.0.1:1".into(),
            ..enrollment(None)
        };
        let state = AppState::build(paths).await.unwrap();
        let mut link = Link::new();
        link.attach(&state).await;
        let mut changes = state.hub_sync.subscribe();
        let url = enrollment.hub_url.clone();
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        crate::config::fail_next_private_save(&path);
        link.settle(&url, Ok(enrollment.clone())).await;
        assert!(matches!(link.status().await, HubStatus::Failed { .. }));
        assert!(MachineState::load(&path).unwrap().enrollment.is_none());

        fail_next_file_replace_at(&path, Step::DirectorySynced);
        link.settle(&url, Ok(enrollment)).await;
        assert_eq!(*changes.borrow_and_update(), 2);
        assert!(matches!(link.status().await, HubStatus::Paired { .. }));

        crate::config::fail_next_private_save(&path);
        assert!(link.unpair().await.is_err());
        assert!(!changes.has_changed().unwrap());
        assert!(matches!(link.status().await, HubStatus::Paired { .. }));
        assert!(MachineState::load(&path).unwrap().enrollment.is_some());

        fail_next_file_replace_at(&path, Step::DirectorySynced);
        link.unpair().await.unwrap();
        assert_eq!(*changes.borrow(), 3);
        assert!(matches!(link.status().await, HubStatus::Unpaired));
        assert!(MachineState::load(&path).unwrap().enrollment.is_none());
    }

    #[test]
    fn catalog_acknowledgement_survives_config_recreation_without_crossing_enrollments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let expected = enrollment(Some("wcg_old"));
        MachineState {
            machine_id: "local-machine".into(),
            secret: "local-secret".into(),
            enrollment: Some(expected.clone()),
            rendezvous: None,
        }
        .save(&path)
        .unwrap();

        let mut state = MachineState::load(&path).unwrap();
        set_catalog_generation(&mut state, &expected, "wcg_new").unwrap();
        state.save(&path).unwrap();
        let persisted = MachineState::load_or_create(&path).unwrap();
        assert_eq!(
            persisted
                .enrollment
                .as_ref()
                .and_then(|value| value.workspace_catalog_generation.as_deref()),
            Some("wcg_new")
        );

        let stale = enrollment(Some("wcg_old"));
        let mut replacement = enrollment(Some("wcg_other"));
        replacement.secret = "rotated-secret".into();
        let mut state = persisted;
        state.enrollment = Some(replacement);
        state.save(&path).unwrap();
        let mut state = MachineState::load(&path).unwrap();
        assert!(set_catalog_generation(&mut state, &stale, "wcg_stale").is_err());
        assert_eq!(
            MachineState::load_or_create(&path)
                .unwrap()
                .enrollment
                .unwrap()
                .workspace_catalog_generation
                .as_deref(),
            Some("wcg_other"),
            "a stale publisher must not overwrite a rotated enrollment"
        );
    }

    #[tokio::test]
    async fn catalog_upload_retries_until_its_acknowledgement_is_durable() {
        let (hub_url, mut requests) = fake_catalog_hub(3).await;
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path().to_path_buf());
        let state_path = paths.state_file();
        let mut expected = enrollment(Some("wcg_previous"));
        expected.hub_url = hub_url.clone();
        MachineState {
            machine_id: "local-machine".into(),
            secret: "local-secret".into(),
            enrollment: Some(expected.clone()),
            rendezvous: None,
        }
        .save(&state_path)
        .unwrap();
        let state = AppState::build(paths.clone()).await.unwrap();
        let weak_state = Arc::downgrade(&state);
        let client = hub::Client::new(&hub_url);
        let catalog = state.workspaces.catalog_after(None).await.unwrap().unwrap();
        let generation = expected.workspace_catalog_generation.as_deref();

        crate::config::fail_next_private_save(&state_path);
        sync_catalog_version(&client, &weak_state, &expected, &catalog, None, generation)
            .await
            .expect_err("the successful PUT must not hide a failed cursor save");

        assert_eq!(
            MachineState::load(&state_path)
                .unwrap()
                .enrollment
                .unwrap()
                .workspace_catalog_generation
                .as_deref(),
            Some("wcg_previous")
        );
        let first = requests.recv().await.unwrap();
        assert_eq!(
            first["version"],
            serde_json::json!([catalog.generation, catalog.revision]).to_string()
        );
        assert_eq!(
            first["baseVersion"],
            serde_json::json!(["wcg_previous", null]).to_string()
        );

        // The outer sync loop has no acknowledged publication and retries. The fake
        // Hub has already advanced to the incoming generation, just like the
        // real idempotent endpoint, and accepts this replay instead of wedging
        // the daemon behind a permanent generation-conflict response.
        // If the completed replacement reports an error, the durable
        // acknowledgement can be confirmed without publishing it again.
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};
        fail_next_file_replace_at(&state_path, Step::DirectorySynced);
        let published =
            sync_catalog_version(&client, &weak_state, &expected, &catalog, None, generation)
                .await
                .unwrap();
        assert_eq!(published, (catalog.generation.clone(), catalog.revision));
        assert_eq!(
            MachineState::load(&state_path)
                .unwrap()
                .enrollment
                .unwrap()
                .workspace_catalog_generation
                .as_deref(),
            Some(&*catalog.generation)
        );
        let replay = requests.recv().await.unwrap();
        assert_eq!(replay, first);

        // A restarted publisher takes its CAS cursor from state.json. It may
        // harmlessly republish the current snapshot, but no longer claims to
        // replace the old generation.
        let restarted = MachineState::load(&state_path).unwrap().enrollment.unwrap();
        sync_catalog_version(
            &client,
            &weak_state,
            &restarted,
            &catalog,
            None,
            restarted.workspace_catalog_generation.as_deref(),
        )
        .await
        .unwrap();
        let after_restart = requests.recv().await.unwrap();
        assert_eq!(after_restart["version"], first["version"]);
        assert!(after_restart["baseVersion"].is_null());
        assert_eq!(after_restart["reset"], true);
    }

    #[tokio::test]
    async fn catalog_publisher_observes_workspace_commit_without_a_periodic_scan() {
        let (hub_url, mut requests) = fake_catalog_hub(2).await;
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path().to_path_buf());
        let expected = Enrollment {
            hub_url,
            ..enrollment(Some("wcg_previous"))
        };
        MachineState {
            machine_id: "local-machine".into(),
            secret: "local-secret".into(),
            enrollment: Some(expected.clone()),
            rendezvous: None,
        }
        .save(&paths.state_file())
        .unwrap();
        let state = AppState::build(paths).await.unwrap();
        let workspace = state
            .workspaces
            .open(dir.path(), Some("before".into()))
            .await
            .unwrap();
        let publisher = publish_workspaces(&state, &expected);
        let timeout = std::time::Duration::from_secs(5);
        let initial = tokio::time::timeout(timeout, requests.recv())
            .await
            .unwrap()
            .unwrap();
        state
            .workspaces
            .rename(&workspace.id, "after")
            .await
            .unwrap();
        let renamed = tokio::time::timeout(timeout, requests.recv())
            .await
            .unwrap()
            .unwrap();
        publisher.abort();

        assert_eq!(initial["reset"], true);
        assert_eq!(renamed["reset"], false);
        assert_eq!(renamed["baseVersion"], initial["version"]);
        assert_ne!(renamed["version"], initial["version"]);
        let ops = renamed["ops"].as_array().unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["key"], workspace.id);
        assert_eq!(ops[0]["value"]["reportedName"], "after");
        assert!(!renamed
            .to_string()
            .contains(&dir.path().to_string_lossy().to_string()));
    }

    #[tokio::test]
    async fn a_trial_comes_back_with_the_only_ways_into_the_identity() {
        let hub = fake_hub().await;
        let HubClaimResult {
            status,
            claim: trial,
        } = link()
            .trial(&hub, Some("测试机".into()))
            .await
            .expect("the trial should start");

        // Nothing on this machine keeps a copy, so a caller that drops these
        // has thrown away the identity. They have to come back with the call —
        // and they do even though enrolling cannot finish here, because this
        // `Link` has no daemon behind it. That is the property worth pinning:
        // the way back in must survive a failed enrollment, or someone ends up
        // with an identity they cannot reach and a machine that is not in it.
        assert_eq!(trial.claim_url, format!("{hub}/link/abc"));
        assert_eq!(trial.recovery_key.as_deref(), Some("rk-1"));

        // And nobody is left staring at a code to type: a trial was approved by
        // the Hub in the same breath as it was asked for.
        assert!(
            !matches!(status, HubStatus::Pairing { .. }),
            "a trial has nothing for anyone to approve, so it must not ask"
        );
    }

    #[tokio::test]
    async fn a_hub_that_refuses_the_trial_fails_the_call_rather_than_pairing_anyway() {
        let hub = fake_hub_refusing_trials().await;
        let error = link()
            .trial(&hub, Some("测试机".into()))
            .await
            .expect_err("the trial should fail");
        assert!(format!("{error:#}").contains("trial"));
    }

    /// A Hub that answers the two calls a trial makes, and nothing else.
    ///
    /// Hand-rolled rather than mocked: what is being checked is that the daemon
    /// reads a real HTTP reply the way the control plane writes one.
    async fn fake_hub() -> String {
        serve(|path, origin| match path {
            "/api/device-authorizations" => Some(format!(
                r#"{{"deviceCode":"dc","userCode":"AAAA-BBBB","verificationUri":"{origin}/activate","verificationUriComplete":"{origin}/activate?code=AAAA-BBBB","expiresAt":"2030-01-01T00:00:00Z","interval":5}}"#,
            )),
            "/api/trial" => Some(format!(
                r#"{{"claimUrl":"{origin}/link/abc","recoveryKey":"rk-1","expiresAt":"2030-01-01T00:00:00Z"}}"#,
            )),
            _ => None,
        })
        .await
    }

    async fn fake_hub_refusing_trials() -> String {
        serve(|path, origin| match path {
            "/api/device-authorizations" => Some(format!(
                r#"{{"deviceCode":"dc","userCode":"AAAA-BBBB","verificationUri":"{origin}/activate","verificationUriComplete":"{origin}/activate?code=AAAA-BBBB","expiresAt":"2030-01-01T00:00:00Z","interval":5}}"#,
            )),
            _ => None,
        })
        .await
    }

    /// A strict but idempotent catalogue endpoint: replacing a different
    /// generation needs the current cursor, while replaying the already
    /// applied generation succeeds regardless of an old replacement cursor.
    async fn fake_catalog_hub(
        request_count: usize,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (requests_tx, requests_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut current_generation = "wcg_previous".to_string();
            for _ in 0..request_count {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 4096];
                let mut used = 0usize;
                let (header_end, content_length) = loop {
                    if used == buffer.len() {
                        buffer.resize(buffer.len() * 2, 0);
                    }
                    let read = socket.read(&mut buffer[used..]).await.unwrap();
                    assert!(read > 0, "catalogue request ended before its body");
                    used += read;
                    let request = String::from_utf8_lossy(&buffer[..used]);
                    let Some(end) = request.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = request[..end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if used >= end + 4 + length {
                        break (end, length);
                    }
                };
                let body = &buffer[header_end + 4..header_end + 4 + content_length];
                let json: serde_json::Value = serde_json::from_slice(body).unwrap();
                let version: (String, u64) =
                    serde_json::from_str(json["version"].as_str().unwrap()).unwrap();
                let base: Option<(String, Option<u64>)> = json["baseVersion"]
                    .as_str()
                    .map(|token| serde_json::from_str(token).unwrap());
                let accepted = version.0 == current_generation
                    || (json["reset"] == true
                        && base.as_ref().is_some_and(|(generation, revision)| {
                            *generation == current_generation && revision.is_none()
                        }));
                if accepted {
                    current_generation = version.0;
                }
                requests_tx.send(json).unwrap();
                let status = if accepted {
                    "204 No Content"
                } else {
                    "409 Conflict"
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        (origin, requests_rx)
    }

    async fn serve(answer: fn(&str, &str) -> Option<String>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let served_origin = origin.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0u8; 2048];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let response = match answer(&path, &served_origin) {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        origin
    }
}
