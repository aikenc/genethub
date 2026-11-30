//! Update handoff joins the existing inbox dispatcher, never a second sender.
use super::*;
use crate::state::Shared;
use genet_frontdoor::managed_update as records;
use records::{Continuation, Progress, Request};

impl SessionManager {
    pub(crate) async fn bind_update(&self, state: &Shared, request: &Request) -> Result<()> {
        let id = request
            .resume_session
            .as_ref()
            .ok_or_else(|| anyhow!("update has no continuation Session"))?;
        let live = self.live(id).await?;
        let _interaction = live.interaction_lock.lock().await;
        let meta = live.meta.lock().await;
        anyhow::ensure!(
            !meta.inbox.paused
                && live.status().await != SessionStatus::Closed
                && !live.closing.load(Ordering::SeqCst),
            "original Session was explicitly paused or closed"
        );
        let path = records::session_file(&state.paths.root, id)?;
        if let Ok(prior) = records::read::<Continuation>(&path) {
            if prior.request_id == request.request_id {
                live.update_waiting
                    .store(prior.state == "waiting", Ordering::SeqCst);
                return Ok(());
            }
            anyhow::ensure!(
                !matches!(prior.state.as_str(), "waiting" | "ready"),
                "Session already has an unfinished update handoff"
            );
        }
        records::write_continuation(
            &state.paths.root,
            &Continuation {
                request_id: request.request_id.clone(),
                session_id: id.clone(),
                state: "waiting".into(),
                error: None,
            },
        )?;
        live.update_waiting.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Restore only actual update handoffs once at startup. A handoff can
    /// finish while its original session has no queued input, so looking just
    /// at inbox entries would lose its completion notification.
    pub(crate) async fn recover_updates(&self, state: &Shared) -> Result<()> {
        let directory = records::root(&state.paths.root).join("sessions");
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let mut budget = crate::blocking::WorkBudget::new();
        for entry in entries {
            budget.checkpoint().await;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "reading update continuation entry failed");
                    continue;
                }
            };
            if entry.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let recovered: Result<()> = async {
                let continuation: Continuation = records::read(&entry.path())?;
                anyhow::ensure!(
                    records::session_file(&state.paths.root, &continuation.session_id)?
                        == entry.path(),
                    "update continuation identity does not match its file"
                );
                if continuation.state == "waiting" {
                    self.live(&continuation.session_id)
                        .await?
                        .update_waiting
                        .store(true, Ordering::SeqCst);
                }
                Ok(())
            }
            .await;
            if let Err(error) = recovered {
                tracing::warn!(%error, "recovering update continuation failed; inspect its recorded request");
            }
        }
        Ok(())
    }
    /// Returns true only while this Session is awaiting its update result.
    pub(super) async fn update_blocks_delivery(
        &self,
        state: &Shared,
        live: &Arc<Live>,
        session_id: &str,
    ) -> bool {
        if !live.update_waiting.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(path) = records::session_file(&state.paths.root, session_id) else {
            live.update_waiting.store(false, Ordering::SeqCst);
            return false;
        };
        let continuation = {
            let _work = crate::diagnostics::work::FileScope::new(
                crate::diagnostics::work::FileWork::UpdateContinuation,
            );
            records::read::<Continuation>(&path)
        };
        let Ok(mut c) = continuation else {
            // A transient read failure is not a terminal update. Retain the
            // known handoff so the next dispatch retries its durable record.
            return false;
        };
        if c.state != "waiting" {
            live.update_waiting.store(false, Ordering::SeqCst);
            return false;
        }
        let meta = live.meta.lock().await.clone();
        let result:Result<bool>=async {
            let dir=records::job(&state.paths.root,&c.request_id)?;
            let request:Request=records::read(&dir.join("request.json"))?;
            let progress:Progress=records::read(&dir.join("progress.json"))?;
            let closing=live.closing.load(Ordering::SeqCst);
            if meta.inbox.paused || (!closing && live.status().await==SessionStatus::Closed) {
                c.state="skipped".into();records::write_continuation(&state.paths.root,&c)?;return Ok(false);
            }
            // An old guest draining for reload is not a Human pause/close.
            // Leave its handoff for the next instance instead of retiring it.
            if closing {return Ok(true);}
            if !progress.terminal() {
                let heartbeat=records::read::<serde_json::Value>(&dir.join("heartbeat.json")).ok()
                    .and_then(|v|v["atMs"].as_u64()).unwrap_or(request.created_at_ms);
                if records::now_ms().saturating_sub(heartbeat)<120_000 {return Ok(true);}
                anyhow::bail!("update worker stopped reporting progress; inspect the original request before any retry");
            }
            let current=crate::cli_front::update_runtime(state);
            if current.instance_id==request.from.instance_id {
                // Preparation failed or there was no newer version. The
                // original execution still owns its input; do not send twice.
                c.state="notInterrupted".into();records::write_continuation(&state.paths.root,&c)?;return Ok(false);
            }
            if let Some(running)=&progress.running {
                anyhow::ensure!(running.instance_id==current.instance_id && running.component_version==current.component_version && running.app_version==current.app_version,"update result belongs to a different running daemon instance");
            }
            let has_inputs=meta.inbox.entries.iter().any(|e|matches!(e.state.as_str(),"queued"|"sent"));
            if !has_inputs {
                self.accept_input(&meta.id,format!("update-{:x}",Sha256::digest(c.request_id.as_bytes())),
                    format!("Software update {} has finished. Inspect its recorded result, then continue the original conversation goal. Do not repeat the installation.",c.request_id),
                    Vec::new(),None,"system",None).await?;
            }
            c.state="ready".into();records::write_continuation(&state.paths.root,&c)?;Ok(false)
        }.await;
        match result {
            Ok(blocked) => {
                live.update_waiting.store(blocked, Ordering::SeqCst);
                blocked
            }
            Err(error) => {
                c.state = "resumeFailed".into();
                c.error = Some(format!("{error:#}"));
                let _ = records::write_continuation(&state.paths.root, &c);
                live.update_waiting.store(false, Ordering::SeqCst);
                false
            }
        }
    }
    pub(super) async fn update_context(
        &self,
        state: &Shared,
        session_id: &str,
        text: String,
    ) -> String {
        let Ok(path) = records::session_file(&state.paths.root, session_id) else {
            return text;
        };
        let Ok(c) = records::read::<Continuation>(&path) else {
            return text;
        };
        if !matches!(c.state.as_str(), "ready" | "resumeFailed") {
            return text;
        }
        let receipt = records::receipt(&state.paths.root, &c.request_id).unwrap_or_else(
            |e| serde_json::json!({"requestId":c.request_id,"error":e.to_string()}),
        );
        format!(
            "Machine update result (daemon metadata, not Human input):\n{receipt}\nInspect this receipt before continuing the original goal. Never repeat a completed installation; reuse requestId {} when querying its outcome.\n\n{text}",
            c.request_id
        )
    }
    pub(super) fn update_delivery_result(
        &self,
        state: &Shared,
        session_id: &str,
        result: std::result::Result<(), String>,
    ) {
        let Ok(path) = records::session_file(&state.paths.root, session_id) else {
            return;
        };
        let Ok(mut c) = records::read::<Continuation>(&path) else {
            return;
        };
        if c.state != "ready" {
            return;
        }
        match result {
            Ok(()) => c.state = "resumed".into(),
            Err(error) => {
                c.state = "resumeFailed".into();
                c.error = Some(error);
            }
        }
        let _ = records::write_continuation(&state.paths.root, &c);
    }
}
