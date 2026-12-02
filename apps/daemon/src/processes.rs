//! Observes processes that outlive an Agent turn. Ownership is inferred from
//! either process-group membership or descent from a verified live Agent.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use genehub_proto::BackgroundProcess;
use tokio::sync::RwLock;

/// How long to let the operating system be asked. A machine under load can be
/// slow to answer; a machine that never answers must not hold a request open.
const CENSUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The agent whose descendants are being watched, for one session.
#[derive(Debug, Clone)]
struct Agent {
    workspace_id: String,
    /// The Agent starts as a session leader, so this is also its group ID.
    pid: u32,
    /// When this pid was learned, so that it can be told apart from a later
    /// process wearing the same number.
    watched_at: std::time::Instant,
}

/// Persisted before stopping the adapter, so a daemon restart cannot mistake
/// forgotten in-memory ownership for proof that cleanup succeeded.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReceipt {
    captured_at_ms: i64,
    processes: Vec<CleanupIdentity>,
    error: Option<String>,
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CleanupIdentity {
    pid: u32,
    group: u32,
    running_for_seconds: u64,
}

impl CleanupIdentity {
    fn from_row(row: &Row) -> Self {
        Self {
            pid: row.pid,
            group: row.group,
            running_for_seconds: row.running_for_seconds,
        }
    }

    fn present_in(&self, rows: &[Row], elapsed: u64) -> bool {
        rows.iter().any(|row| {
            self.pid == row.pid
                && self.group == row.group
                && old_enough(row, self.running_for_seconds.saturating_add(elapsed))
        })
    }
}

/// How much disagreement to allow between our clock and `ps` rounding its
/// answer down to whole seconds.
const CLOCK_SLACK: u64 = 5;

async fn required_census(unavailable: &'static str) -> anyhow::Result<Vec<Row>> {
    census().await.ok_or_else(|| anyhow::anyhow!(unavailable))
}

fn old_enough(row: &Row, seconds: u64) -> bool {
    row.running_for_seconds.saturating_add(CLOCK_SLACK) >= seconds
}

/// Which session each running agent belongs to.
///
/// Live ownership comes from a fresh OS census of the watched Agent.
#[derive(Default)]
pub struct Processes {
    agents: RwLock<HashMap<String, Agent>>,
    pub(crate) projection: crate::dataplane::sync::Projection,
    pub(crate) observation: crate::process_observation::ObservedProcesses,
}

impl Processes {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Bind or detach a session's running Agent and refresh the observed process census.
    /// Each Agent is a process-group leader. Detaching never signals its group.
    pub(crate) async fn set_owner(&self, session_id: &str, owner: Option<(&str, u32)>) {
        let mut agents = self.agents.write().await;
        self.projection.confirm_observation(|| match owner {
            Some((workspace_id, pid)) => {
                tracing::debug!(session = %session_id, pid, "watching an agent for what it leaves running");
                agents.insert(session_id.to_owned(), Agent {
                    workspace_id: workspace_id.to_owned(),
                    pid,
                    watched_at: std::time::Instant::now(),
                });
                true
            }
            None => agents.remove(session_id).is_some(),
        });
    }

    pub(crate) async fn prepare_cleanup(&self, session_id: &str) -> CleanupReceipt {
        let mut receipt = CleanupReceipt {
            captured_at_ms: chrono::Utc::now().timestamp_millis(),
            processes: Vec::new(),
            error: None,
            completed: false,
        };
        let Some(agent) = self.owner(session_id).await else {
            return receipt;
        };
        let Some(rows) = census().await else {
            receipt.error = Some("process census unavailable before shutdown; descendant cleanup remains unconfirmed".into());
            return receipt;
        };
        let owned = agent.claimed(&rows, true);
        if owned.len() > 4096 {
            receipt.error =
                Some("process cleanup exceeds the 4096-process observation bound".into());
        }
        receipt.processes = owned
            .into_iter()
            .take(4096)
            .map(CleanupIdentity::from_row)
            .collect();
        receipt
    }

    pub(crate) async fn verify_cleanup(&self, receipt: &CleanupReceipt) -> anyhow::Result<()> {
        if let Some(error) = &receipt.error {
            anyhow::bail!("{error}");
        }
        if receipt.processes.is_empty() {
            return Ok(());
        }
        let rows = required_census("process cleanup could not be verified").await?;
        let elapsed = chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(receipt.captured_at_ms)
            .max(0) as u64
            / 1000;
        let remaining = receipt
            .processes
            .iter()
            .filter(|old| old.present_in(&rows, elapsed))
            .map(|old| old.pid)
            .collect::<Vec<_>>();
        if !remaining.is_empty() {
            anyhow::bail!("recorded session processes still exist; cleanup requires reconciliation: {remaining:?}");
        }
        Ok(())
    }

    /// Project one OS observation for Agent descendants and verified service roots.
    pub(crate) async fn inventory(
        &self,
        roots: &HashSet<u32>,
        workspace: Option<&str>,
    ) -> (Vec<BackgroundProcess>, HashMap<u32, Vec<BackgroundProcess>>) {
        let mut agents = self.agents.read().await.clone();
        agents.retain(|_, agent| workspace.is_none_or(|id| agent.workspace_id == id));
        if agents.is_empty() && roots.is_empty() {
            return Default::default();
        }
        let census = self
            .projection
            .query(Some("process-census.v1"), |_| async {
                anyhow::Ok(Arc::new(census().await.unwrap_or_default()))
            })
            .await
            .expect("process census query is infallible");
        let mut found = Vec::new();
        for (session_id, agent) in agents {
            for row in agent.claimed(&census, false) {
                let mut process = row.observed(session_id.clone(), row.parent);
                process.workspace_id = Some(agent.workspace_id.clone());
                found.push(process);
            }
        }
        found.sort_by(|left, right| {
            (
                Reverse(left.running_for_seconds),
                left.pid,
                &left.session_id,
            )
                .cmp(&(
                    Reverse(right.running_for_seconds),
                    right.pid,
                    &right.session_id,
                ))
        });
        (found, registered_trees(&census, roots))
    }

    /// Ends a process and its descendants after verifying session ownership.
    pub async fn stop(&self, session_id: &str, pid: u32) -> Stopped {
        let Some(agent) = self.owner(session_id).await else {
            return Stopped::NotThisSession;
        };
        let Some(census) = census().await else {
            tracing::warn!(session = %session_id, pid, "cannot end a process: the operating system did not answer");
            return Stopped::Unknown;
        };
        let claimed = agent.claimed(&census, false);
        let Some(row) = claimed.iter().find(|row| row.pid == pid) else {
            tracing::warn!(session = %session_id, pid, "refused to end a process this session does not own");
            return Stopped::NotThisSession;
        };
        tracing::info!(session = %session_id, pid, command = %row.command, "ending a process left running");
        let owned = subtree(claimed.into_iter(), pid).collect::<Vec<_>>();
        if self.terminate(&owned).await {
            Stopped::Yes
        } else {
            Stopped::Unknown
        }
    }

    /// Cancellation must distinguish an empty census from an unavailable one.
    pub(crate) async fn stop_all_checked(&self, session_id: &str) -> anyhow::Result<usize> {
        self.stop_session(session_id, true).await
    }

    async fn stop_session(&self, session_id: &str, verify: bool) -> anyhow::Result<usize> {
        let Some(agent) = self.owner(session_id).await else {
            return Ok(0);
        };
        let before = required_census("process census unavailable; cleanup is unconfirmed").await?;
        let claimed = agent.claimed(&before, false);
        // Signal each verified pid, never its whole group: a row still in the
        // Agent's group must not take the Agent down before its own abort
        // protocol runs.
        let stopped = self.terminate(&claimed).await;
        if !verify {
            return Ok(if stopped { claimed.len() } else { 0 });
        }
        let after = required_census("process cleanup could not be verified").await?;
        let remaining = agent.claimed(&after, false);
        let known_remaining = claimed
            .iter()
            .filter(|old| CleanupIdentity::from_row(old).present_in(&after, 0))
            .count();
        let remaining = remaining.len().max(known_remaining);
        anyhow::ensure!(
            remaining == 0,
            "{remaining} session processes have not stopped"
        );
        Ok(claimed.len())
    }

    /// Ends descendants outside their Agent groups using one shared census.
    pub(crate) async fn stop_detached_for(&self, session_ids: &[String]) -> usize {
        let Some(census) = census().await else {
            tracing::warn!(
                "cannot end detached session processes: the operating system did not answer"
            );
            return 0;
        };
        let agents = self.owners(session_ids).await;
        let owned: Vec<_> = agents
            .iter()
            .flat_map(|agent| {
                agent
                    .claimed(&census, false)
                    .into_iter()
                    .filter(|row| row.group != agent.pid)
            })
            .collect();
        self.terminate(&owned).await;
        owned.len()
    }

    /// Last-resort group kill for sessions abandoned by the shutdown deadline.
    pub(crate) async fn kill_watched_groups(&self, session_ids: &[String]) -> usize {
        let agents = self.owners(session_ids).await;
        let Some(census) = census().await else {
            tracing::warn!(
                "cannot verify groups for forced shutdown: the operating system did not answer"
            );
            return 0;
        };
        let mut stopped = 0;
        for agent in agents {
            // Recheck that the group still exists before aiming a SIGKILL at
            // the number. A group id outlives its leader only while members
            // remain; a reused number with no matching group is skipped.
            let present = census.iter().any(|row| row.group == agent.pid);
            if !present {
                continue;
            }
            match crate::process::kill_group(agent.pid).await {
                Ok(()) => stopped += 1,
                Err(error) => {
                    tracing::warn!(group = agent.pid, %error, "forced group kill failed");
                }
            }
        }
        if stopped > 0 {
            self.projection.invalidate();
        }
        stopped
    }

    /// Ends everything a session left running, but not the agent itself.
    pub async fn stop_all(&self, session_id: &str) -> usize {
        self.stop_session(session_id, false).await.unwrap_or_else(|error| {
            tracing::warn!(session = %session_id, %error, "cannot end what a session left running");
            0
        })
    }

    async fn owner(&self, session_id: &str) -> Option<Agent> {
        self.agents.read().await.get(session_id).cloned()
    }

    async fn owners(&self, session_ids: &[String]) -> Vec<Agent> {
        let watched = self.agents.read().await;
        session_ids
            .iter()
            .filter_map(|id| watched.get(id).cloned())
            .collect()
    }

    async fn terminate(&self, owned: &[&Row]) -> bool {
        let stopped = terminate_snapshot(owned).await;
        self.projection.invalidate();
        stopped
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    Yes,
    /// No agent by that session, or that pid is not one of its own.
    NotThisSession,
    /// The operating system could not be asked.
    Unknown,
}

/// One line of the operating system's answer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct Row {
    pid: u32,
    parent: u32,
    group: u32,
    running_for_seconds: u64,
    command: String,
}

impl Row {
    fn observed(&self, session_id: String, parent_pid: u32) -> BackgroundProcess {
        BackgroundProcess {
            workspace_id: None,
            service: None,
            session_id,
            pid: self.pid,
            parent_pid,
            command: self.command.clone(),
            running_for_seconds: self.running_for_seconds,
        }
    }
}

// Claim rows only while the recorded Agent is live. Its PID can be reused.
impl Agent {
    fn claimed<'a>(&self, rows: &'a [Row], include_root: bool) -> Vec<&'a Row> {
        claimed_by(
            rows,
            self,
            self.watched_at.elapsed().as_secs(),
            include_root,
        )
    }
}

fn claimed_by<'a>(
    census: &'a [Row],
    agent: &Agent,
    watched_for: u64,
    include_agent: bool,
) -> Vec<&'a Row> {
    let Some(leader) = census
        .iter()
        .find(|row| row.pid == agent.pid && old_enough(row, watched_for))
    else {
        return Vec::new();
    };
    let descendants = descendants(census.iter(), agent.pid);
    census
        .iter()
        .filter(|row| {
            row.pid != agent.pid && (row.group == agent.pid || descendants.contains(&row.pid))
        })
        .chain(include_agent.then_some(leader))
        .collect()
}

fn descendants<'a>(rows: impl Iterator<Item = &'a Row> + Clone, root: u32) -> HashSet<u32> {
    let mut descendants = HashSet::from([root]);
    // A parent is always older than its children, so one pass in pid order is
    // not enough — pids wrap. Repeat until nothing new is found; the census is
    // small and this settles in a couple of passes.
    loop {
        let before = descendants.len();
        for row in rows.clone() {
            if descendants.contains(&row.parent) {
                descendants.insert(row.pid);
            }
        }
        if descendants.len() == before {
            break;
        }
    }
    descendants
}

/// POSIX census uses portable ps columns and leaves command arguments last.
async fn census() -> Option<Vec<Row>> {
    if crate::guest_paths::windows_host() {
        return windows_census().await;
    }
    let mut command = crate::os_process::Command::new("ps");
    command
        .args(["-eo", "pid=,ppid=,pgid=,stat=,etime=,args="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    // Log timeout, launch, and exit failures separately.
    let output = match tokio::time::timeout(CENSUS_TIMEOUT, command.output()).await {
        Err(_) => {
            tracing::warn!(
                seconds = CENSUS_TIMEOUT.as_secs(),
                "ps did not answer in time"
            );
            return None;
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not run ps to see what is running");
            return None;
        }
        Ok(Ok(output)) => output,
    };
    if !output.status.success() {
        tracing::warn!(status = %output.status, "ps refused to say what is running");
        return None;
    }
    Some(parse_census(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_census(text: &str) -> Vec<Row> {
    text.lines().filter_map(parse_row).collect()
}

/// `ps` pads its columns, so fields are separated by runs of spaces rather
/// than by single ones.
fn take_field<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let end = rest.find(char::is_whitespace)?;
    let field = &rest[..end];
    *rest = rest[end..].trim_start();
    Some(field)
}

fn parse_row(line: &str) -> Option<Row> {
    let mut rest = line.trim_start();
    let pid = take_field(&mut rest)?.parse().ok()?;
    let parent = take_field(&mut rest)?.parse().ok()?;
    let group = take_field(&mut rest)?.parse().ok()?;
    let state = take_field(&mut rest)?;
    if state.starts_with('Z') {
        return None;
    }
    let elapsed = parse_elapsed(take_field(&mut rest)?)?;
    let command = rest.trim().to_string();
    if command.is_empty() {
        return None;
    }
    Some(Row {
        pid,
        parent,
        group,
        running_for_seconds: elapsed,
        command,
    })
}

/// `[[days-]hours:]minutes:seconds`, which is what `etime` promises and the
/// only part of `ps` output whose shape has to be known here.
fn parse_elapsed(field: &str) -> Option<u64> {
    let (days, clock) = match field.split_once('-') {
        Some((days, rest)) => (days.parse::<u64>().ok()?, rest),
        None => (0, field),
    };
    let mut fields = clock.rsplit(':').map(str::parse::<u64>);
    let seconds = fields.next()?.ok()?;
    let minutes = fields.next()?.ok()?;
    let hours = fields.next().transpose().ok()?.unwrap_or(0);
    if fields.next().is_some() {
        return None;
    }
    [(24, hours), (60, minutes), (60, seconds)]
        .into_iter()
        .try_fold(days, |total, (scale, part)| {
            total.checked_mul(scale)?.checked_add(part)
        })
}

#[cfg(test)]
#[path = "processes_tests.rs"]
mod tests;

/// OS queries run through the existing host process import on WASM too.
async fn windows_census() -> Option<Vec<Row>> {
    let script = "$ErrorActionPreference='Stop'; $now=Get-Date; @(Get-CimInstance Win32_Process | ForEach-Object { @{pid=$_.ProcessId;parent=$_.ParentProcessId;group=0;running_for_seconds=[uint64][Math]::Max(0,($now-$_.CreationDate).TotalSeconds);command=[string]$_.Name} }) | ConvertTo-Json -Compress";
    let mut command = crate::os_process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .kill_on_drop(true);
    let output = tokio::time::timeout(CENSUS_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// Only terminate members observed in an owned subtree; never kill the agent's whole group.
/// Recheck age and command before each signal so a recycled PID is not adopted.
async fn terminate_snapshot(owned: &[&Row]) -> bool {
    // There is no observed process to signal or wait for. Checked cleanup
    // callers still obtain a fresh census for newly created descendants.
    if owned.is_empty() {
        return true;
    }
    let started = std::time::Instant::now();
    let present = |snapshot: &[Row], old: &Row, for_signal: bool| {
        let expected = old
            .running_for_seconds
            .saturating_add(started.elapsed().as_secs());
        snapshot.iter().any(|row| {
            row.pid == old.pid
                && row.command == old.command
                && old_enough(row, expected)
                && (!for_signal || row.running_for_seconds <= expected.saturating_add(CLOCK_SLACK))
        })
    };
    for force in [false, true] {
        let Some(current) = census().await else {
            return false;
        };
        for row in owned.iter().rev() {
            if !present(&current, row, true) {
                continue;
            }
            let pid = row.pid.to_string();
            let (program, args): (_, &[_]) = match (crate::guest_paths::windows_host(), force) {
                (true, false) => ("taskkill.exe", &["/PID", pid.as_str()]),
                (true, true) => ("taskkill.exe", &["/PID", pid.as_str(), "/F"]),
                (false, false) => ("kill", &["-TERM", "--", pid.as_str()]),
                (false, true) => ("kill", &["-KILL", "--", pid.as_str()]),
            };
            let mut command = crate::os_process::Command::new(program);
            command.args(args.iter().copied()).kill_on_drop(true);
            if tokio::time::timeout(CENSUS_TIMEOUT, command.output())
                .await
                .is_err()
            {
                return false;
            }
        }
        if !force {
            tokio::time::sleep(crate::process::GRACE).await;
        }
    }
    census()
        .await
        .is_some_and(|current| !owned.iter().any(|row| present(&current, row, false)))
}

fn subtree<'a>(
    rows: impl Iterator<Item = &'a Row> + Clone,
    root: u32,
) -> impl Iterator<Item = &'a Row> {
    let ids = descendants(rows.clone(), root);
    rows.filter(move |row| ids.contains(&row.pid))
}

/// Diagnostic ancestry for explicitly authenticated application roots. These rows
/// confer no PID termination rights; application control remains authenticated.
fn registered_trees(current: &[Row], roots: &HashSet<u32>) -> HashMap<u32, Vec<BackgroundProcess>> {
    roots
        .iter()
        .map(|&root| {
            (
                root,
                subtree(current.iter(), root)
                    .map(|row| {
                        row.observed(String::new(), if row.pid == root { 0 } else { row.parent })
                    })
                    .collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn windows_census_rows_feed_the_same_process_projection() {
        let rows: Vec<Row> = serde_json::from_str(
            r#"[{"pid":42,"parent":7,"group":0,"running_for_seconds":12,"command":"agent.exe"}]"#,
        )
        .unwrap();
        let process = rows[0].observed("session".into(), rows[0].parent);
        assert_eq!(
            (process.pid, process.parent_pid, process.running_for_seconds),
            (42, 7, 12)
        );
        assert_eq!(process.command, "agent.exe");
        assert_eq!(rows[0].group, 0);
    }

    #[test]
    fn elapsed_fields_overflow_as_an_unreadable_row() {
        assert!(parse_elapsed("18446744073709551615-01:02:03").is_none());
        assert!(parse_elapsed("18446744073709551615:02:03").is_none());
        assert!(parse_elapsed("01:02:03:04").is_none());
    }

    #[test]
    fn cleanup_receipts_distinguish_reused_pids_and_keep_elapsed_time() {
        let row = Row {
            pid: 42,
            parent: 1,
            group: 9,
            running_for_seconds: 60,
            command: "agent".into(),
        };
        let receipt = CleanupIdentity::from_row(&row);
        assert!(receipt.present_in(std::slice::from_ref(&row), CLOCK_SLACK));
        assert!(!receipt.present_in(std::slice::from_ref(&row), CLOCK_SLACK + 1));
        assert!(!receipt.present_in(
            &[Row {
                group: 42,
                ..row.clone()
            }],
            0
        ));
        assert!(!receipt.present_in(
            &[Row {
                running_for_seconds: 1,
                ..row
            }],
            0
        ));
    }

    #[tokio::test]
    async fn attaching_and_detaching_an_owner_wakes_process_observers() {
        let processes = Processes::new();
        let mut changes = processes.projection.subscribe();

        processes
            .set_owner("s_test", Some(("w_test", std::process::id())))
            .await;
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        processes.set_owner("s_test", None).await;
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        processes.set_owner("s_test", None).await;
        assert!(!changes.has_changed().unwrap());
    }
}
