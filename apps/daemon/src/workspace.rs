//! Registered project roots. Every file and git call is scoped to one.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use genehub_proto::{
    AgentSpaceHealth, AgentSpaceOperation, CatalogWorkspaceRow, DirectoryEntry, DirectoryListing,
    FileNode, PreviewEntryInfo, WorkspaceFolderInfo, WorkspaceInfo,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, RwLock};

use crate::blocking::WorkBudget;
use crate::config::{
    AgentSpaceEntry, AgentSpaceReceipt, Config, WorkspaceEntry, WorkspaceFolderEntry,
};
use crate::dataplane::object_versions::object_version;
use crate::dataplane::sync::{ReconcileSnapshot, Snapshot};
use crate::session::WorkspaceHomes;
use crate::space_descriptor::DiscoveryCache;
use crate::space_descriptor::Found;
use crate::space_descriptor::{DescriptorCache, DISCOVERY_CADENCE};
use std::time::Instant;

const MAX_DIRECTORY_ENTRIES: usize = 2000;
const MAX_WORKSPACE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_WORKSPACE_FOLDERS: usize = 32;

const AGENT_SPACE_RECEIPT_LIMIT: usize = 128;

pub(crate) struct AgentSpaceAction {
    id: String,
    digest: String,
}

impl AgentSpaceAction {
    pub(crate) fn new(
        id: String,
        expected_revision: u64,
        operation: &AgentSpaceOperation,
        plan_digest: Option<&str>,
    ) -> Result<Self> {
        anyhow::ensure!(
            !id.trim().is_empty() && id.len() <= 200,
            "invalid AgentSpace action id"
        );
        let request = serde_json::to_vec(&(expected_revision, operation, plan_digest))?;
        Ok(Self {
            id,
            digest: format!("{:x}", Sha256::digest(request)),
        })
    }

    fn receipt(&self, config: &Config, workspace_id: &str) -> Result<Option<WorkspaceInfo>> {
        match config.agent_space_receipt(workspace_id, &self.id) {
            Some(record) if record.request_digest != self.digest => Err(AgentSpaceConflict(
                "AgentSpace action id is bound to a different request".into(),
            )
            .into()),
            Some(record) => Ok(Some(record.workspace.clone())),
            None => Ok(None),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AgentSpaceConflict(pub String);

/// The only workspace metadata that may leave this machine for the Hub.
/// Absolute roots and repository details intentionally have no field here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogWorkspace {
    pub local_workspace_id: String,
    pub reported_name: String,
    pub is_git_repo: bool,
}

pub struct WorkspaceCatalog {
    pub generation: String,
    pub revision: u64,
    rows: Snapshot,
}

impl WorkspaceCatalog {
    pub(crate) fn new(
        generation: String,
        revision: u64,
        workspaces: impl IntoIterator<Item = CatalogWorkspace>,
    ) -> Result<Self> {
        let rows = workspaces
            .into_iter()
            .map(|row| Ok((row.local_workspace_id.clone(), serde_json::to_value(row)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            generation,
            revision,
            rows: Snapshot::from_objects(rows),
        })
    }

    pub(crate) fn legacy_upload(&self, replaces_generation: Option<&str>) -> serde_json::Value {
        let mut body = serde_json::json!({
            "generation": self.generation, "revision": self.revision,
            "workspaces": self.rows.values().collect::<Vec<_>>(),
        });
        if let Some(generation) = replaces_generation {
            body["replacesGeneration"] = generation.into();
        }
        body
    }

    pub(crate) fn batch(
        &self,
        previous: Option<&Self>,
        replaces_generation: Option<&str>,
    ) -> genehub_proto::SyncBatch {
        let previous = previous.filter(|previous| previous.generation == self.generation);
        genehub_proto::SyncBatch {
            version: serde_json::json!([self.generation, self.revision]).to_string(),
            base_version: previous
                .map(|old| serde_json::json!([old.generation, old.revision]).to_string())
                .or_else(|| {
                    replaces_generation.map(|old| serde_json::json!([old, null]).to_string())
                }),
            reset: previous.is_none(),
            complete: true,
            ops: self
                .rows
                .changes_from(previous.map(|previous| &previous.rows)),
        }
    }
}

pub(crate) type CatalogVersion = (String, u64);
const SUMMARY_SCOPE: &str = "directory.workspaces";

pub struct Workspaces {
    config_path: PathBuf,
    /// The committed project records and their root handles share this owner.
    config: Arc<RwLock<Config>>,
    /// Sessions live inside their workspace, so the session store cannot find
    /// anything until it is told where each workspace is. Registration happens
    /// wherever an entry does, so the two can never disagree.
    homes: WorkspaceHomes,
    /// One discovery owner for the cadence, filesystem observations and confirmed tree.
    discovery: tokio::sync::Mutex<Discovered>,
    /// Derived descriptor fields for the registered projects.
    descriptors: std::sync::Mutex<DescriptorCache>,
    rows: Mutex<HashMap<String, Arc<WorkspaceRow>>>,
    /// The termination markers of registered roots, as the discovery owner
    /// last read them, for listing. Gates read the markers themselves.
    terminations: Arc<std::sync::Mutex<Arc<HashMap<PathBuf, i64>>>>,
    pub(crate) projection: crate::dataplane::sync::Projection,
    pub(crate) views: crate::dataplane::workspace_views::WorkspaceViews,
}

struct WorkspaceRow {
    roots: (PathBuf, PathBuf),
    info: WorkspaceInfo,
    encoded: Snapshot,
}

struct WorkspaceSummary {
    rows: Vec<Arc<WorkspaceRow>>,
    directory: OnceCell<Arc<Snapshot>>,
}

impl PartialEq for WorkspaceSummary {
    fn eq(&self, other: &Self) -> bool {
        self.rows
            .iter()
            .map(|r| &r.info)
            .eq(other.rows.iter().map(|r| &r.info))
    }
}

#[derive(Default)]
struct Discovered {
    scanned_at: Option<tokio::time::Instant>,
    cache: DiscoveryCache,
    last: Option<(Vec<Found>, Vec<String>)>,
    retired_at: Option<Instant>,
}

/// A scan looks at two directory levels, so asking more than this often only
/// repeats the answer.
const SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// What one scan changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// Projects opened because a descriptor was found for them.
    pub opened: usize,
    /// Parent links registered.
    pub linked: usize,
    /// Projects whose termination appeared on disk since the last pass, as
    /// another channel terminating them does, with the members it covers.
    pub terminated: Vec<String>,
}

/// Empty path asks for machine roots. Elsewhere `None` still means home.
pub fn list_directory(requested: Option<&Path>) -> Result<DirectoryListing> {
    if requested.is_some_and(|path| path.as_os_str().is_empty()) {
        return list_machine_roots();
    }

    let path = requested
        .map(crate::guest_paths::guest_path)
        .or_else(crate::config::home_dir)
        .ok_or_else(|| anyhow!("no home directory"))?
        .canonicalize()
        .context("no such directory")?;
    require_directory(&path)?;

    let mut directories = Vec::new();
    let mut workspace_files = Vec::new();
    for entry in std::fs::read_dir(&path)
        .with_context(|| format!("could not read {}", path.display()))?
        .take(MAX_DIRECTORY_ENTRIES)
        .flatten()
    {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let destination = if kind.is_dir() {
            &mut directories
        } else if kind.is_file() && (is_workspace_file(&path) || is_space_descriptor_file(&path)) {
            &mut workspace_files
        } else {
            continue;
        };
        destination.push(DirectoryEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: path.display().to_string(),
        });
    }
    for group in [&mut directories, &mut workspace_files] {
        group.sort_by_key(|entry| entry.name.to_lowercase());
    }

    Ok(DirectoryListing {
        path: path.display().to_string(),
        parent: listing_parent(&path),
        directories,
        workspace_files,
        roots: false,
    })
}

/// Creates `parent/name` on the daemon machine.
pub fn mkdir_directory(parent: &Path, name: &str) -> Result<()> {
    let name = validate_new_entry_name(name)?;
    anyhow::ensure!(
        !parent.as_os_str().is_empty(),
        "cannot create a folder at the machine roots"
    );
    let parent = crate::guest_paths::guest_path(parent)
        .canonicalize()
        .with_context(|| format!("no such directory: {}", parent.display()))?;
    require_directory(&parent)?;
    let path = parent.join(name);
    anyhow::ensure!(!path.exists(), "{} already exists", path.display());
    std::fs::create_dir(&path).with_context(|| format!("could not create {}", path.display()))
}

fn require_directory(path: &Path) -> Result<()> {
    anyhow::ensure!(path.is_dir(), "{} is not a directory", path.display());
    Ok(())
}

fn listing_parent(path: &Path) -> Option<String> {
    // Windows volume roots ascend directly to the drive list.
    let windows = crate::guest_paths::windows_host();
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty() && !(windows && *parent == Path::new("/")))
        .map(|parent| parent.display().to_string())
        .or_else(|| windows.then(String::new))
}

fn list_machine_roots() -> Result<DirectoryListing> {
    let mut directories = machine_root_entries();
    directories.sort_by_key(|entry| entry.name.to_lowercase());
    Ok(DirectoryListing {
        path: String::new(),
        parent: None,
        directories,
        workspace_files: Vec::new(),
        roots: true,
    })
}

fn machine_root_entries() -> Vec<DirectoryEntry> {
    #[cfg(windows)]
    {
        (b'A'..=b'Z')
            .filter_map(|letter| {
                let name = format!("{}:", letter as char);
                let path = format!("{name}\\");
                Path::new(&path)
                    .is_dir()
                    .then_some(DirectoryEntry { name, path })
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        // The component build reaches a Windows host's volumes through their
        // `/c`, `/d`, … preopens; there is no `/` to list there. Everywhere
        // else the filesystem root is the one root.
        let volumes = crate::guest_paths::windows_volumes();
        if !volumes.is_empty() {
            return volumes
                .iter()
                .map(|volume| DirectoryEntry {
                    name: format!("{}:", volume.letter),
                    path: volume.guest.clone(),
                })
                .collect();
        }
        vec![DirectoryEntry {
            name: "/".into(),
            path: "/".into(),
        }]
    }
}

fn validate_new_entry_name(name: &str) -> Result<&str> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "folder name is required");
    anyhow::ensure!(name.len() <= 255, "folder name is too long");
    anyhow::ensure!(!matches!(name, "." | ".."), "invalid folder name");
    anyhow::ensure!(
        !name.contains(['/', '\\', '\0']),
        "folder name cannot contain path separators"
    );
    if crate::guest_paths::windows_host() {
        const RESERVED: &[&str] = &[
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        let stem = name.split('.').next().unwrap_or(name);
        anyhow::ensure!(
            !RESERVED.iter().any(|item| stem.eq_ignore_ascii_case(item)),
            "folder name is reserved on Windows"
        );
        anyhow::ensure!(
            !name.contains(['<', '>', ':', '"', '|', '?', '*']),
            "folder name contains an invalid character"
        );
    }
    Ok(name)
}

#[derive(Debug, Clone)]
pub struct ResolvedWorkspacePath {
    pub root: PathBuf,
    pub absolute: PathBuf,
    pub relative: PathBuf,
    pub root_handle: String,
}

#[derive(Deserialize)]
struct CodeWorkspace {
    folders: Vec<CodeWorkspaceFolder>,
}

#[derive(Deserialize)]
struct CodeWorkspaceFolder {
    name: Option<String>,
    path: Option<String>,
    uri: Option<String>,
}

impl Workspaces {
    pub fn new(config: Arc<RwLock<Config>>, config_path: PathBuf, homes: WorkspaceHomes) -> Self {
        Self::new_with_projection(config, config_path, homes, Default::default())
    }

    pub(crate) fn new_with_projection(
        config: Arc<RwLock<Config>>,
        config_path: PathBuf,
        homes: WorkspaceHomes,
        projection: crate::dataplane::sync::Projection,
    ) -> Self {
        let terminations = projection.source_entry("workspace.terminations", Default::default);
        Workspaces {
            config_path,
            config,
            homes,
            descriptors: Default::default(),
            rows: Default::default(),
            terminations,
            discovery: Default::default(),
            projection,
            views: Default::default(),
        }
    }

    /// Discovers direct children under the Space layout and registers their parent links.
    /// Tombstones and existing registrations take precedence; `force` bypasses throttling.
    pub async fn scan_spaces(&self, spaces_root: &Path, force: bool) -> ScanReport {
        let Ok(mut discovered) = self.discovery.try_lock() else {
            return ScanReport::default();
        };
        if !force
            && discovered
                .scanned_at
                .is_some_and(|last| last.elapsed() < SCAN_EVERY)
        {
            return ScanReport::default();
        }
        let started = Instant::now();
        let discovery = crate::space_descriptor::discover_cached(
            spaces_root,
            &mut discovered.cache,
            &self.descriptors,
            force,
        )
        .await;
        let unchanged = !force
            && discovered.last.as_ref().is_some_and(|(roots, problems)| {
                *roots == discovery.roots && *problems == discovery.problems
            });
        let mut report = ScanReport::default();
        let mut budget = WorkBudget::new();
        let mut clean = true;
        if !unchanged {
            for problem in &discovery.problems {
                tracing::warn!(%problem, "a Space descriptor cannot be used");
            }
            clean = self
                .register_forest(&discovery.roots, None, &mut report)
                .await;
        }
        // A registered Space under the root can vanish without changing what
        // discovery finds, so retiring also runs on the cold cadence.
        if !unchanged
            || discovered
                .retired_at
                .is_none_or(|at| at.elapsed() >= DISCOVERY_CADENCE.cold)
        {
            discovered.retired_at = Some(Instant::now());
            if let Err(error) = self.retire_missing_scanned_children(spaces_root).await {
                clean = false;
                tracing::warn!(%error, "retiring missing scanned child Spaces failed");
            }
        }
        if !unchanged {
            // A tree whose registration failed somewhere is registered again
            // on the next pass rather than remembered as done.
            discovered.last = clean.then_some((discovery.roots, discovery.problems));
        }
        let config = self.config.read().await;
        let marker_revision = self.projection.revision();
        let projects: Vec<_> = config
            .registered_workspaces()
            .map(|entry| {
                (
                    entry.id.clone(),
                    entry.root.clone(),
                    Self::entry_descriptor_dir(entry).to_owned(),
                )
            })
            .collect();
        drop(config);
        let mut directories = discovery.observed_descriptors;
        let mut terminations = HashMap::new();
        let now = Instant::now();
        for (_, root, dir) in &projects {
            budget.checkpoint().await;
            if directories.insert(dir.clone()) {
                let mut cache = self.descriptors.lock().expect("never poisoned");
                crate::space_descriptor::observe_descriptor(
                    &mut cache, dir, now, force, false, None,
                );
            }
            if let Some(at) = read_termination(root) {
                terminations.insert(root.clone(), at);
            }
        }
        self.descriptors
            .lock()
            .expect("never poisoned")
            .retain(|dir, _| directories.contains(dir));
        let fresh = self.confirm_termination_scan(marker_revision, terminations);
        if !fresh.is_empty() {
            let config = self.config.read().await;
            report.terminated = projects
                .into_iter()
                .map(|(id, _, _)| id)
                .filter(|id| lineage(&config, id).any(|entry| fresh.contains(&entry.root)))
                .collect();
        }
        discovered.scanned_at = Some(tokio::time::Instant::now());
        if started.elapsed().as_secs() >= 1 {
            tracing::warn!(
                event = "workspace_discovery_slow",
                elapsed_ms = started.elapsed().as_millis() as u64,
                opened = report.opened,
                linked = report.linked,
                "Space discovery exceeded one second"
            );
        }
        report
    }

    fn confirm_termination_scan(
        &self,
        revision: u64,
        observed: HashMap<PathBuf, i64>,
    ) -> HashSet<PathBuf> {
        let mut known = self.terminations.lock().expect("never poisoned");
        self.projection
            .commit_at(revision, || {
                if **known == observed {
                    return Ok::<_, std::convert::Infallible>((HashSet::new(), false));
                }
                let fresh = observed
                    .keys()
                    .filter(|root| !known.contains_key(*root))
                    .cloned()
                    .collect();
                *known = Arc::new(observed);
                Ok((fresh, true))
            })
            .expect("updating observed termination markers is infallible")
            .unwrap_or_default()
    }

    /// Retires registered children whose directories have disappeared.
    async fn retire_missing_scanned_children(&self, spaces_root: &Path) -> Result<usize> {
        let Ok(canonical_root) = crate::guest_paths::guest_path(spaces_root).canonicalize() else {
            return Ok(0);
        };
        let config = self.config.read().await;
        let candidates: Vec<_> = config
            .registered_workspaces()
            .filter(|entry| entry.root.starts_with(&canonical_root))
            .map(|entry| (entry.id.clone(), entry.root.clone()))
            .collect();
        drop(config);
        let mut budget = WorkBudget::new();
        let mut missing = Vec::new();
        for candidate in candidates {
            budget.checkpoint().await;
            if !candidate.1.exists() {
                missing.push(candidate);
            }
        }
        let mut config = self.config.write().await;
        let stale: Vec<String> = missing
            .into_iter()
            .filter_map(|(id, root)| {
                workspace_entry(&config, &id)
                    .is_some_and(|entry| !entry.removed && entry.root == root && !root.exists())
                    .then_some(id)
            })
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        self.commit_removal(&mut config, &stale, true)?;
        Ok(stale.len())
    }

    /// Prepare the discovered forest without blocking reads of the confirmed registry.
    async fn register_forest(
        &self,
        projects: &[Found],
        parent: Option<&str>,
        report: &mut ScanReport,
    ) -> bool {
        let restore_removed = parent.is_some();
        let observed = self.config.read().await.clone();
        let mut next = observed.clone();
        let mut changed = HashSet::new();
        let mut linked = 0;
        let mut clean = true;
        let mut budget = WorkBudget::new();
        let mut pending: Vec<_> = projects
            .iter()
            .rev()
            .map(|node| (node, parent.map(str::to_owned)))
            .collect();
        if let Some(parent) = parent {
            if registered_entry(&next, parent).is_err() {
                return false;
            }
            linked += usize::from(register_parent(&mut next, parent, None));
        }
        while let Some((found, parent)) = pending.pop() {
            budget.checkpoint().await;
            let Ok(source) = crate::guest_paths::guest_path(&found.dir).canonicalize() else {
                clean = false;
                continue;
            };
            let existing = existing_project(&next.workspaces, &source);
            if !restore_removed && existing.is_some_and(|entry| entry.removed) {
                continue;
            }
            let name = found.descriptor.name.clone();
            let (candidate, name) = if restore_removed && source != found.dir {
                match self.open_candidate(&source, name).await {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        tracing::warn!(%error, "opening a scanned Space failed");
                        clean = false;
                        continue;
                    }
                }
            } else {
                let known = existing.filter(|_| !restore_removed);
                (
                    directory_workspace(source, name.clone(), &found.descriptor.folders, known)
                        .await,
                    name,
                )
            };
            let Some((entry, updated)) =
                stage_candidate(&mut next, candidate, name, restore_removed)
            else {
                continue;
            };
            let id = entry.id;
            if updated {
                changed.insert(id.clone());
            }
            if parent.is_some() || !found.children.is_empty() {
                linked += usize::from(register_parent(&mut next, &id, parent));
            }
            pending.extend(
                found
                    .children
                    .iter()
                    .rev()
                    .map(|child| (child, Some(id.clone()))),
            );
        }
        let mut config = self.config.write().await;
        if config.workspaces != observed.workspaces
            || config.workspace_roots != observed.workspace_roots
            || config.agent_spaces != observed.agent_spaces
            || config.workspace_catalog_revision != observed.workspace_catalog_revision
        {
            tracing::debug!("workspace registry changed while discovering Spaces");
            return false;
        }
        if changed.is_empty() && linked == 0 {
            return clean;
        }
        // Keep any unrelated settings that changed while the filesystem was read.
        let committed = Config {
            workspaces: next.workspaces,
            workspace_roots: next.workspace_roots,
            agent_spaces: next.agent_spaces,
            ..config.clone()
        };
        if let Err(error) = self.confirm_changes(&mut config, committed, None, false) {
            tracing::warn!(%error, "registering scanned Spaces failed");
            return false;
        }
        report.opened = changed.len();
        report.linked = linked;
        clean
    }

    /// Whether the user removed the project that lives at `dir`. A removal is a
    /// decision, so anything that would put a project there again must ask first.
    pub async fn was_removed(&self, dir: &Path) -> bool {
        let Ok(source) = crate::guest_paths::guest_path(dir).canonicalize() else {
            return false;
        };
        let config = self.config.read().await;
        existing_project(&config.workspaces, &source).is_some_and(|entry| entry.removed)
    }

    pub(crate) fn create_cwd(
        &self,
        entry: &WorkspaceEntry,
        requested: Option<&str>,
    ) -> Result<PathBuf> {
        let explicit = requested
            .map(|cwd| {
                let candidate = Path::new(cwd);
                entry
                    .folders
                    .iter()
                    .map(|folder| &folder.root)
                    .chain(std::iter::once(&entry.root))
                    .find_map(|root| crate::session::store::ensure_within(root, candidate).ok())
                    .ok_or_else(|| anyhow!("cwd {cwd} escapes the workspace"))
            })
            .transpose()?;
        self.execution_cwd(entry, explicit.as_deref())
    }

    pub(crate) fn execution_cwd(
        &self,
        entry: &WorkspaceEntry,
        requested: Option<&Path>,
    ) -> Result<PathBuf> {
        let cwd = match requested {
            Some(cwd) => cwd.to_path_buf(),
            None => crate::space_descriptor::configured_agent_cwd(&entry.root)
                .map_err(|error| anyhow!("invalid session working directory: {error}"))?
                .unwrap_or_else(|| entry.root.clone()),
        };
        let resolved = cwd.canonicalize().with_context(|| {
            format!(
                "session working directory is unavailable: {}",
                cwd.display()
            )
        })?;
        let inside_workspace = std::iter::once(&entry.root)
            .chain(entry.folders.iter().map(|folder| &folder.root))
            .filter_map(|root| root.canonicalize().ok())
            .any(|root| resolved.starts_with(root));
        anyhow::ensure!(
            resolved.is_dir() && inside_workspace,
            "session working directory must be a directory inside the workspace: {}",
            cwd.display()
        );
        Ok(cwd)
    }

    pub async fn load(&self) {
        let mut config = self.config.write().await;
        // Startup has already normalized and durably confirmed the registered IDs.
        for entry in &config.workspaces {
            debug_assert!(!entry.folders.is_empty());
            debug_assert!(entry.folders.iter().all(|folder| {
                config.workspace_roots.iter().any(|mapping| {
                    mapping.handle == folder.root_handle && mapping.root == folder.root
                })
            }));
        }
        self.homes
            .update_registration(config.registered_workspaces().map(session_home), []);
        self.collapse_same_directory_projects(&mut config);
    }

    /// Creates the initial project for a new installation.
    pub async fn ensure_default(&self, root: &Path) -> Result<WorkspaceInfo> {
        if let Some(existing) = self.config.read().await.workspaces.first() {
            // A user who deliberately removed their last project should come
            // back to an empty registry, not find a new default folder created
            // behind their back. The retained entry is enough to distinguish
            // that from a machine which has never opened anything.
            return Ok(describe(existing));
        }
        std::fs::create_dir_all(root)
            .with_context(|| format!("creating the default workspace at {}", root.display()))?;
        self.open(root, None).await
    }

    async fn observe_summary(
        &self,
        mode: ReconcileSnapshot,
    ) -> Result<Option<Arc<WorkspaceSummary>>> {
        self.projection
            .reconcile_snapshot(SUMMARY_SCOPE, mode, None::<&()>, None, |_| async {
                let config = self.config.read().await;
                let terminations = self.termination_markers();
                let mut rows: Vec<_> = config
                    .registered_workspaces()
                    .map(|entry| self.observe_workspace(entry, &config, &terminations))
                    .collect();
                drop(config);
                rows.sort_by(|a, b| a.info.name.cmp(&b.info.name));
                Ok(WorkspaceSummary {
                    rows,
                    directory: OnceCell::new(),
                })
            })
            .await
    }

    pub(crate) async fn summary_objects(&self) -> Result<Arc<Snapshot>> {
        let summary = self
            .observe_summary(ReconcileSnapshot::Cached)
            .await?
            .expect("cached workspace observation loads missing workspaces");
        summary
            .directory
            .get_or_try_init(|| async {
                let mut snapshot = Snapshot::default();
                for row in &summary.rows {
                    snapshot.include(&row.encoded);
                }
                Ok(Arc::new(snapshot))
            })
            .await
            .cloned()
    }

    pub(crate) async fn confirmed_list(&self) -> Result<Vec<WorkspaceInfo>> {
        let summary = self
            .observe_summary(ReconcileSnapshot::Refresh)
            .await?
            .expect("explicit workspace observation always reads");
        Ok(summary.rows.iter().map(|row| row.info.clone()).collect())
    }

    /// Publish externally observed descriptors, markers, and preview entries
    /// only when the presentation derived from them changed.
    pub(crate) async fn reconcile_visible_summary(&self) -> Result<()> {
        self.observe_summary(ReconcileSnapshot::Background)
            .await
            .map(drop)
    }

    /// The timer only needs identity and whether the project may run.
    pub(crate) async fn hook_roster(&self) -> Vec<(String, PathBuf)> {
        let config = self.config.read().await;
        let terminations = self.termination_markers();
        config
            .registered_workspaces()
            .filter(|entry| observed_termination(&config, &entry.id, &terminations).is_none())
            .map(|entry| (entry.id.clone(), entry.root.clone()))
            .collect()
    }

    fn entry_descriptor_dir(entry: &WorkspaceEntry) -> &Path {
        entry
            .workspace_file
            .as_deref()
            .filter(|file| is_space_descriptor_file(file))
            .and_then(Path::parent)
            .unwrap_or(&entry.root)
    }

    pub(crate) async fn catalog_after(
        &self,
        known: Option<(&str, u64)>,
    ) -> Result<Option<WorkspaceCatalog>> {
        let config = self.config.read().await;
        let generation = &config.workspace_catalog_generation;
        let revision = config.workspace_catalog_revision;
        if known == Some((generation.as_str(), revision)) {
            return Ok(None);
        }
        let workspaces = config
            .registered_workspaces()
            .map(|workspace| CatalogWorkspace {
                local_workspace_id: workspace.id.clone(),
                reported_name: safe_catalog_name(&workspace.name, &workspace.id),
                is_git_repo: workspace.is_git_repo,
            });
        WorkspaceCatalog::new(generation.clone(), revision, workspaces).map(Some)
    }

    pub async fn get(&self, id: &str) -> Result<WorkspaceEntry> {
        let config = self.config.read().await;
        hydrate_entry(
            registered_entry(&config, id)?.clone(),
            &config.workspace_roots,
        )
    }

    /// Returns the current registration or a revision-zero placeholder.
    pub(crate) async fn agent_space(&self, workspace_id: &str) -> AgentSpaceEntry {
        existing_or_unregistered(&*self.config.read().await, workspace_id)
    }

    /// The project this Space belongs to, which is the topmost ancestor in the
    /// ownership tree. An unregistered or detached Space is its own project.
    pub async fn project_root(&self, workspace_id: &str) -> Result<String> {
        let config = self.config.read().await;
        Ok(crate::agent_space::project_root(
            &config.agent_spaces,
            workspace_id,
        ))
    }

    /// Applies one operation to an already-open AgentSpace under a
    /// compare-and-set on the registration revision.
    pub(crate) async fn configure_agent_space(
        &self,
        workspace_id: &str,
        expected_revision: u64,
        operation: &AgentSpaceOperation,
        action: Option<AgentSpaceAction>,
        guard: impl std::future::Future<Output = Result<()>>,
    ) -> Result<WorkspaceInfo> {
        let receipt = |config: &Config| {
            action
                .as_ref()
                .map_or(Ok(None), |action| action.receipt(config, workspace_id))
        };
        if action.is_some() {
            if let Some(receipt) = receipt(&*self.config.read().await)? {
                return Ok(receipt);
            }
        }
        let guarded = guard.await;
        let mut config = self.config.write().await;
        if let Some(receipt) = receipt(&config)? {
            return Ok(receipt);
        }
        guarded?;
        let entry = registered_entry(&config, workspace_id)?;
        let current = existing_or_unregistered(&config, workspace_id);
        anyhow::ensure!(
            current.revision == expected_revision,
            "AgentSpace {workspace_id} is at revision {}, not {expected_revision}",
            current.revision
        );
        let mut proposed = crate::agent_space::apply(&current, operation)?;
        proposed.revision = current.revision.saturating_add(1);
        crate::agent_space::check_tree(&config.agent_spaces, &proposed)?;

        let mut next = config.clone();
        record_agent_space(&mut next, proposed);
        let workspace = self.describe_with_space(entry, &next);
        if let Some(action) = action {
            let receipts = &mut next.agent_space_receipts;
            receipts.push_back(AgentSpaceReceipt {
                id: action.id,
                request_digest: action.digest,
                workspace: workspace.clone(),
            });
            receipts.drain(..receipts.len().saturating_sub(AGENT_SPACE_RECEIPT_LIMIT));
        }
        self.confirm_changes(&mut config, next, None, false)?;
        Ok(workspace)
    }

    fn describe_with_space(&self, entry: &WorkspaceEntry, config: &Config) -> WorkspaceInfo {
        self.observe_workspace(entry, config, &self.termination_markers())
            .info
            .clone()
    }

    fn termination_markers(&self) -> Arc<HashMap<PathBuf, i64>> {
        self.terminations.lock().expect("never poisoned").clone()
    }

    fn observe_workspace(
        &self,
        entry: &WorkspaceEntry,
        config: &Config,
        terminations: &HashMap<PathBuf, i64>,
    ) -> Arc<WorkspaceRow> {
        let roots = (entry.root.clone(), project_directory(entry).to_path_buf());
        let mut info = describe(entry);
        info.builtin = self
            .config_path
            .parent()
            .filter(|root| root.join("spaces").join("admin") == entry.root)
            .map(|_| true);
        let (space, mut reasons) = agent_space_facts(config, &entry.id);
        let descriptors = self.descriptors.lock().expect("never poisoned");
        let parsed = descriptors
            .get(Self::entry_descriptor_dir(entry))
            .map(|o| &o.parsed);
        info.agent_space = space.map(|space| {
            if let Some(Err(reason)) = parsed {
                reasons.push(reason.clone());
            }
            let status = if reasons.is_empty() {
                "healthy"
            } else {
                "unhealthy"
            }
            .into();
            genehub_proto::AgentSpaceInfo {
                health: Some(AgentSpaceHealth { status, reasons }),
                ..crate::agent_space::describe(space)
            }
        });
        if let Some(Ok(Some(d))) =
            parsed.filter(|d| matches!(d, Ok(Some(d)) if !d.members.is_empty()))
        {
            let s = info
                .agent_space
                .get_or_insert_with(|| crate::agent_space::describe(&unregistered_space(&info.id)));
            s.members = Some(d.members.clone());
        }
        drop(descriptors);
        info.terminated_at_ms = observed_termination(config, &entry.id, terminations);
        let mut rows = self.rows.lock().expect("never poisoned");
        info.preview_entries = read_preview_entries(entry).unwrap_or_else(|_| {
            rows.get(&entry.id)
                .filter(|r| r.roots == roots)
                .and_then(|r| r.info.preview_entries.clone())
        });
        if let Some(row) = rows
            .get(&entry.id)
            .filter(|row| row.roots == roots && row.info == info)
        {
            return row.clone();
        }
        let encoded = encode_workspace_row(&info).expect("workspace row");
        let row = Arc::new(WorkspaceRow {
            roots,
            info,
            encoded,
        });
        rows.insert(entry.id.clone(), row.clone());
        row
    }

    /// Returns direct dispatch targets of an enabled executor component.
    pub async fn schedulable_children(
        &self,
        executor_workspace_id: &str,
    ) -> Result<Vec<WorkspaceInfo>> {
        let config = self.config.read().await;
        let executor = config
            .agent_spaces
            .iter()
            .find(|space| space.workspace_id == executor_workspace_id)
            .ok_or_else(|| anyhow!("no such AgentSpace: {executor_workspace_id}"))?;
        if !crate::agent_space::has_enabled_component(
            executor,
            crate::agent_space::COMPONENT_EXECUTOR,
        ) {
            anyhow::bail!("this AgentSpace does not mount an enabled executor component");
        }
        let terminations = self.termination_markers();
        Ok(
            crate::agent_space::schedulable_children(&config.agent_spaces, executor_workspace_id)
                .into_iter()
                .filter_map(|space| {
                    registered_entry(&config, &space.workspace_id)
                        .ok()
                        .map(|entry| {
                            self.observe_workspace(entry, &config, &terminations)
                                .info
                                .clone()
                        })
                })
                .collect(),
        )
    }

    /// Resolves `<rootHandle>/<recursive relative path>` inside one project.
    /// The handle is device-wide; project membership is checked before the
    /// mapped filesystem path is opened.
    pub async fn resolve(
        &self,
        workspace_id: &str,
        relative: &str,
    ) -> Result<ResolvedWorkspacePath> {
        let entry = self.get(workspace_id).await?;
        resolve_entry(&entry, relative).map(|(path, _)| path)
    }

    pub async fn tree(
        &self,
        workspace_id: &str,
        path: Option<&str>,
        depth: u32,
    ) -> Result<FileNode> {
        let entry = self.get(workspace_id).await?;
        let tree = |folder: &WorkspaceFolderEntry, path: &Path, depth| {
            crate::files::tree_with_prefix(
                &folder.root,
                path,
                depth,
                &folder.root_handle,
                Some(&folder.name),
            )
        };
        if let Some(requested) = path {
            let (resolved, folder) = resolve_entry(&entry, requested)?;
            return tree(folder, &resolved.absolute, depth);
        }
        if entry.workspace_file.is_none() {
            let folder = entry
                .folders
                .first()
                .ok_or_else(|| anyhow!("workspace has no folders"))?;
            return tree(folder, &folder.root, depth);
        }
        let children = depth
            .checked_sub(1)
            .map(|depth| {
                entry
                    .folders
                    .iter()
                    .map(|folder| tree(folder, &folder.root, depth))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        Ok(FileNode {
            name: entry.name,
            path: String::new(),
            is_dir: true,
            size: None,
            children,
        })
    }

    /// Opens `root` (a directory, `.code-workspace`, or `agent-space.genet.json`)
    /// and, when it is a Space with child Spaces under `<dir>/spaces/*`, opens
    /// and links those child Spaces too so its Squad is immediately complete.
    pub async fn open_with_children(&self, root: &Path) -> Result<WorkspaceInfo> {
        self.open_project(root, None, true).await
    }

    /// Registers a root, reusing its persisted identity if already known.
    pub async fn open(&self, root: &Path, name: Option<String>) -> Result<WorkspaceInfo> {
        self.open_project(root, name, false).await
    }

    async fn open_project(
        &self,
        root: &Path,
        name: Option<String>,
        with_children: bool,
    ) -> Result<WorkspaceInfo> {
        let (candidate, name) = self.open_candidate(root, name).await?;
        let entry = {
            let mut config = self.config.write().await;
            let mut next = config.clone();
            let (entry, changed) = stage_candidate(&mut next, candidate, name, true)
                .expect("explicitly opening a project restores it");
            if changed {
                self.confirm_changes(&mut config, next, None, false)?;
            }
            entry
        };
        if with_children {
            let directory = Self::entry_descriptor_dir(&entry);
            let children =
                crate::space_descriptor::discover_children(directory, &self.descriptors).await;
            if !children.is_empty() {
                self.register_forest(&children, Some(&entry.id), &mut ScanReport::default())
                    .await;
            }
        }
        let config = self.config.read().await;
        let entry = workspace_entry(&config, &entry.id).unwrap_or(&entry);
        let mut info = self.describe_with_space(entry, &config);
        drop(config);
        // Showing the marker now still leaves discovery to stop the project.
        if info.terminated_at_ms.is_none() {
            info.terminated_at_ms = read_termination(Path::new(&info.root));
        }
        Ok(info)
    }

    async fn open_candidate(
        &self,
        root: &Path,
        name: Option<String>,
    ) -> Result<(WorkspaceEntry, Option<String>)> {
        // Translate native Windows paths before any filesystem access.
        let root = crate::guest_paths::guest_path(root);
        let source = root
            .canonicalize()
            .with_context(|| format!("no such folder or workspace file: {}", root.display()))?;
        let directory = if source.is_dir() {
            Some(source.as_path())
        } else {
            source
                .parent()
                .filter(|_| source.is_file() && is_space_descriptor_file(&source))
        };
        if let Some(dir) = directory {
            let mut fallback_folders = Vec::new();
            let descriptor =
                self.observe_descriptor(dir, Instant::now(), true, Some(&mut fallback_folders));
            let (name, folders) = match descriptor {
                Ok(Some(value)) => (name.or(value.name), value.folders),
                Ok(None) => (name, Vec::new()),
                // Malformed metadata does not discard usable folder declarations.
                Err(_) => (name, fallback_folders),
            };
            let candidate =
                directory_workspace(dir.to_path_buf(), name.clone(), &folders, None).await;
            return Ok((candidate, name));
        }
        anyhow::ensure!(
            source.is_file() && is_workspace_file(&source) && name.is_none(),
            "{} is neither a directory nor a .code-workspace file",
            source.display()
        );
        let candidate = code_workspace(&source)?;
        let _ = self.observe_descriptor(&candidate.root, Instant::now(), true, None);
        Ok((candidate, None))
    }

    fn observe_descriptor(
        &self,
        directory: &Path,
        now: Instant,
        force: bool,
        fallback: Option<&mut Vec<serde_json::Value>>,
    ) -> Result<Option<crate::space_descriptor::Descriptor>, String> {
        crate::space_descriptor::observe_descriptor(
            &mut self.descriptors.lock().expect("never poisoned"),
            directory,
            now,
            force,
            false,
            fallback,
        )
        .clone()
    }

    fn commit_project(
        &self,
        config: &mut Config,
        mut entry: WorkspaceEntry,
        report_roots: bool,
        definition: Option<(&Path, &str, &str)>,
    ) -> Result<WorkspaceInfo> {
        let mut next = config.clone();
        if stage_project(&mut next, &mut entry) || definition.is_some() {
            self.confirm_changes(config, next, definition, report_roots)?;
        }
        Ok(self.describe_with_space(&entry, config))
    }

    /// Publishes derived workspace views after confirming the registry write.
    fn confirm_changes(
        &self,
        config: &mut Config,
        mut next: Config,
        definition: Option<(&Path, &str, &str)>,
        report_roots: bool,
    ) -> Result<()> {
        let mut prior: HashMap<_, _> = config
            .registered_workspaces()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        let mut catalog_changed = false;
        let rebound: Vec<_> = next
            .registered_workspaces()
            .filter(|entry| {
                let Some(old) = prior.remove(entry.id.as_str()) else {
                    catalog_changed = true;
                    return true;
                };
                // Explicit root edits also refresh Hub's registered roster.
                catalog_changed |= old.name != entry.name
                    || old.is_git_repo != entry.is_git_repo
                    || report_roots && old != *entry;
                old.root != entry.root
                    || old.folders != entry.folders
                    || old.workspace_file != entry.workspace_file
            })
            .cloned()
            .collect();
        let detached: Vec<_> = prior.into_keys().map(str::to_owned).collect();
        if catalog_changed || !detached.is_empty() {
            next.workspace_catalog_revision = config.workspace_catalog_revision.saturating_add(1);
        }
        config.commit(
            &self.config_path,
            next,
            &[&self.projection],
            definition,
            || {
                self.homes.update_registration(
                    rebound.iter().map(|entry| session_home(entry)),
                    detached.iter().map(String::as_str),
                );
                if !rebound.is_empty() || !detached.is_empty() {
                    self.views.registration_changed(|id| {
                        rebound.iter().any(|entry| entry.id == id)
                            || detached.iter().any(|removed| removed == id)
                    });
                }
                if !detached.is_empty() {
                    let mut rows = self.rows.lock().expect("never poisoned");
                    for id in &detached {
                        rows.remove(id);
                    }
                }
            },
        )
    }

    /// Updates folder membership in the saved definition and preserves the registry ID.
    pub async fn add_root(&self, id: &str, requested: &Path) -> Result<WorkspaceInfo> {
        let root = crate::guest_paths::guest_path(requested).canonicalize()?;
        anyhow::ensure!(root.is_dir(), "the new root must be a directory");
        let mut config = self.config.write().await;
        let existing = registered_entry(&config, id)?.clone();
        let path = existing
            .workspace_file
            .as_ref()
            .ok_or_else(|| anyhow!("adding roots requires a .code-workspace Agent"))?;
        let original = std::fs::read_to_string(path)?;
        anyhow::ensure!(
            original.len() as u64 <= MAX_WORKSPACE_FILE_BYTES,
            "workspace file exceeds size limit"
        );
        // Read fresh disk contents: never replace external edits with our cached folders.
        let mut updated = parse_code_workspace(path, &original)?;
        let body = if updated.folders.iter().any(|folder| folder.root == root) {
            None
        } else {
            anyhow::ensure!(
                updated.folders.len() < MAX_WORKSPACE_FOLDERS,
                "workspace folder limit reached"
            );
            // Persist paths that VS Code on the host can reopen.
            let absolute = crate::guest_paths::windows_volumes()
                .iter()
                .find_map(|volume| {
                    root.strip_prefix(&volume.guest).ok().map(|relative| {
                        format!("{}:/{}", volume.letter, relative.to_string_lossy())
                    })
                })
                .unwrap_or_else(|| root.to_string_lossy().into_owned());
            let portable = crate::guest_paths::guest_path(Path::new(&absolute.replace('\\', "/")));
            anyhow::ensure!(
                portable.canonicalize()? == root,
                "workspace root cannot be represented in its saved definition"
            );
            let mut document: serde_json::Value = json5::from_str(&original)?;
            document
                .get_mut("folders")
                .and_then(serde_json::Value::as_array_mut)
                .ok_or_else(|| anyhow!("workspace folders must be an array"))?
                .push(serde_json::json!({"path": absolute}));
            let body = format!("{}\n", serde_json::to_string_pretty(&document)?);
            anyhow::ensure!(
                body.len() as u64 <= MAX_WORKSPACE_FILE_BYTES,
                "workspace file exceeds size limit"
            );
            updated
                .folders
                .push(folder_entry(workspace_folder_name(None, &root)?, root));
            Some(body)
        };
        updated.id = existing.id.clone();
        updated.name = existing.name.clone();
        let definition = body
            .as_deref()
            .map(|body| (path.as_path(), original.as_str(), body));
        self.commit_project(&mut config, updated, true, definition)
    }

    /// Snapshot the active registration subtree before checking session activity.
    pub async fn removal_plan(&self, id: &str) -> Result<Vec<String>> {
        let config = self.config.read().await;
        removal_ids(&config, id, false)
    }

    /// Commit an activity-checked subtree in one durable config write. A changed
    /// tree must be checked again; never silently remove a newly added member.
    /// On retry, report the retired branch without including reopened members.
    pub async fn remove_planned(&self, id: &str, checked: &[String]) -> Result<Vec<String>> {
        let mut config = self.config.write().await;
        let planned = removal_ids(&config, id, true)?;
        if planned
            .iter()
            .any(|id| registered_entry(&config, id).is_ok())
        {
            anyhow::ensure!(
                planned == checked,
                "project membership changed; refresh and retry removal"
            );
            self.commit_removal(&mut config, &planned, false)?;
        }
        Ok(planned)
    }

    fn commit_removal(
        &self,
        config: &mut Config,
        removed: &[String],
        discard_registrations: bool,
    ) -> Result<()> {
        let mut next = config.clone();
        for id in removed {
            let saved = next
                .workspaces
                .iter_mut()
                .find(|entry| entry.id == *id)
                .ok_or_else(|| anyhow!("workspace {id} is missing from config"))?;
            saved.removed = true;
        }
        if discard_registrations {
            next.agent_spaces
                .retain(|space| !removed.contains(&space.workspace_id));
        }
        self.confirm_changes(config, next, None, false)
    }

    /// Persists termination before stopping the registered subtree.
    pub async fn set_terminated(&self, id: &str, terminated: bool) -> Result<Vec<String>> {
        let config = self.config.read().await;
        let (planned, root) = {
            let planned = removal_ids(&config, id, false)?;
            let mut ancestors = lineage(&config, id);
            let root = ancestors
                .next()
                .expect("registered by removal_ids")
                .root
                .clone();
            if !terminated {
                if let Some((by, _)) = terminated_by(ancestors, read_termination) {
                    let (by, name) = (&by.id, &by.name);
                    anyhow::bail!(
                        "项目 {id} 属于已终止的项目「{name}」（{by}）；请恢复 {by}，它的成员会一起恢复。"
                    );
                }
            }
            (planned, root)
        };
        if terminated {
            if self.config_path.parent().is_some_and(|data| {
                let admin = data.join("spaces").join("admin");
                admin == root || admin.canonicalize().is_ok_and(|path| path == root)
            }) {
                anyhow::bail!("内置管理员 Space 不能终止。");
            }
            if !root.is_dir() {
                anyhow::bail!("项目目录 {} 不存在；直接从列表移除即可。", root.display());
            }
        }
        let mut terminations = self.terminations.lock().expect("never poisoned");
        self.projection.confirm_change(|| {
            let marked = read_termination(&root);
            let at = terminated.then(|| marked.unwrap_or_else(crate::session::store::now_ms));
            if marked != at || at.is_none() {
                // A retry must also confirm an unlink whose directory flush failed.
                write_termination(&root, at)?;
            }
            let previous = terminations.get(&root).copied();
            if previous != at {
                match at {
                    Some(at) => Arc::make_mut(&mut terminations).insert(root, at),
                    None => Arc::make_mut(&mut terminations).remove(&root),
                };
            }
            Ok((planned, marked != at || previous != at))
        })
    }

    /// The project whose termination covers `id`, read from the markers.
    pub async fn terminated_by(&self, id: &str) -> Option<String> {
        let config = self.config.read().await;
        terminated_by(lineage(&config, id), read_termination).map(|(entry, _)| entry.id.clone())
    }

    /// Changes only the label shown to the user; the directory itself stays put.
    pub async fn rename(&self, id: &str, name: &str) -> Result<WorkspaceInfo> {
        let name: String = name.trim().chars().take(80).collect();
        anyhow::ensure!(!name.is_empty(), "workspace name cannot be empty");

        let mut config = self.config.write().await;
        let entry = registered_entry(&config, id)?;
        if entry.name == name {
            return Ok(self.describe_with_space(entry, &config));
        }
        let updated = WorkspaceEntry {
            name,
            ..entry.clone()
        };

        self.commit_project(&mut config, updated, false, None)
    }

    /// Keep the preferred project per directory and tombstone legacy duplicates.
    fn collapse_same_directory_projects(&self, config: &mut Config) {
        use std::collections::hash_map::Entry;
        let mut preferred = HashMap::<&Path, &WorkspaceEntry>::new();
        let mut extras = Vec::new();
        for entry in config.registered_workspaces() {
            match preferred.entry(project_directory(entry)) {
                Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
                Entry::Occupied(mut slot) => {
                    let extra = if workspace_priority(entry) < workspace_priority(slot.get()) {
                        slot.insert(entry)
                    } else {
                        entry
                    };
                    extras.push(extra.id.clone());
                }
            }
        }
        if extras.is_empty() {
            return;
        }

        if let Err(error) = self.commit_removal(config, &extras, false) {
            tracing::warn!(%error, "could not reconcile duplicate workspace registrations");
        }
    }
}

fn workspace_entry<'a>(config: &'a Config, id: &str) -> Option<&'a WorkspaceEntry> {
    config.workspaces.iter().find(|entry| entry.id == id)
}

fn registered_entry<'a>(config: &'a Config, id: &str) -> Result<&'a WorkspaceEntry> {
    workspace_entry(config, id)
        .filter(|entry| !entry.removed)
        .ok_or_else(|| anyhow!("no such workspace: {id}"))
}

fn removal_ids(config: &Config, id: &str, include_removed: bool) -> Result<Vec<String>> {
    let root = workspace_entry(config, id).ok_or_else(|| anyhow!("no such workspace: {id}"))?;
    let mut ids = BTreeSet::from([id]);
    if !root.removed || include_removed {
        let removed: HashMap<_, _> = config
            .workspaces
            .iter()
            .map(|entry| (entry.id.as_str(), entry.removed))
            .collect();
        let mut children: HashMap<_, Vec<_>> = HashMap::new();
        for space in &config.agent_spaces {
            if removed.get(space.workspace_id.as_str()) == Some(&root.removed) {
                if let Some(parent) = space.parent_workspace_id.as_deref() {
                    children
                        .entry(parent)
                        .or_default()
                        .push(space.workspace_id.as_str());
                }
            }
        }
        let mut pending = vec![id];
        while let Some(parent) = pending.pop() {
            for child in children.remove(parent).into_iter().flatten() {
                if ids.insert(child) {
                    pending.push(child);
                }
            }
        }
    }
    Ok(ids.into_iter().map(str::to_owned).collect())
}

/// `id` and its registered ancestors, nearest first: the Spaces whose
/// termination covers it, so members added after a termination are covered
/// too. A removed ancestor no longer covers anything.
pub(crate) fn lineage<'a>(
    config: &'a Config,
    id: &'a str,
) -> impl Iterator<Item = &'a WorkspaceEntry> {
    crate::agent_space::ancestors(&config.agent_spaces, id)
        .take(config.agent_spaces.len() + 1)
        .enumerate()
        .map_while(|(index, (id, _))| {
            let entry = workspace_entry(config, id)?;
            (index == 0 || !entry.removed).then_some(entry)
        })
}

/// The nearest Space in the lineage the user terminated, and when.
pub(crate) fn terminated_by<'a>(
    mut lineage: impl Iterator<Item = &'a WorkspaceEntry>,
    marked: impl Fn(&Path) -> Option<i64>,
) -> Option<(&'a WorkspaceEntry, i64)> {
    lineage.find_map(|entry| marked(&entry.root).map(|at| (entry, at)))
}

/// All channels honor the same marker in the project directory.
fn termination_marker(root: &Path) -> PathBuf {
    root.join(".genethub").join("terminated.json")
}

/// When the user terminated the Space at `root`. The marker being there is
/// the termination; its content only dates it.
pub(crate) fn read_termination(root: &Path) -> Option<i64> {
    let marker = termination_marker(root);
    std::fs::symlink_metadata(&marker).ok()?;
    Some(
        std::fs::read(&marker)
            .ok()
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
            .and_then(|marker| marker.get("terminatedAtMs")?.as_i64())
            .unwrap_or(0),
    )
}

fn write_termination(root: &Path, at: Option<i64>) -> Result<()> {
    let marker = termination_marker(root);
    let Some(at) = at else {
        return crate::config::remove_file_confirmed(&marker);
    };
    let home = root.join(".genethub");
    if !home.exists() {
        std::fs::create_dir_all(&home)?;
        crate::config::restrict_dir_to_owner(&home)?;
    }
    let ignore = home.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, "*\n")?;
    }
    let body = serde_json::json!({ "terminatedAtMs": at }).to_string();
    crate::config::save_private_confirmed(&marker, body.as_bytes())
}

fn observed_termination(
    config: &Config,
    id: &str,
    terminations: &HashMap<PathBuf, i64>,
) -> Option<i64> {
    if terminations.is_empty() {
        return None;
    }
    terminated_by(lineage(config, id), |root| terminations.get(root).copied()).map(|(_, at)| at)
}

fn agent_space_facts<'a>(
    config: &'a Config,
    id: &'a str,
) -> (Option<&'a AgentSpaceEntry>, Vec<String>) {
    let mut chain = crate::agent_space::ancestors(&config.agent_spaces, id);
    let Some((mut root_id, Some(space))) = chain.next() else {
        return (None, Vec::new());
    };
    let mut reasons = Vec::new();
    let mut seen = HashSet::from([root_id]);
    for (id, parent) in chain {
        if parent.is_none() {
            reasons.push(format!("missingParent: {id}"));
            break;
        }
        root_id = id;
        if !seen.insert(id) {
            reasons.push("cycle: AgentSpace Parent relationship contains a cycle".to_string());
            break;
        }
    }
    if !config
        .registered_workspaces()
        .any(|entry| entry.id == root_id)
    {
        reasons.push(format!("missingProjectRoot: {root_id}"));
    }
    (Some(space), reasons)
}

fn register_parent(config: &mut Config, workspace_id: &str, parent: Option<String>) -> bool {
    if config
        .agent_spaces
        .iter()
        .any(|space| space.workspace_id == workspace_id && space.revision > 0)
    {
        return false;
    }
    let proposed = AgentSpaceEntry {
        parent_workspace_id: parent,
        revision: 1,
        ..existing_or_unregistered(config, workspace_id)
    };
    if let Err(error) = crate::agent_space::check_tree(&config.agent_spaces, &proposed) {
        tracing::warn!(%workspace_id, %error, "a scanned Space link was refused");
        return false;
    }
    record_agent_space(config, proposed);
    true
}

/// Discovery refreshes declarations; only explicit opens restore removed projects.
fn stage_candidate(
    config: &mut Config,
    mut candidate: WorkspaceEntry,
    name: Option<String>,
    restore_removed: bool,
) -> Option<(WorkspaceEntry, bool)> {
    let existing = existing_project(&config.workspaces, project_directory(&candidate)).cloned();
    if let Some(existing) = existing.as_ref().filter(|_| !restore_removed) {
        if existing.removed {
            return None;
        }
        let folders_changed = candidate.workspace_file.is_some()
            && (existing.workspace_file != candidate.workspace_file
                || !existing
                    .folders
                    .iter()
                    .map(|f| (&f.root, &f.name))
                    .eq(candidate.folders.iter().map(|f| (&f.root, &f.name))));
        if !folders_changed && name.as_ref().is_none_or(|name| name == &existing.name) {
            return Some((existing.clone(), false));
        }
    }
    if let Some(existing) = existing {
        candidate.id.clone_from(&existing.id);
        candidate.name = name.unwrap_or_else(|| existing.name.clone());
        candidate.removed = false;
    }
    let changed = stage_project(config, &mut candidate);
    Some((candidate, changed))
}

fn stage_project(config: &mut Config, entry: &mut WorkspaceEntry) -> bool {
    for folder in &mut entry.folders {
        if folder.root_handle.is_empty() {
            folder.root_handle = config.ensure_workspace_root(&folder.root);
        }
    }
    if let Some(saved) = config
        .workspaces
        .iter_mut()
        .find(|saved| saved.id == entry.id)
    {
        if saved == entry {
            return false;
        }
        *saved = entry.clone();
    } else {
        config.workspaces.push(entry.clone());
    }
    true
}

fn record_agent_space(config: &mut Config, proposed: AgentSpaceEntry) {
    if let Some(existing) = config
        .agent_spaces
        .iter_mut()
        .find(|space| space.workspace_id == proposed.workspace_id)
    {
        *existing = proposed;
    } else {
        config.agent_spaces.push(proposed);
    }
}

fn existing_or_unregistered(config: &Config, workspace_id: &str) -> AgentSpaceEntry {
    config
        .agent_spaces
        .iter()
        .find(|space| space.workspace_id == workspace_id)
        .cloned()
        .unwrap_or_else(|| unregistered_space(workspace_id))
}

fn unregistered_space(workspace_id: &str) -> AgentSpaceEntry {
    AgentSpaceEntry {
        workspace_id: workspace_id.to_string(),
        parent_workspace_id: None,
        revision: 0,
        lifecycle: "persistent".into(),
        components: Vec::new(),
        guidance: Vec::new(),
    }
}

fn describe(entry: &WorkspaceEntry) -> WorkspaceInfo {
    WorkspaceInfo {
        builtin: None,
        id: entry.id.clone(),
        name: entry.name.clone(),
        root: entry.root.display().to_string(),
        is_git_repo: entry.is_git_repo,
        folders: entry
            .folders
            .iter()
            .map(|folder| WorkspaceFolderInfo {
                name: folder.name.clone(),
                root: folder.root.display().to_string(),
                root_handle: folder.root_handle.clone(),
            })
            .collect(),
        preview_entries: None,
        workspace_file: entry
            .workspace_file
            .as_ref()
            .map(|path| path.display().to_string()),
        agent_space: None,
        terminated_at_ms: None,
    }
}

fn encode_workspace_row(info: &WorkspaceInfo) -> Result<Snapshot> {
    let mut encoded = Snapshot::default();
    let data = CatalogWorkspaceRow {
        workspace: info.clone(),
        version: object_version(info)?,
    };
    encoded.put(
        serde_json::to_string(&["workspace", &info.id])?,
        &data,
        data.version.as_str(),
    )?;
    Ok(encoded)
}

/// What opening a directory gives: the directories its `agent-space.genet.json` declares in `folders` (the
/// descriptor replaces a `.code-workspace` file, which keeps working for projects that have no such descriptor),
/// otherwise the directory itself. An entry this machine cannot use (a URI, a missing directory, one already
/// listed) is dropped rather than refusing the Space; with none left the directory alone is the project.
async fn directory_workspace(
    dir: PathBuf,
    name: Option<String>,
    declared: &[serde_json::Value],
    known: Option<&WorkspaceEntry>,
) -> WorkspaceEntry {
    descriptor_workspace(&dir, name.clone(), declared, known)
        .await
        .unwrap_or_else(|| folder_workspace(dir, name))
}

async fn descriptor_workspace(
    dir: &Path,
    name: Option<String>,
    declared: &[serde_json::Value],
    known: Option<&WorkspaceEntry>,
) -> Option<WorkspaceEntry> {
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    let mut budget = WorkBudget::new();
    for folder in declared {
        budget.checkpoint().await;
        let Some(raw) = folder.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let portable = raw.replace('\\', "/");
        let requested = crate::guest_paths::guest_path(Path::new(&portable));
        if requested.is_absolute()
            || portable.contains("${")
            || portable.contains("://")
            || portable.as_bytes().get(1) == Some(&b':')
        {
            continue;
        }
        // Reuse known canonical roots during scans to avoid OS permission prompts.
        let registered = known.and_then(|entry| {
            // A symlink can change the meaning of traversal after a descent.
            let mut descended = false;
            let reusable = requested.components().all(|component| match component {
                std::path::Component::ParentDir => !descended,
                std::path::Component::Normal(_) => {
                    descended = true;
                    true
                }
                _ => true,
            });
            if !reusable {
                return None;
            }
            let mut lexical = PathBuf::new();
            for component in dir.join(&requested).components() {
                match component {
                    std::path::Component::ParentDir => {
                        lexical.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => lexical.push(other),
                }
            }
            entry.folders.iter().find(|folder| folder.root == lexical)
        });
        let root = if let Some(folder) = registered {
            folder.root.clone()
        } else {
            let Ok(root) = dir.join(requested).canonicalize() else {
                continue;
            };
            if !root.is_dir() {
                continue;
            }
            root
        };
        if !seen.insert(root.clone()) {
            continue;
        }
        let parsed: CodeWorkspaceFolder = serde_json::from_value(folder.clone()).ok()?;
        if parsed.uri.is_some() {
            return None;
        }
        folders.push(folder_entry(
            workspace_folder_name(parsed.name.as_deref(), &root).ok()?,
            root,
        ));
        if folders.len() == MAX_WORKSPACE_FOLDERS {
            break;
        }
    }
    if folders.is_empty() || (folders.len() == 1 && folders[0].root == dir) {
        return None;
    }
    // Roots have already been canonicalized and checked. Do not serialize them
    // into a workspace document and resolve the same paths for a second time.
    Some(project_candidate(
        name.unwrap_or_else(|| path_label(dir)),
        folders,
        Some(dir.join(crate::space_descriptor::FILE)),
        known,
    ))
}

fn folder_workspace(root: PathBuf, name: Option<String>) -> WorkspaceEntry {
    let folder_name = path_label(&root);
    let folders = vec![folder_entry(folder_name.clone(), root)];
    project_candidate(name.unwrap_or(folder_name), folders, None, None)
}

fn code_workspace(path: &Path) -> Result<WorkspaceEntry> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("reading workspace file {}", path.display()))?;
    anyhow::ensure!(
        metadata.len() <= MAX_WORKSPACE_FILE_BYTES,
        "workspace file is {} bytes, above the {} byte limit",
        metadata.len(),
        MAX_WORKSPACE_FILE_BYTES
    );
    let source = std::fs::read_to_string(path)
        .with_context(|| format!("reading workspace file {} as UTF-8", path.display()))?;
    parse_code_workspace(path, &source)
}

fn parse_code_workspace(path: &Path, source: &str) -> Result<WorkspaceEntry> {
    let parsed: CodeWorkspace = json5::from_str(source)
        .with_context(|| format!("parsing workspace file {}", path.display()))?;
    let count = parsed.folders.len();
    anyhow::ensure!(count > 0, "workspace file must contain at least one folder");
    anyhow::ensure!(
        count <= MAX_WORKSPACE_FOLDERS,
        "workspace file contains {count} folders, above the {MAX_WORKSPACE_FOLDERS} folder limit"
    );

    let base = path
        .parent()
        .ok_or_else(|| anyhow!("workspace file has no parent directory"))?;
    let mut roots = HashSet::new();
    let mut folders = Vec::with_capacity(count);
    for (index, folder) in (1..).zip(parsed.folders) {
        anyhow::ensure!(
            folder.uri.is_none(),
            "workspace folder {index} uses a URI; this version supports local path entries only"
        );
        let raw = folder
            .path
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("workspace folder {index} has no path"))?;
        anyhow::ensure!(!raw.contains('\0'), "workspace folder {index} contains NUL");
        // Translate Windows paths before deciding whether they are absolute.
        let portable = raw.replace('\\', "/");
        let requested = crate::guest_paths::guest_path(Path::new(&portable));
        let requested = if requested.is_absolute() {
            requested
        } else {
            base.join(requested)
        };
        let root = requested.canonicalize().with_context(|| {
            format!(
                "workspace folder {index} does not exist: {}",
                requested.display()
            )
        })?;
        anyhow::ensure!(
            root.is_dir(),
            "workspace folder {index} is not a directory: {}",
            root.display()
        );
        anyhow::ensure!(
            roots.insert(root.clone()),
            "workspace file contains the same folder more than once"
        );
        folders.push(folder_entry(
            workspace_folder_name(folder.name.as_deref(), &root)?,
            root,
        ));
    }

    let name = path
        .file_stem()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| folders[0].name.clone());
    Ok(project_candidate(
        name,
        folders,
        Some(path.to_owned()),
        None,
    ))
}

fn project_candidate(
    name: String,
    folders: Vec<WorkspaceFolderEntry>,
    workspace_file: Option<PathBuf>,
    known: Option<&WorkspaceEntry>,
) -> WorkspaceEntry {
    let root = folders[0].root.clone();
    let is_git_repo = known
        .filter(|entry| entry.root == root)
        .map_or_else(|| root.join(".git").exists(), |entry| entry.is_git_repo);
    WorkspaceEntry {
        id: format!("w_{}", uuid::Uuid::new_v4().simple()),
        name,
        root,
        folders,
        workspace_file,
        removed: false,
        is_git_repo,
    }
}

fn path_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn folder_entry(name: String, root: PathBuf) -> WorkspaceFolderEntry {
    WorkspaceFolderEntry {
        name,
        root,
        root_handle: String::new(),
    }
}

fn workspace_folder_name(configured: Option<&str>, root: &Path) -> Result<String> {
    let fallback = path_label(root);
    let value = configured.unwrap_or(&fallback).trim();
    anyhow::ensure!(
        !value.is_empty() && !value.chars().any(unsafe_label_char),
        "workspace folder name is empty or contains control characters"
    );
    Ok(value.chars().take(80).collect())
}

fn unsafe_label_char(character: char) -> bool {
    character.is_control() || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn is_workspace_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("code-workspace"))
}

fn is_space_descriptor_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == crate::space_descriptor::FILE)
}

fn resolve_entry<'a>(
    entry: &'a WorkspaceEntry,
    virtual_path: &str,
) -> Result<(ResolvedWorkspacePath, &'a WorkspaceFolderEntry)> {
    if virtual_path.contains('\0') || virtual_path.contains('\\') {
        anyhow::bail!("workspace path is not canonical");
    }
    if matches!(virtual_path, "" | ".") {
        anyhow::bail!("a workspace resource path must name its root handle");
    }
    let (handle, relative) = virtual_path
        .split_once('/')
        .map_or((virtual_path, ""), |(handle, tail)| (handle, tail));
    let folder = entry
        .folders
        .iter()
        .find(|folder| folder.root_handle == handle)
        .ok_or_else(|| anyhow!("root handle is not a member of this workspace"))?;
    let requested = if matches!(relative, "" | ".") {
        Path::new(".")
    } else {
        Path::new(relative)
    };
    let absolute = crate::session::ensure_within(&folder.root, requested)?;
    let relative = absolute
        .strip_prefix(&folder.root)
        .map_err(|_| anyhow!("path escapes the workspace folder"))?
        .to_path_buf();
    if relative.starts_with(std::path::Path::new(".genethub").join("sessions")) {
        anyhow::bail!("session state is not a workspace file");
    }
    Ok((
        ResolvedWorkspacePath {
            root: folder.root.clone(),
            absolute,
            relative,
            root_handle: folder.root_handle.clone(),
        },
        folder,
    ))
}

fn hydrate_entry(
    mut entry: WorkspaceEntry,
    mappings: &[crate::config::WorkspaceRootEntry],
) -> Result<WorkspaceEntry> {
    for folder in &mut entry.folders {
        let mapping = mappings
            .iter()
            .find(|mapping| mapping.handle == folder.root_handle)
            .ok_or_else(|| anyhow!("no such filesystem root: {}", folder.root_handle))?;
        folder.root = mapping.root.clone();
    }
    entry.root = entry
        .folders
        .first()
        .ok_or_else(|| anyhow!("workspace has no folders"))?
        .root
        .clone();
    Ok(entry)
}

fn session_home(entry: &WorkspaceEntry) -> (&str, crate::session::store::WorkspaceHome) {
    (
        &entry.id,
        crate::session::store::WorkspaceHome {
            root: entry.root.clone(),
            project_key: session_project_key(entry),
            aliases: legacy_project_keys(entry),
        },
    )
}

fn existing_project<'a>(
    entries: &'a [WorkspaceEntry],
    directory: &Path,
) -> Option<&'a WorkspaceEntry> {
    entries
        .iter()
        .filter(|entry| project_directory(entry) == directory)
        .min_by_key(|entry| workspace_priority(entry))
}

fn workspace_priority(entry: &WorkspaceEntry) -> (bool, bool, &str) {
    (entry.removed, entry.workspace_file.is_none(), &entry.id)
}

pub(crate) const PREVIEW_ENTRIES_FILE: &str = ".genethub/preview-entries.json";
pub(crate) const MAX_PREVIEW_ENTRIES_FILE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_PREVIEW_ENTRIES: usize = 32;

pub(crate) fn read_preview_manifest<T: serde::de::DeserializeOwned, E>(
    path: &Path,
    read_error: impl FnOnce(std::io::Error) -> E,
    json_error: impl FnOnce(serde_json::Error) -> E,
) -> Result<Option<T>, E> {
    crate::config::ignore_not_found(std::fs::read_to_string(path))
        .map_err(read_error)?
        .map(|body| serde_json::from_str(&body).map_err(json_error))
        .transpose()
}

#[derive(Deserialize)]
struct PreviewEntriesFile {
    #[serde(default)]
    entries: Vec<PreviewEntryFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewEntryFile {
    id: String,
    title: String,
    entry: String,
    open_mode: Option<String>,
    kind: Option<String>,
}

pub(crate) fn preview_entry_path(raw: &str) -> Option<String> {
    let relative = raw.trim().replace('\\', "/");
    (!relative.starts_with('/')
        && relative.split('/').next() != Some(".genethub")
        && relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..")))
    .then_some(relative)
}

pub(crate) fn check_preview_entry(root: &Path, relative: &str) -> Result<()> {
    let path = root.join(relative);
    let canonical = std::fs::canonicalize(&path)
        .with_context(|| format!("入口文件不存在：{}", path.display()))?;
    anyhow::ensure!(
        canonical.starts_with(root) && canonical.is_file(),
        "入口文件必须位于项目目录内且是普通文件"
    );
    Ok(())
}

/// Missing manifests confirm an empty list. Unreadable manifests confirm no change.
fn read_preview_entries(entry: &WorkspaceEntry) -> Result<Option<Vec<PreviewEntryInfo>>> {
    let path = project_directory(entry).join(PREVIEW_ENTRIES_FILE);
    let Some(meta) = crate::config::ignore_not_found(std::fs::symlink_metadata(&path))? else {
        return Ok(None);
    };
    anyhow::ensure!(meta.is_file() && meta.len() <= MAX_PREVIEW_ENTRIES_FILE_BYTES);
    let file =
        read_preview_manifest::<PreviewEntriesFile, anyhow::Error>(&path, Into::into, Into::into)?;
    let root = entry
        .folders
        .first()
        .and_then(|folder| folder.root.canonicalize().ok());
    let pins: Vec<_> = file
        .into_iter()
        .flat_map(|file| file.entries)
        .take(MAX_PREVIEW_ENTRIES)
        .filter_map(|item| {
            let id = item.id.trim();
            let title = item.title.trim();
            let relative = preview_entry_path(&item.entry)?;
            if id.is_empty() || id.len() > 64 || title.is_empty() || title.chars().count() > 120 {
                return None;
            }
            check_preview_entry(root.as_deref()?, &relative).ok()?;
            Some(PreviewEntryInfo {
                id: id.into(),
                title: title.into(),
                entry: relative,
                open_mode: item
                    .open_mode
                    .filter(|mode| mode == "float")
                    .unwrap_or_else(|| "fullscreen".into()),
                kind: item
                    .kind
                    .filter(|kind| kind == "service")
                    .unwrap_or_else(|| "file".into()),
            })
        })
        .collect();
    Ok((!pins.is_empty()).then_some(pins))
}

/// Conversations belong to the project directory, which contains its definition if any.
fn project_directory(entry: &WorkspaceEntry) -> &Path {
    owning_project_dir(&entry.root, entry.workspace_file.as_deref())
}

pub(crate) fn owning_project_dir<'a>(root: &'a Path, workspace_file: Option<&'a Path>) -> &'a Path {
    workspace_file.and_then(Path::parent).unwrap_or(root)
}

fn session_project_key(entry: &WorkspaceEntry) -> String {
    match &entry.workspace_file {
        None => "folder".to_string(),
        Some(path) => {
            let home = path.parent().unwrap_or(path);
            if home == entry.root {
                "folder".to_string()
            } else {
                hashed_workspace_key(home)
            }
        }
    }
}

fn legacy_project_keys(entry: &WorkspaceEntry) -> Vec<String> {
    entry
        .workspace_file
        .iter()
        .map(|path| hashed_workspace_key(path))
        .filter(|hash| *hash != session_project_key(entry))
        .collect()
}

fn hashed_workspace_key(path: &Path) -> String {
    let mut digest = Sha256::new();
    digest.update(b"genehub-workspace-source-v1\0");
    update_path_digest(&mut digest, path);
    format!("workspace:{:x}", digest.finalize())
}

#[cfg(unix)]
fn update_path_digest(digest: &mut Sha256, path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    digest.update(path.as_os_str().as_bytes());
}

#[cfg(windows)]
fn update_path_digest(digest: &mut Sha256, path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    for unit in path.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
}

#[cfg(not(any(unix, windows)))]
fn update_path_digest(digest: &mut Sha256, path: &Path) {
    digest.update(path.to_string_lossy().as_bytes());
}

/// Projects a Hub-safe label while preserving the stored local name.
fn safe_catalog_name(name: &str, local_workspace_id: &str) -> String {
    let trimmed = name.trim();
    let bytes = trimmed.as_bytes();
    let absolute = trimmed.starts_with(['/', '\\'])
        || trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        || matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
    let invalid = absolute || trimmed.is_empty() || trimmed.chars().any(unsafe_label_char);
    if !invalid {
        return trimmed.chars().take(80).collect();
    }
    let start = local_workspace_id
        .char_indices()
        .rev()
        .nth(7)
        .map_or(0, |(start, _)| start);
    format!("Workspace · {}", &local_workspace_id[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_verified_pipe_space(_project: &Path, root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        let name = root
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "space".to_string());
        std::fs::write(
            root.join("agent-space.genet.json"),
            serde_json::json!({
                "schema": "agent-space.v1",
                "name": name,
                "agents": ["codex"],
                "skills": [],
                "tags": [],
                "skillProviders": [],
            })
            .to_string(),
        )
        .unwrap();
    }

    async fn workspaces(dir: &Path) -> Workspaces {
        let config = Arc::new(RwLock::new(Config::default()));
        Workspaces::new(config, dir.join("config.json"), WorkspaceHomes::default())
    }

    #[tokio::test]
    async fn discovery_registers_a_new_space_without_rereading_an_unchanged_tree() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = dir.path().join("spaces");
        write_verified_pipe_space(dir.path(), &spaces.join("alpha"));
        let workspaces = workspaces(dir.path()).await;
        assert_eq!(workspaces.scan_spaces(&spaces, true).await.opened, 1);

        workspaces.discovery.lock().await.scanned_at = None;
        assert_eq!(workspaces.scan_spaces(&spaces, false).await.opened, 0);
        assert!(workspaces.discovery.lock().await.last.is_some());

        write_verified_pipe_space(dir.path(), &spaces.join("beta"));
        {
            let mut pending = workspaces.discovery.lock().await;
            assert_eq!(
                workspaces.scan_spaces(&spaces, true).await,
                ScanReport::default()
            );
            assert_eq!(workspaces.confirmed_list().await.unwrap().len(), 1);
            pending.scanned_at = None;
        }
        assert_eq!(workspaces.scan_spaces(&spaces, false).await.opened, 1);
        let names: Vec<_> = workspaces
            .confirmed_list()
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert!(names.contains(&"alpha".to_string()) && names.contains(&"beta".to_string()));

        std::fs::remove_dir_all(spaces.join("beta")).unwrap();
        workspaces.discovery.lock().await.scanned_at = None;
        workspaces.scan_spaces(&spaces, false).await;
        let names: Vec<_> = workspaces
            .confirmed_list()
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert_eq!(names, vec!["alpha".to_string()]);
    }

    #[tokio::test]
    async fn opening_a_descriptor_registers_its_children_from_the_project_directory() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let code = project.join("code");
        let child = project.join("spaces").join("member");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        let descriptor = project.join(crate::space_descriptor::FILE);
        std::fs::write(
            &descriptor,
            r#"{"name":"parent","folders":[{"path":"code"}]}"#,
        )
        .unwrap();
        std::fs::write(
            child.join(crate::space_descriptor::FILE),
            r#"{"name":"member"}"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        write_termination(&code, Some(17)).unwrap();
        let parent = spaces.open_with_children(&descriptor).await.unwrap();
        assert_eq!(
            parent.terminated_at_ms,
            Some(17),
            "opening the child forest hid the external marker"
        );
        assert_eq!(parent.name, "parent");
        assert_eq!(PathBuf::from(&parent.root), code.canonicalize().unwrap());
        let all = spaces.confirmed_list().await.unwrap();
        let member = all
            .iter()
            .find(|workspace| workspace.name == "member")
            .unwrap();
        assert_eq!(
            member
                .agent_space
                .as_ref()
                .unwrap()
                .parent_workspace_id
                .as_deref(),
            Some(parent.id.as_str())
        );
    }

    #[tokio::test]
    async fn discovered_parent_replaces_revision_zero_and_publishes_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let parent_path = dir.path().join("parent");
        let members = parent_path.join("spaces");
        let child_path = members.join("child");
        let new_path = members.join("new");
        write_verified_pipe_space(dir.path(), &parent_path);
        write_verified_pipe_space(dir.path(), &child_path);
        write_verified_pipe_space(dir.path(), &new_path);
        let parent = spaces.open(&parent_path, None).await.unwrap().id;
        let child = spaces.open(&child_path, None).await.unwrap().id;
        {
            let mut config = spaces.config.write().await;
            let pending = existing_or_unregistered(&config, &child);
            config.agent_spaces.push(pending);
        }
        let revision = spaces.projection.revision();
        let changes = spaces.projection.subscribe();
        let children =
            crate::space_descriptor::discover_children(&parent_path, &spaces.descriptors).await;
        let mut report = ScanReport::default();
        crate::config::fail_next_private_save(&spaces.config_path);
        assert!(
            !spaces
                .register_forest(&children, Some(&parent), &mut report)
                .await
        );
        assert_eq!(report, ScanReport::default());
        assert_eq!(spaces.projection.revision(), revision);
        assert!(!changes.has_changed().unwrap());
        assert_eq!(spaces.config.read().await.agent_spaces[0].revision, 0);
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 2);
        assert_eq!(
            Config::load(&spaces.config_path).unwrap().workspaces.len(),
            2
        );

        assert!(
            spaces
                .register_forest(&children, Some(&parent), &mut report)
                .await
        );
        assert_eq!((report.opened, report.linked), (1, 3));
        assert_eq!(spaces.projection.revision(), revision + 1);
        assert!(changes.has_changed().unwrap());
        let disk = Config::load(&spaces.config_path).unwrap();
        assert_eq!(disk.agent_spaces.len(), 3);
        let entry = existing_or_unregistered(&disk, &child);
        assert_eq!(entry.revision, 1);
        assert_eq!(entry.parent_workspace_id.as_deref(), Some(parent.as_str()));
        let new_path = new_path.canonicalize().unwrap();
        let new = disk
            .workspaces
            .iter()
            .find(|row| row.root == new_path)
            .unwrap();
        assert_eq!(spaces.homes.root(&new.id).unwrap(), new_path);
        assert!(
            spaces
                .register_forest(&children, Some(&parent), &mut ScanReport::default())
                .await
        );
        assert_eq!(spaces.projection.revision(), revision + 1);
    }

    #[tokio::test]
    async fn explicitly_opening_a_project_keeps_usable_folders_in_an_invalid_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let root = dir.path().join("project");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            root.join(crate::space_descriptor::FILE),
            r#"{"name":42,"folders":[{"path":"nested"}]}"#,
        )
        .unwrap();

        let info = spaces.open(&root, None).await.unwrap();
        assert_eq!(info.folders.len(), 1);
        assert_eq!(
            Path::new(&info.folders[0].root),
            nested.canonicalize().unwrap()
        );
        let descriptors = spaces.descriptors.lock().unwrap();
        assert!(descriptors[&root.canonicalize().unwrap()].parsed.is_err());
    }

    #[tokio::test]
    async fn missing_descriptor_stays_cold_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let info = spaces.open(&root, None).await.unwrap();
        let root = PathBuf::from(&info.root);
        let file = root.join(crate::space_descriptor::FILE);
        let observe = |now| {
            crate::space_descriptor::observe_descriptor(
                &mut spaces.descriptors.lock().unwrap(),
                &root,
                now,
                false,
                false,
                None,
            );
        };
        let now = std::time::Instant::now() + DISCOVERY_CADENCE.cold;
        observe(now);
        {
            let views = spaces.descriptors.lock().unwrap();
            assert_eq!(views[&root].watch.next_due(), now + DISCOVERY_CADENCE.cold);
        }

        std::fs::write(&file, "broken descriptor").unwrap();
        let now = now + DISCOVERY_CADENCE.cold;
        observe(now);
        {
            let views = spaces.descriptors.lock().unwrap();
            assert!(views[&root].parsed.is_err());
            assert_eq!(views[&root].watch.next_due(), now + DISCOVERY_CADENCE.hot);
        }

        std::fs::remove_file(&file).unwrap();
        observe(now + DISCOVERY_CADENCE.hot);
        let views = spaces.descriptors.lock().unwrap();
        assert_eq!(views[&root].parsed, Ok(None));
    }

    #[tokio::test]
    async fn discovery_keeps_descriptors_of_projects_registered_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let root = dir.path().join("spaces");
        let inside = root.join("automatic");
        let outside = dir.path().join("manual");
        for (project, name) in [(&inside, "automatic"), (&outside, "manual")] {
            std::fs::create_dir_all(project).unwrap();
            std::fs::write(
                project.join(crate::space_descriptor::FILE),
                serde_json::json!({
                    "name": name,
                    "members": [{"machineId": "peer", "workspaceId": name}],
                })
                .to_string(),
            )
            .unwrap();
        }
        spaces.open(&outside, None).await.unwrap();
        spaces.scan_spaces(&root, true).await;
        let projects = spaces.confirmed_list().await.unwrap();
        for name in ["automatic", "manual"] {
            let project = projects
                .iter()
                .find(|project| project.name == name)
                .unwrap();
            let members = project
                .agent_space
                .as_ref()
                .unwrap()
                .members
                .as_ref()
                .unwrap();
            assert_eq!(members[0].workspace_id, name);
        }
    }

    #[tokio::test]
    async fn registration_receipts_and_catalog_share_the_confirmed_descriptor() {
        let setup = tempfile::tempdir().unwrap();
        let spaces = workspaces(setup.path()).await;
        let project = setup.path().join("local");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join(crate::space_descriptor::FILE),
            r#"{"name":"local","members":[{"machineId":"peer","workspaceId":"remote"}]}"#,
        )
        .unwrap();
        let opened = spaces.open(&project, None).await.unwrap();
        let expected = opened.agent_space.as_ref().unwrap().revision;
        let operation = AgentSpaceOperation::SetLifecycle {
            lifecycle: "ephemeral".into(),
        };
        let action = || {
            AgentSpaceAction::new("descriptor-receipt".into(), expected, &operation, None).unwrap()
        };
        let confirmed = spaces
            .configure_agent_space(
                &opened.id,
                expected,
                &operation,
                Some(action()),
                std::future::ready(Ok(())),
            )
            .await
            .unwrap();
        let listed = spaces
            .confirmed_list()
            .await
            .unwrap()
            .into_iter()
            .find(|project| project.id == opened.id)
            .unwrap();
        assert_eq!(confirmed.agent_space, listed.agent_space);
        assert_eq!(
            confirmed
                .agent_space
                .as_ref()
                .unwrap()
                .members
                .as_ref()
                .unwrap()[0]
                .workspace_id,
            "remote"
        );
        let replay = spaces
            .configure_agent_space(
                &opened.id,
                expected,
                &operation,
                Some(action()),
                std::future::ready(Err(anyhow!(
                    "should return the receipt before revalidating"
                ))),
            )
            .await
            .unwrap();
        assert_eq!(replay.agent_space, confirmed.agent_space);
    }

    #[tokio::test]
    async fn opening_a_directory_registers_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;

        let first = spaces.open(&project, None).await.unwrap();
        let second = spaces.open(&project, None).await.unwrap();
        assert_eq!(first.id, second.id, "the same folder is one workspace");
        assert_eq!(first.name, "project");
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
        assert_eq!(spaces.project_root(&first.id).await.unwrap(), first.id);
    }

    #[tokio::test]
    async fn session_state_is_not_a_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&project, None).await.unwrap();
        let handle = &opened.folders[0].root_handle;
        let error = spaces
            .resolve(
                &opened.id,
                &format!("{handle}/.genethub/sessions/s1/state/genet/models.json"),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("session state is not a workspace file"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn concurrent_opens_of_one_directory_mint_only_one_workspace_id() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = Arc::new(workspaces(dir.path()).await);

        let (first, second) =
            tokio::join!(spaces.open(&project, None), spaces.open(&project, None));
        assert_eq!(first.unwrap().id, second.unwrap().id);
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
    }

    #[tokio::test]
    async fn failed_persistence_never_leaks_an_uncommitted_catalog_revision() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let config_path = dir.path().join("config.json");
        crate::config::fail_next_private_save(&config_path);
        let spaces = Workspaces::new(config.clone(), config_path, WorkspaceHomes::default());

        assert!(spaces.open(&project, None).await.is_err());
        assert!(spaces.confirmed_list().await.unwrap().is_empty());
        assert!(config.read().await.workspaces.is_empty());
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            0
        );

        let observer = Workspaces::new(config, spaces.config_path.clone(), spaces.homes.clone());
        let opened = spaces.open(&project, Some("saved".into())).await.unwrap();
        assert_eq!(
            observer
                .catalog_after(None)
                .await
                .unwrap()
                .unwrap()
                .revision,
            1
        );
        assert_eq!(observer.get(&opened.id).await.unwrap().name, "saved");

        crate::config::fail_next_private_save(&spaces.config_path);
        assert!(spaces.rename(&opened.id, "unsaved").await.is_err());
        assert_eq!(
            observer
                .catalog_after(None)
                .await
                .unwrap()
                .unwrap()
                .revision,
            1
        );
        assert_eq!(observer.confirmed_list().await.unwrap()[0].name, "saved");

        spaces.rename(&opened.id, "confirmed").await.unwrap();
        assert_eq!(
            observer
                .catalog_after(None)
                .await
                .unwrap()
                .unwrap()
                .revision,
            2
        );
        assert_eq!(observer.get(&opened.id).await.unwrap().name, "confirmed");
    }

    #[tokio::test]
    async fn failed_rename_persistence_keeps_the_previous_name_and_revision() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let config_path = dir.path().join("config.json");
        let spaces = Workspaces::new(
            config.clone(),
            config_path.clone(),
            WorkspaceHomes::default(),
        );
        let opened = spaces.open(&project, None).await.unwrap();
        crate::config::fail_next_private_save(&config_path);

        assert!(spaces.rename(&opened.id, "not-persisted").await.is_err());
        assert_eq!(spaces.get(&opened.id).await.unwrap().name, "project");
        assert_eq!(config.read().await.workspace_catalog_revision, 1);
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
    }

    #[tokio::test]
    async fn failed_discovery_retirement_keeps_the_last_committed_membership() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("spaces");
        let project = projects.join("member");
        std::fs::create_dir_all(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&project, None).await.unwrap();
        let changes = spaces.projection.subscribe();
        std::fs::remove_dir_all(&project).unwrap();

        crate::config::fail_next_private_save(&spaces.config_path);
        assert!(spaces
            .retire_missing_scanned_children(&projects)
            .await
            .is_err());
        assert!(spaces
            .confirmed_list()
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == opened.id));
        assert!(spaces.homes.root(&opened.id).is_ok());
        assert!(!changes.has_changed().unwrap());

        assert_eq!(
            spaces
                .retire_missing_scanned_children(&projects)
                .await
                .unwrap(),
            1
        );
        assert!(spaces
            .confirmed_list()
            .await
            .unwrap()
            .iter()
            .all(|row| row.id != opened.id));
        assert!(spaces.homes.root(&opened.id).is_err());
        assert!(changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn failed_remove_persistence_keeps_the_workspace_active() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let config_path = dir.path().join("config.json");
        let spaces = Workspaces::new(
            config.clone(),
            config_path.clone(),
            WorkspaceHomes::default(),
        );
        let opened = spaces.open(&project, None).await.unwrap();
        crate::config::fail_next_private_save(&config_path);

        let planned = spaces.removal_plan(&opened.id).await.unwrap();
        assert!(spaces.remove_planned(&opened.id, &planned).await.is_err());
        assert_eq!(spaces.get(&opened.id).await.unwrap().id, opened.id);
        assert!(!config.read().await.workspaces[0].removed);
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
    }

    #[tokio::test]
    async fn a_git_checkout_is_reported_as_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let spaces = workspaces(dir.path()).await;
        assert!(spaces.open(dir.path(), None).await.unwrap().is_git_repo);
    }

    #[tokio::test]
    async fn opening_something_that_is_not_there_fails_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let error = spaces
            .open(&dir.path().join("missing"), None)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("no such folder or workspace file"));
    }

    #[test]
    fn directory_picker_lists_folders_workspace_files_and_can_move_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("project")).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a folder").unwrap();
        std::fs::write(
            dir.path().join("product.code-workspace"),
            "{\"folders\":[]}",
        )
        .unwrap();

        let listing = list_directory(Some(dir.path())).unwrap();
        assert_eq!(listing.directories.len(), 1);
        assert_eq!(listing.directories[0].name, "project");
        assert_eq!(listing.workspace_files.len(), 1);
        assert_eq!(listing.workspace_files[0].name, "product.code-workspace");
        assert!(!listing.roots);
        let expected_parent = dir
            .path()
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        assert_eq!(listing.parent.as_deref(), Some(expected_parent.as_str()));
    }

    #[test]
    fn directory_picker_empty_path_lists_machine_roots() {
        let listing = list_directory(Some(Path::new(""))).unwrap();
        assert!(listing.roots);
        assert_eq!(listing.path, "");
        assert!(listing.parent.is_none());
        assert!(!listing.directories.is_empty());
        #[cfg(windows)]
        assert!(listing
            .directories
            .iter()
            .any(|entry| entry.path.ends_with(":\\") || entry.path.ends_with(':')));
        #[cfg(not(windows))]
        assert!(listing.directories.iter().any(|entry| entry.path == "/"));
    }

    #[test]
    fn directory_picker_can_create_a_folder_and_refresh_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        mkdir_directory(dir.path(), "fresh-project").unwrap();
        assert!(dir.path().join("fresh-project").is_dir());
        let listing = list_directory(Some(dir.path())).unwrap();
        assert!(listing
            .directories
            .iter()
            .any(|entry| entry.name == "fresh-project"));
    }

    #[tokio::test]
    async fn resolution_is_confined_to_the_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join("a/b/c")).unwrap();
        std::fs::write(project.join("a/b/c/report.md"), "# deep\n").unwrap();
        let spaces = workspaces(dir.path()).await;
        let info = spaces.open(&project, None).await.unwrap();
        let root_handle = &info.folders[0].root_handle;

        assert!(spaces
            .resolve(&info.id, &format!("{root_handle}/src/main.rs"))
            .await
            .is_ok());
        assert!(spaces
            .resolve(&info.id, &format!("{root_handle}/../outside"))
            .await
            .is_err());
        assert!(spaces.resolve(&info.id, "/etc/passwd").await.is_err());
        let deep = spaces
            .resolve(&info.id, &format!("{root_handle}/a/b/c/report.md"))
            .await
            .unwrap();
        assert_eq!(deep.relative, PathBuf::from("a/b/c/report.md"));
    }

    #[tokio::test]
    async fn add_root_rollback_restores_the_original_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("primary");
        let extra = dir.path().join("extra");
        std::fs::create_dir(&primary).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let file = dir.path().join("project.code-workspace");
        let original = "{ folders: [{ path: 'primary' }], settings: { 'editor.tabSize': 3 } }";
        std::fs::write(&file, original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&file, None).await.unwrap();
        let version = spaces.projection.revision();

        crate::config::fail_next_private_save(&spaces.config_path);
        assert!(spaces.add_root(&opened.id, &extra).await.is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        assert_eq!(spaces.projection.revision(), version);
        assert_eq!(spaces.get(&opened.id).await.unwrap().folders.len(), 1);

        let saved = spaces.add_root(&opened.id, &extra).await.unwrap();
        assert_eq!(saved.id, opened.id);
        assert_eq!(saved.folders.len(), 2);
        assert_eq!(spaces.projection.revision(), version + 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let confirmed = std::fs::read_to_string(&file).unwrap();
        let repeated = spaces.add_root(&opened.id, &extra).await.unwrap();
        assert_eq!(repeated.folders, saved.folders);
        assert_eq!(spaces.projection.revision(), version + 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), confirmed);
        let document: serde_json::Value = json5::from_str(&confirmed).unwrap();
        assert_eq!(document["settings"]["editor.tabSize"], 3);

        std::fs::create_dir(dir.path().join("external")).unwrap();
        let external =
            "{ folders: [{ path: 'primary' }, { path: 'extra' }, { path: 'external' }] }";
        std::fs::write(&file, external).unwrap();
        let reconciled = spaces.add_root(&opened.id, &extra).await.unwrap();
        assert_eq!(reconciled.folders.len(), 3);
        assert_eq!(spaces.projection.revision(), version + 2);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), external);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_root_rejects_a_saved_spelling_that_addresses_another_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ambiguous = dir.path().join(r"one	wo");
        std::fs::create_dir(&ambiguous).unwrap();
        std::fs::create_dir_all(dir.path().join("one/two")).unwrap();
        std::fs::create_dir(dir.path().join("primary")).unwrap();
        let file = dir.path().join("project.code-workspace");
        let original = "{ folders: [{ path: 'primary' }] }";
        std::fs::write(&file, original).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&file, None).await.unwrap();
        let version = spaces.projection.revision();

        assert!(spaces.add_root(&opened.id, &ambiguous).await.is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        assert_eq!(spaces.projection.revision(), version);
    }

    #[tokio::test]
    async fn a_code_workspace_exposes_ordered_roots_and_virtual_paths() {
        let dir = tempfile::tempdir().unwrap();
        let product = dir.path().join("product");
        let docs = dir.path().join("docs");
        std::fs::create_dir(&product).unwrap();
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(product.join("main.unknown-source"), "fn main() {}\n").unwrap();
        std::fs::write(docs.join("guide.md"), "# Guide\n").unwrap();
        let definition = dir.path().join("suite.code-workspace");
        std::fs::write(
            &definition,
            r#"{
              // The first folder remains the Agent working directory.
              folders: [
                { name: "Product", path: "product" },
                { name: "Docs", path: "docs" },
              ],
              settings: { "files.exclude": { "generated": true } },
            }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        let opened = spaces.open(&definition, None).await.unwrap();
        assert_eq!(opened.name, "suite");
        assert_eq!(
            opened.root,
            product.canonicalize().unwrap().display().to_string()
        );
        assert_eq!(
            opened
                .folders
                .iter()
                .map(|folder| folder.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Product", "Docs"]
        );
        let product_handle = opened.folders[0].root_handle.clone();
        let docs_handle = opened.folders[1].root_handle.clone();
        assert!(product_handle.starts_with("r_"));
        assert!(docs_handle.starts_with("r_"));
        assert_ne!(product_handle, docs_handle);
        let expected_definition = definition.canonicalize().unwrap().display().to_string();
        assert_eq!(
            opened.workspace_file.as_deref(),
            Some(expected_definition.as_str())
        );

        let root = spaces.tree(&opened.id, None, 1).await.unwrap();
        let children = root.children.unwrap();
        assert_eq!(
            children
                .iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Product", "Docs"]
        );
        assert_eq!(children[0].path, product_handle);
        assert!(children[0].children.is_none());

        let docs_tree = spaces
            .tree(&opened.id, Some(&docs_handle), 1)
            .await
            .unwrap();
        assert_eq!(docs_tree.name, "Docs");
        assert_eq!(docs_tree.path, docs_handle);
        assert_eq!(
            docs_tree.children.unwrap()[0].path,
            format!("{docs_handle}/guide.md")
        );

        let source = spaces
            .resolve(&opened.id, &format!("{product_handle}/main.unknown-source"))
            .await
            .unwrap();
        assert_eq!(source.root, product.canonicalize().unwrap());
        assert_eq!(source.relative, PathBuf::from("main.unknown-source"));
        assert!(spaces
            .resolve(&opened.id, "main.unknown-source")
            .await
            .is_err());
        assert!(spaces
            .resolve(&opened.id, &format!("{docs_handle}/../../outside"))
            .await
            .is_err());

        let reopened = spaces.open(&definition, None).await.unwrap();
        assert_eq!(reopened.id, opened.id);
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_workspace_file_and_its_agent_root_are_distinct_projects_over_one_root() {
        let dir = tempfile::tempdir().unwrap();
        let product = dir.path().join("product");
        let docs = dir.path().join("docs");
        std::fs::create_dir(&product).unwrap();
        std::fs::create_dir(&docs).unwrap();
        let definition = dir.path().join("suite.code-workspace");
        std::fs::write(
            &definition,
            r#"{ folders: [{ path: "product" }, { path: "docs" }] }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        let folder = spaces.open(&product, None).await.unwrap();
        spaces.rename(&folder.id, "Core").await.unwrap();
        let multi_root = spaces.open(&definition, None).await.unwrap();

        assert_ne!(multi_root.id, folder.id);
        assert_eq!(multi_root.name, "suite");
        assert_eq!(
            multi_root.workspace_file.as_deref(),
            Some(
                definition
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(multi_root.folders.len(), 2);
        assert_eq!(
            multi_root.folders[0].root_handle, folder.folders[0].root_handle,
            "one physical root keeps one device-wide handle"
        );
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 2);

        let plain_again = spaces.open(&product, None).await.unwrap();
        assert_eq!(plain_again.id, folder.id);
        assert_eq!(plain_again.name, "Core");
        assert!(plain_again.workspace_file.is_none());
        assert_eq!(plain_again.folders.len(), 1);
    }

    #[tokio::test]
    async fn reopening_a_workspace_file_refreshes_its_roots_without_changing_identity() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["product", "docs", "tests"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let definition = dir.path().join("suite.code-workspace");
        std::fs::write(
            &definition,
            r#"{ folders: [{ path: "product" }, { path: "docs" }] }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;
        let first = spaces.open(&definition, None).await.unwrap();

        std::fs::write(
            &definition,
            r#"{ folders: [{ path: "product" }, { path: "tests" }] }"#,
        )
        .unwrap();
        let refreshed = spaces.open(&definition, None).await.unwrap();

        assert_eq!(refreshed.id, first.id);
        assert_eq!(refreshed.folders[1].name, "tests");
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
    }

    #[tokio::test]
    async fn a_workspace_file_in_its_directory_is_the_same_project_as_that_folder() {
        let dir = tempfile::tempdir().unwrap();
        let definition = dir.path().join("release-beta.code-workspace");
        std::fs::write(&definition, r#"{ folders: [{ path: "." }] }"#).unwrap();
        let spaces = workspaces(dir.path()).await;

        let folder = spaces.open(dir.path(), None).await.unwrap();
        spaces.rename(&folder.id, "Release").await.unwrap();
        let from_file = spaces.open(&definition, None).await.unwrap();

        assert_eq!(from_file.id, folder.id);
        assert_eq!(from_file.name, "Release");
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn changing_the_first_root_keeps_the_workspace_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["product", "replacement"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let definition = dir.path().join("suite.code-workspace");
        std::fs::write(&definition, r#"{ folders: [{ path: "product" }] }"#).unwrap();
        let spaces = workspaces(dir.path()).await;
        let first = spaces.open(&definition, None).await.unwrap();

        std::fs::write(&definition, r#"{ folders: [{ path: "replacement" }] }"#).unwrap();
        let moved = spaces.open(&definition, None).await.unwrap();

        assert_eq!(moved.id, first.id);
        assert_eq!(
            moved.root,
            dir.path()
                .join("replacement")
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn load_collapses_a_folder_and_workspace_file_in_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let definition = dir.path().join("suite.code-workspace");
        std::fs::write(&definition, r#"{ folders: [{ path: "." }] }"#).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = definition.canonicalize().unwrap();
        let config = Arc::new(RwLock::new(Config {
            workspace_roots: vec![crate::config::WorkspaceRootEntry {
                handle: "r_root".into(),
                root: root.clone(),
            }],
            workspaces: vec![
                WorkspaceEntry {
                    id: "w_folderaaaaaaaa".into(),
                    name: "release-beta".into(),
                    root: root.clone(),
                    folders: vec![WorkspaceFolderEntry {
                        name: "release-beta".into(),
                        root: root.clone(),
                        root_handle: "r_root".into(),
                    }],
                    workspace_file: None,
                    removed: false,
                    is_git_repo: false,
                },
                WorkspaceEntry {
                    id: "w_filebbbbbbbbbb".into(),
                    name: "suite".into(),
                    root: root.clone(),
                    folders: vec![WorkspaceFolderEntry {
                        name: "release-beta".into(),
                        root,
                        root_handle: "r_root".into(),
                    }],
                    workspace_file: Some(file),
                    removed: false,
                    is_git_repo: false,
                },
            ],
            ..Config::default()
        }));
        let config_path = dir.path().join("config.json");
        let spaces = Workspaces::new(
            config.clone(),
            config_path.clone(),
            WorkspaceHomes::default(),
        );
        let changes = spaces.projection.subscribe();
        crate::config::fail_next_private_save(&config_path);
        spaces.load().await;
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 2);
        assert!(spaces.homes.root("w_folderaaaaaaaa").is_ok());
        assert_eq!(config.read().await.workspace_catalog_revision, 0);
        assert!(!changes.has_changed().unwrap());

        spaces.load().await;
        assert!(spaces.homes.root("w_folderaaaaaaaa").is_err());
        assert!(changes.has_changed().unwrap());
        let listed = spaces.confirmed_list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "w_filebbbbbbbbbb");
    }

    #[tokio::test]
    async fn a_code_workspace_rejects_remote_uri_roots() {
        let dir = tempfile::tempdir().unwrap();
        let definition = dir.path().join("remote.code-workspace");
        std::fs::write(
            &definition,
            r#"{ folders: [{ uri: "vscode-remote://ssh-remote+host/project" }] }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        let error = spaces.open(&definition, None).await.unwrap_err();
        assert!(error.to_string().contains("local path entries only"));
        assert!(spaces.confirmed_list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn configured_labels_do_not_participate_in_root_identity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("one")).unwrap();
        std::fs::create_dir(dir.path().join("two")).unwrap();
        let definition = dir.path().join("labels.code-workspace");
        std::fs::write(
            &definition,
            r#"{ folders: [
              { name: "Root", path: "one" },
              { name: "Root", path: "two" },
            ] }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        let opened = spaces.open(&definition, None).await.unwrap();
        assert_eq!(opened.folders[0].name, "Root");
        assert_eq!(opened.folders[1].name, "Root");
        assert_ne!(opened.folders[0].root_handle, opened.folders[1].root_handle);

        let duplicate = dir.path().join("duplicate.code-workspace");
        std::fs::write(
            &duplicate,
            r#"{ folders: [{ path: "one" }, { path: "./one" }] }"#,
        )
        .unwrap();
        let error = spaces.open(&duplicate, None).await.unwrap_err();
        assert!(error.to_string().contains("same folder more than once"));
    }

    #[tokio::test]
    async fn changing_a_workspace_folder_label_does_not_change_resource_paths() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let definition = dir.path().join("labels.code-workspace");
        std::fs::write(
            &definition,
            r#"{ folders: [{ name: "Frontend", path: "project" }] }"#,
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;
        let first = spaces.open(&definition, None).await.unwrap();
        let handle = first.folders[0].root_handle.clone();

        std::fs::write(
            &definition,
            r#"{ folders: [{ name: "Web UI", path: "project" }] }"#,
        )
        .unwrap();
        let reopened = spaces.open(&definition, None).await.unwrap();

        assert_eq!(reopened.id, first.id);
        assert_eq!(reopened.folders[0].name, "Web UI");
        assert_eq!(reopened.folders[0].root_handle, handle);
        assert!(spaces
            .resolve(&reopened.id, &format!("{handle}/nested/file.txt"))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn a_code_workspace_rejects_more_than_the_small_root_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = Vec::new();
        for index in 0..=MAX_WORKSPACE_FOLDERS {
            let name = format!("root-{index}");
            std::fs::create_dir(dir.path().join(&name)).unwrap();
            folders.push(serde_json::json!({ "path": name }));
        }
        let definition = dir.path().join("too-many.code-workspace");
        std::fs::write(
            &definition,
            serde_json::to_vec(&serde_json::json!({ "folders": folders })).unwrap(),
        )
        .unwrap();
        let spaces = workspaces(dir.path()).await;

        let error = spaces.open(&definition, None).await.unwrap_err();
        assert!(error.to_string().contains("above the 32 folder limit"));
        assert!(spaces.confirmed_list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_machine_that_has_never_been_used_still_has_somewhere_to_work() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let root = dir.path().join("GeneHub");

        let created = spaces.ensure_default(&root).await.unwrap();
        assert!(root.is_dir(), "the folder is made, not just named");
        assert_eq!(created.name, "GeneHub");
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);

        // Restarting must not add a second one.
        let again = spaces.ensure_default(&root).await.unwrap();
        assert_eq!(again.id, created.id);
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_user_with_their_own_project_is_not_given_a_default_one() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let mine = spaces.open(&project, None).await.unwrap();

        let root = dir.path().join("GeneHub");
        assert_eq!(spaces.ensure_default(&root).await.unwrap().id, mine.id);
        assert!(!root.exists(), "nothing is created behind the user's back");
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unknown_workspace_id_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        assert!(spaces.get("nope").await.is_err());
    }

    #[tokio::test]
    async fn a_workspace_name_is_trimmed_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let spaces = Workspaces::new(
            config.clone(),
            dir.path().join("config.json"),
            WorkspaceHomes::default(),
        );
        let opened = spaces.open(&project, None).await.unwrap();

        let renamed = spaces.rename(&opened.id, "  我的项目  ").await.unwrap();

        assert_eq!(renamed.name, "我的项目");
        assert_eq!(spaces.confirmed_list().await.unwrap()[0].name, "我的项目");
        assert_eq!(config.read().await.workspaces[0].name, "我的项目");
        let saved = Config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(saved.workspaces[0].name, "我的项目");
    }

    #[tokio::test]
    async fn a_workspace_cannot_be_renamed_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(dir.path(), None).await.unwrap();

        assert!(spaces.rename(&opened.id, "   ").await.is_err());
        assert_eq!(spaces.confirmed_list().await.unwrap()[0].name, opened.name);
    }

    #[tokio::test]
    async fn removing_a_workspace_retains_files_history_and_identity_for_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let session = project.join(".genethub/sessions/s_1/meta.json");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, "conversation stays here").unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let config_path = dir.path().join("config.json");
        let spaces = Workspaces::new(
            config.clone(),
            config_path.clone(),
            WorkspaceHomes::default(),
        );
        let opened = spaces.open(&project, None).await.unwrap();
        let prior = spaces.catalog_after(None).await.unwrap().unwrap();
        spaces
            .remove_planned(&opened.id, &spaces.removal_plan(&opened.id).await.unwrap())
            .await
            .unwrap();
        assert!(spaces.confirmed_list().await.unwrap().is_empty());
        let after = spaces.catalog_after(None).await.unwrap().unwrap();
        assert!(after.batch(None, None).ops.is_empty());
        assert_eq!(
            after.batch(Some(&prior), None).ops,
            vec![genehub_proto::SyncOp::Remove {
                key: opened.id.clone()
            }]
        );
        assert!(spaces.get(&opened.id).await.is_err());
        assert_eq!(
            std::fs::read_to_string(&session).unwrap(),
            "conversation stays here"
        );
        assert!(Config::load(&config_path).unwrap().workspaces[0].removed);

        let reopened = spaces.open(&project, None).await.unwrap();
        assert_eq!(reopened.id, opened.id);
        assert_eq!(spaces.confirmed_list().await.unwrap().len(), 1);
        assert!(!config.read().await.workspaces[0].removed);
    }

    #[tokio::test]
    async fn a_removed_last_workspace_does_not_recreate_the_default_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&project, None).await.unwrap();
        spaces
            .remove_planned(&opened.id, &spaces.removal_plan(&opened.id).await.unwrap())
            .await
            .unwrap();

        let default = dir.path().join("GeneHub");
        let retained = spaces.ensure_default(&default).await.unwrap();
        assert_eq!(retained.id, opened.id);
        assert!(!default.exists());
        assert!(spaces.confirmed_list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_hub_catalog_contains_no_local_paths_and_has_a_stable_order() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first-secret-path");
        let second = dir.path().join("second-secret-path");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let config = Arc::new(RwLock::new(Config {
            workspace_catalog_generation: "wcg_test".into(),
            ..Config::default()
        }));
        let spaces = Workspaces::new(
            config,
            dir.path().join("config.json"),
            WorkspaceHomes::default(),
        );
        spaces.open(&second, Some("Second".into())).await.unwrap();
        spaces.open(&first, Some("First".into())).await.unwrap();

        let catalog = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(catalog.generation, "wcg_test");
        assert_eq!(catalog.revision, 2);
        let legacy = catalog.legacy_upload(None);
        let entries = legacy["workspaces"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0]["localWorkspaceId"].as_str() < entries[1]["localWorkspaceId"].as_str());
        for wire in [
            legacy.to_string(),
            serde_json::to_string(&catalog.batch(None, None)).unwrap(),
        ] {
            assert!(!wire.contains("secret-path"));
            assert!(!wire.contains("root"));
        }
    }

    #[tokio::test]
    async fn one_unsafe_local_name_cannot_block_the_complete_hub_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config = Arc::new(RwLock::new(Config {
            workspace_catalog_generation: "wcg_test".into(),
            workspace_roots: vec![crate::config::WorkspaceRootEntry {
                handle: "r_project".into(),
                root: project.clone(),
            }],
            workspaces: vec![WorkspaceEntry {
                id: "w_unsafe12345678".into(),
                name: "  looks-safe\u{202e}but-is-not  ".into(),
                root: project.clone(),
                folders: vec![WorkspaceFolderEntry {
                    name: "project".into(),
                    root: project,
                    root_handle: "r_project".into(),
                }],
                workspace_file: None,
                removed: false,
                is_git_repo: false,
            }],
            ..Config::default()
        }));
        let spaces = Workspaces::new(
            config,
            dir.path().join("config.json"),
            WorkspaceHomes::default(),
        );
        spaces.load().await;

        let catalog = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(
            catalog.rows.values().next().unwrap()["reportedName"],
            "Workspace · 12345678"
        );
        for name in [
            "/private/project",
            r"C:\Users\owner",
            "file:///private/project",
        ] {
            spaces.rename("w_unsafe12345678", name).await.unwrap();
            let catalog = spaces.catalog_after(None).await.unwrap().unwrap();
            assert_eq!(
                catalog.rows.values().next().unwrap()["reportedName"],
                "Workspace · 12345678"
            );
        }
    }

    #[tokio::test]
    async fn catalog_revision_changes_only_when_the_catalog_changes() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&project, None).await.unwrap();
        let first = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(first.revision, 1);
        assert_eq!(spaces.confirmed_list().await.unwrap()[0].name, "project");
        spaces.open(&project, None).await.unwrap();
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
        spaces.rename(&opened.id, "project").await.unwrap();
        assert_eq!(
            spaces.catalog_after(None).await.unwrap().unwrap().revision,
            1
        );
        spaces.rename(&opened.id, "renamed").await.unwrap();
        let current = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(current.revision, 2);
        assert_eq!(
            current.rows.values().next().unwrap()["reportedName"],
            "renamed"
        );
        assert_eq!(spaces.confirmed_list().await.unwrap()[0].name, "renamed");
        assert!(spaces
            .catalog_after(Some((&current.generation, current.revision)))
            .await
            .unwrap()
            .is_none());
        assert!(spaces
            .catalog_after(Some(("other-generation", current.revision)))
            .await
            .unwrap()
            .is_some());

        let definition = dir.path().join("suite.code-workspace");
        for folder in ["one", "two", "three"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        std::fs::write(&definition, r#"{ folders: [{ path: "one" }] }"#).unwrap();
        let suite = spaces.open(&definition, None).await.unwrap();
        let registered = spaces.catalog_after(None).await.unwrap().unwrap();
        std::fs::write(&definition, r#"{ folders: [{ path: "two" }] }"#).unwrap();
        let refreshed = spaces.open(&definition, None).await.unwrap();
        assert_eq!(refreshed.id, suite.id);
        assert_eq!(refreshed.folders[0].name, "two");
        assert!(spaces
            .catalog_after(Some((&registered.generation, registered.revision)))
            .await
            .unwrap()
            .is_none());
        let expanded = spaces
            .add_root(&suite.id, &dir.path().join("three"))
            .await
            .unwrap();
        assert_eq!(expanded.folders.len(), 2);
        let latest = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(latest.revision, registered.revision + 1);
        spaces
            .add_root(&suite.id, &dir.path().join("three"))
            .await
            .unwrap();
        assert!(spaces
            .catalog_after(Some((&latest.generation, latest.revision)))
            .await
            .unwrap()
            .is_none());

        let discovered = dir.path().join("spaces");
        write_verified_pipe_space(dir.path(), &discovered.join("alpha"));
        write_verified_pipe_space(dir.path(), &discovered.join("beta"));
        assert_eq!(spaces.scan_spaces(&discovered, true).await.opened, 2);
        let after = spaces.catalog_after(None).await.unwrap().unwrap();
        assert_eq!(after.revision, latest.revision + 1);
        assert_eq!(after.batch(Some(&latest), None).ops.len(), 2);
        assert_eq!(
            Config::load(&dir.path().join("config.json"))
                .unwrap()
                .workspace_catalog_revision,
            after.revision
        );
    }

    #[tokio::test]
    async fn renaming_one_workspace_reuses_the_other_projected_and_encoded_rows() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let mut ids = Vec::new();
        for name in ["alpha", "bravo", "charlie"] {
            let project = dir.path().join(name);
            std::fs::create_dir(&project).unwrap();
            ids.push(spaces.open(&project, None).await.unwrap().id);
        }
        let [alpha, bravo, charlie] = ids.as_slice() else {
            unreachable!();
        };
        let before = spaces.summary_objects().await.unwrap();
        let projected_row = |id: &str| spaces.rows.lock().unwrap()[id].clone();
        let untouched = [alpha, charlie].map(|id| (id, projected_row(id)));
        spaces.rename(bravo, "zulu").await.unwrap();
        let after = spaces.summary_objects().await.unwrap();
        let key = |id: &str| serde_json::to_string(&["workspace", id]).unwrap();
        fn body<'a>(snapshot: &'a Snapshot, id: &str) -> &'a serde_json::Value {
            snapshot
                .values()
                .find(|row| row["workspace"]["id"] == id)
                .unwrap()
        }
        for (id, row) in untouched {
            assert!(Arc::ptr_eq(&row, &projected_row(id)));
            assert!(std::ptr::eq(body(&before, id), body(&after, id)));
        }
        let changes = after.changes_from(Some(&before));
        let [genehub_proto::SyncOp::Put { key: changed, .. }] = changes.as_slice() else {
            panic!("expected one changed workspace row");
        };
        assert_eq!(*changed, key(bravo));
        let row = after
            .value::<CatalogWorkspaceRow>(&key(bravo))
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace.name, "zulu");
        assert_ne!(
            body(&before, bravo)["version"],
            body(&after, bravo)["version"]
        );
        assert_eq!(
            spaces
                .confirmed_list()
                .await
                .unwrap()
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "charlie", "zulu"]
        );

        let alpha_root = dir.path().join("alpha");
        let discovery = dir.path().join("spaces");
        std::fs::create_dir(&discovery).unwrap();
        std::fs::write(
            alpha_root.join(crate::space_descriptor::FILE),
            r#"{"members":[{"machineId":"peer","workspaceId":"remote"}]}"#,
        )
        .unwrap();
        spaces.scan_spaces(&discovery, true).await;
        spaces.reconcile_visible_summary().await.unwrap();
        let descriptor = spaces.summary_objects().await.unwrap();
        let row = descriptor
            .value::<CatalogWorkspaceRow>(&key(alpha))
            .unwrap()
            .unwrap();
        let members = row.workspace.agent_space.unwrap().members.unwrap();
        assert_eq!(members[0].workspace_id, "remote");
        assert!(std::ptr::eq(
            body(&after, charlie),
            body(&descriptor, charlie)
        ));

        write_termination(&alpha_root, Some(123)).unwrap();
        spaces.scan_spaces(&discovery, true).await;
        assert_eq!(
            spaces.confirmed_list().await.unwrap()[0].terminated_at_ms,
            Some(123)
        );
        let terminated = spaces.summary_objects().await.unwrap();
        let row = terminated
            .value::<CatalogWorkspaceRow>(&key(alpha))
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace.terminated_at_ms, Some(123));
        assert!(std::ptr::eq(
            body(&descriptor, charlie),
            body(&terminated, charlie)
        ));

        spaces
            .remove_planned(bravo, &spaces.removal_plan(bravo).await.unwrap())
            .await
            .unwrap();
        assert!(!spaces.rows.lock().unwrap().contains_key(bravo));
        assert!(spaces
            .summary_objects()
            .await
            .unwrap()
            .value::<CatalogWorkspaceRow>(&key(bravo))
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn external_preview_facts_publish_once_without_changing_hub_revision() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let spaces = workspaces(dir.path()).await;
        let opened = spaces.open(&project, None).await.unwrap();
        let key = serde_json::to_string(&["workspace", &opened.id]).unwrap();
        let opening = spaces.summary_objects().await.unwrap();
        let hub = spaces.catalog_after(None).await.unwrap().unwrap();
        let revision = spaces.projection.revision();
        let mut changes = spaces.projection.subscribe();
        assert_eq!(spaces.confirmed_list().await.unwrap()[0].id, opened.id);
        spaces.reconcile_visible_summary().await.unwrap();
        assert!(!changes.has_changed().unwrap());
        assert!(Arc::ptr_eq(
            &opening,
            &spaces.summary_objects().await.unwrap()
        ));

        let entries = project.join(PREVIEW_ENTRIES_FILE);
        std::fs::create_dir_all(entries.parent().unwrap()).unwrap();
        std::fs::write(&entries, r#"{"entries":["#).unwrap();
        assert!(spaces.confirmed_list().await.unwrap()[0]
            .preview_entries
            .is_none());
        std::fs::write(
            &entries,
            r#"{"entries":[{"id":"doc","title":"Doc","entry":"doc.md"}]}"#,
        )
        .unwrap();
        spaces.reconcile_visible_summary().await.unwrap();
        assert!(
            !changes.has_changed().unwrap(),
            "pin target is still absent"
        );
        std::fs::write(project.join("doc.md"), "preview target").unwrap();
        let listed = spaces.confirmed_list().await.unwrap();
        assert_eq!(listed[0].preview_entries.as_ref().unwrap()[0].id, "doc");
        assert_eq!(*changes.borrow_and_update(), revision + 1);
        let snapshot = spaces.summary_objects().await.unwrap();
        let row = snapshot
            .value::<CatalogWorkspaceRow>(&key)
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace.preview_entries.unwrap()[0].id, "doc");
        assert!(spaces
            .catalog_after(Some((&hub.generation, hub.revision)))
            .await
            .unwrap()
            .is_none());

        spaces.reconcile_visible_summary().await.unwrap();
        assert!(!changes.has_changed().unwrap());

        std::fs::write(&entries, r#"{"entries":[{"id":"#).unwrap();
        assert_eq!(
            spaces.confirmed_list().await.unwrap()[0]
                .preview_entries
                .as_ref()
                .unwrap()[0]
                .id,
            "doc"
        );
        spaces.reconcile_visible_summary().await.unwrap();
        assert!(!changes.has_changed().unwrap());
        assert!(Arc::ptr_eq(
            &snapshot,
            &spaces.summary_objects().await.unwrap()
        ));

        std::fs::write(
            &entries,
            r#"{"entries":[{"id":"updated","title":"Updated","entry":"doc.md"}]}"#,
        )
        .unwrap();
        spaces.reconcile_visible_summary().await.unwrap();
        assert_eq!(*changes.borrow_and_update(), revision + 2);
        let snapshot = spaces.summary_objects().await.unwrap();
        let row = snapshot
            .value::<CatalogWorkspaceRow>(&key)
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace.preview_entries.unwrap()[0].id, "updated");

        std::fs::remove_file(&entries).unwrap();
        spaces.reconcile_visible_summary().await.unwrap();
        assert_eq!(*changes.borrow_and_update(), revision + 3);
        let snapshot = spaces.summary_objects().await.unwrap();
        let row = snapshot
            .value::<CatalogWorkspaceRow>(&key)
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace.preview_entries, None);

        std::fs::write(
            &entries,
            r#"{"entries":[{"id":"doc","title":"Doc","entry":"doc.md"}]}"#,
        )
        .unwrap();
        assert!(spaces.confirmed_list().await.unwrap()[0]
            .preview_entries
            .is_some());
        std::fs::write(&entries, r#"{"entries":[]}"#).unwrap();
        assert!(spaces.confirmed_list().await.unwrap()[0]
            .preview_entries
            .is_none());

        std::fs::write(
            &entries,
            r#"{"entries":[{"id":"doc","title":"Doc","entry":"doc.md"}]}"#,
        )
        .unwrap();
        assert!(spaces.confirmed_list().await.unwrap()[0]
            .preview_entries
            .is_some());
        std::fs::remove_file(project.join("doc.md")).unwrap();
        spaces.reconcile_visible_summary().await.unwrap();
        assert!(spaces.confirmed_list().await.unwrap()[0]
            .preview_entries
            .is_none());
    }

    /// Opens the named directories as verified AgentSpaces and returns their
    /// workspace ids in the order given.
    async fn open_verified(dir: &Path, names: &[&str]) -> (Workspaces, Vec<String>) {
        let project = dir.join(names[0]);
        write_verified_pipe_space(&project, &project);
        for name in &names[1..] {
            write_verified_pipe_space(&project, &project.join("spaces").join(name));
        }
        let spaces = workspaces(dir).await;
        let mut ids = Vec::new();
        ids.push(spaces.open(&project, None).await.unwrap().id);
        for name in &names[1..] {
            ids.push(
                spaces
                    .open(&project.join("spaces").join(name), None)
                    .await
                    .unwrap()
                    .id,
            );
        }
        (spaces, ids)
    }

    /// Mounts one enabled component at whatever revision the Space is on.
    /// Tests that care about the compare-and-set call the RPC surface
    /// directly with an explicit revision instead.
    async fn mount(
        spaces: &Workspaces,
        workspace_id: &str,
        component_id: &str,
        role: Option<&str>,
    ) -> Result<WorkspaceInfo> {
        let revision = spaces.agent_space(workspace_id).await.revision;
        spaces
            .configure_agent_space(
                workspace_id,
                revision,
                &AgentSpaceOperation::SetComponent {
                    component_id: component_id.into(),
                    enabled: true,
                    role: role.map(str::to_string),
                },
                None,
                std::future::ready(Ok(())),
            )
            .await
    }

    async fn attach(
        spaces: &Workspaces,
        workspace_id: &str,
        parent: &str,
    ) -> Result<WorkspaceInfo> {
        let revision = spaces.agent_space(workspace_id).await.revision;
        spaces
            .configure_agent_space(
                workspace_id,
                revision,
                &AgentSpaceOperation::SetParent {
                    parent_workspace_id: Some(parent.to_string()),
                },
                None,
                std::future::ready(Ok(())),
            )
            .await
    }

    async fn set_lifecycle(
        spaces: &Workspaces,
        workspace_id: &str,
        lifecycle: &str,
    ) -> Result<WorkspaceInfo> {
        let revision = spaces.agent_space(workspace_id).await.revision;
        spaces
            .configure_agent_space(
                workspace_id,
                revision,
                &AgentSpaceOperation::SetLifecycle {
                    lifecycle: lifecycle.into(),
                },
                None,
                std::future::ready(Ok(())),
            )
            .await
    }

    #[tokio::test]
    async fn project_and_reusable_executor_are_registered_as_mounted_components() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project", "executor"]).await;
        let (project, executor) = (ids[0].clone(), ids[1].clone());

        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        attach(&spaces, &executor, &project).await.unwrap();
        mount(
            &spaces,
            &executor,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        set_lifecycle(&spaces, &executor, "pooled").await.unwrap();

        let listed = spaces.confirmed_list().await.unwrap();
        let find = |id: &str| {
            listed
                .iter()
                .find(|workspace| workspace.id == id)
                .unwrap()
                .clone()
        };
        let project_space = find(&project).agent_space.unwrap();
        assert!(project_space.parent_workspace_id.is_none());
        assert_eq!(
            project_space
                .components
                .iter()
                .map(|component| component.component_id.as_str())
                .collect::<Vec<_>>(),
            vec![crate::agent_space::COMPONENT_EXECUTOR]
        );

        let executor_space = find(&executor).agent_space.unwrap();
        assert_eq!(
            executor_space.parent_workspace_id.as_deref(),
            Some(project.as_str())
        );
        assert_eq!(executor_space.lifecycle, "pooled");
        assert_eq!(
            executor_space.revision, 3,
            "attach, mount and lifecycle each advance the one registration revision"
        );

        assert_eq!(
            spaces.project_root(&project).await.unwrap(),
            project,
            "the project root resolves to itself"
        );
        assert_eq!(
            spaces.project_root(&executor).await.unwrap(),
            project,
            "a child resolves through its owning project"
        );
    }

    #[tokio::test]
    async fn one_space_can_carry_the_executor_and_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project"]).await;
        let project = ids[0].clone();

        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        let info = mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_WORKER,
            Some("planner"),
        )
        .await
        .unwrap();

        assert_eq!(info.agent_space.as_ref().unwrap().components.len(), 2);
        assert_eq!(
            spaces.project_root(&project).await.unwrap(),
            project,
            "mounting the executor component preserves project ownership"
        );
    }

    #[tokio::test]
    async fn termination_lives_in_the_project_and_covers_its_team_in_every_channel() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project", "member", "late"]).await;
        let (project, member, late) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        attach(&spaces, &member, &project).await.unwrap();
        let other = dir.path().join("other");
        write_verified_pipe_space(&other, &other);
        let bystander = spaces.open(&other, None).await.unwrap().id;
        let mut team = vec![project.clone(), member.clone()];
        team.sort();
        let config_path = dir.path().join("config.json");
        let registry = std::fs::read(&config_path).unwrap();
        let project_root = dir.path().join("project");
        let channel_dir = tempfile::tempdir().unwrap();
        let channel = workspaces(channel_dir.path()).await;
        let seen = channel.open(&project_root, None).await.unwrap();
        assert!(seen.terminated_at_ms.is_none());

        assert_eq!(spaces.set_terminated(&project, true).await.unwrap(), team);
        assert!(project_root.join(".genethub/terminated.json").is_file());
        assert!(project_root.join(".genethub/.gitignore").is_file());
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            registry,
            "termination rewrote the registry"
        );
        attach(&spaces, &late, &project).await.unwrap();
        let listed = spaces.confirmed_list().await.unwrap();
        let at = |id: &str| listed.iter().find(|w| w.id == id).unwrap().terminated_at_ms;
        assert!(at(&project).is_some() && at(&member).is_some() && at(&late).is_some());
        assert!(at(&bystander).is_none());
        assert_eq!(
            spaces.terminated_by(&late).await.as_deref(),
            Some(project.as_str())
        );

        let refused = spaces.set_terminated(&member, false).await.unwrap_err();
        assert!(refused.to_string().contains(&project), "{refused:#}");

        assert_eq!(channel.terminated_by(&seen.id).await, Some(seen.id.clone()));
        let channel_spaces = channel_dir.path().join("spaces");
        assert_eq!(
            channel.scan_spaces(&channel_spaces, true).await.terminated,
            vec![seen.id.clone()],
            "another channel did not stop what was terminated elsewhere"
        );
        assert!(channel
            .scan_spaces(&channel_spaces, true)
            .await
            .terminated
            .is_empty());
        let listed = channel.confirmed_list().await.unwrap();
        assert!(listed
            .iter()
            .any(|w| w.id == seen.id && w.terminated_at_ms.is_some()));
        let latecomer_dir = tempfile::tempdir().unwrap();
        let latecomer = workspaces(latecomer_dir.path()).await;
        let opened = latecomer.open(&project_root, None).await.unwrap();
        assert!(opened.terminated_at_ms.is_some());
        assert_eq!(
            latecomer
                .scan_spaces(&latecomer_dir.path().join("spaces"), true)
                .await
                .terminated,
            vec![opened.id.clone()],
            "opening the project hid a termination from the pass that stops it"
        );

        let reloaded = Workspaces::new(
            Arc::new(RwLock::new(Config::load(&config_path).unwrap())),
            config_path,
            WorkspaceHomes::default(),
        );
        reloaded.load().await;
        assert_eq!(
            reloaded.terminated_by(&member).await.as_deref(),
            Some(project.as_str())
        );
        assert_eq!(reloaded.terminated_by(&bystander).await, None);

        let member_root = dir.path().join("project").join("spaces").join("member");
        spaces
            .remove_planned(&member, &spaces.removal_plan(&member).await.unwrap())
            .await
            .unwrap();
        let reopened = spaces.open(&member_root, None).await.unwrap();
        assert_eq!(reopened.id, member);
        assert!(reopened.terminated_at_ms.is_some());

        spaces
            .remove_planned(&project, &spaces.removal_plan(&project).await.unwrap())
            .await
            .unwrap();
        let reopened = spaces.open(&project_root, None).await.unwrap();
        assert_eq!(reopened.id, project);
        assert!(reopened.terminated_at_ms.is_some());

        spaces.set_terminated(&project, false).await.unwrap();
        for id in [&project, &member, &late] {
            assert_eq!(spaces.terminated_by(id).await, None);
        }
        assert_eq!(channel.terminated_by(&seen.id).await, None);
        assert!(!project_root.join(".genethub/terminated.json").exists());
    }

    #[tokio::test]
    async fn an_old_marker_scan_cannot_undo_a_confirmed_termination_or_resume() {
        use crate::config::tests::file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let workspaces = workspaces(data.path()).await;
        let project = workspaces.open(&root, None).await.unwrap();

        let before_stop = workspaces.projection.revision();
        let running = workspaces.termination_markers();
        let marker = termination_marker(&root);
        fail_next_file_replace_at(&marker, Step::BeforeReplace);
        assert!(workspaces.set_terminated(&project.id, true).await.is_err());
        assert_eq!(read_termination(&root), None);
        assert_eq!(workspaces.projection.revision(), before_stop);
        assert!(Arc::ptr_eq(&workspaces.termination_markers(), &running));

        fail_next_file_replace_at(&marker, Step::Replaced);
        workspaces.set_terminated(&project.id, true).await.unwrap();
        assert_eq!(workspaces.projection.revision(), before_stop + 1);
        let stopped = workspaces.termination_markers();
        workspaces.set_terminated(&project.id, true).await.unwrap();
        assert_eq!(workspaces.projection.revision(), before_stop + 1);
        assert!(Arc::ptr_eq(&workspaces.termination_markers(), &stopped));
        assert!(workspaces
            .confirm_termination_scan(before_stop, HashMap::new())
            .is_empty());
        let at = workspaces.confirmed_list().await.unwrap()[0]
            .terminated_at_ms
            .unwrap();

        let before_resume = workspaces.projection.revision();
        fail_next_file_replace_at(&marker, Step::BeforeReplace);
        assert!(workspaces.set_terminated(&project.id, false).await.is_err());
        assert_eq!(read_termination(&root), Some(at));
        assert_eq!(workspaces.projection.revision(), before_resume);
        assert!(Arc::ptr_eq(&workspaces.termination_markers(), &stopped));
        assert!(workspaces.hook_roster().await.is_empty());

        fail_next_file_replace_at(&marker, Step::Replaced);
        workspaces.set_terminated(&project.id, false).await.unwrap();
        workspaces.set_terminated(&project.id, false).await.unwrap();
        assert_eq!(read_termination(&root), None);
        assert_eq!(workspaces.hook_roster().await.len(), 1);
        assert_eq!(workspaces.projection.revision(), before_resume + 1);
        assert!(running.is_empty() && workspaces.termination_markers().is_empty());
        assert_eq!(stopped.get(&root), Some(&at));
        assert!(workspaces
            .confirm_termination_scan(before_resume, HashMap::from([(root.clone(), at)]))
            .is_empty());
        assert_eq!(
            workspaces.confirmed_list().await.unwrap()[0].terminated_at_ms,
            None
        );

        let before_external_stop = workspaces.projection.revision();
        write_termination(&root, Some(at)).unwrap();
        let observed = HashMap::from([(root.clone(), at)]);
        assert_eq!(
            workspaces.confirm_termination_scan(before_external_stop, observed.clone()),
            HashSet::from([root])
        );
        let confirmed = workspaces.projection.revision();
        assert_eq!(confirmed, before_external_stop + 1);
        assert_eq!(
            workspaces.confirmed_list().await.unwrap()[0].terminated_at_ms,
            Some(at)
        );
        assert!(workspaces
            .confirm_termination_scan(confirmed, observed)
            .is_empty());
        assert_eq!(workspaces.projection.revision(), confirmed);
    }

    #[tokio::test]
    async fn termination_refuses_what_it_cannot_mark_and_trusts_any_marker() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = workspaces(dir.path()).await;
        let gone = dir.path().join("gone");
        write_verified_pipe_space(&gone, &gone);
        let id = spaces.open(&gone, None).await.unwrap().id;
        std::fs::remove_dir_all(&gone).unwrap();
        let refused = spaces.set_terminated(&id, true).await.unwrap_err();
        assert!(refused.to_string().contains("不存在"), "{refused:#}");
        assert!(!gone.exists(), "terminating recreated a deleted project");

        let admin = dir.path().join("spaces").join("admin");
        write_verified_pipe_space(&admin, &admin);
        let admin_id = spaces.open(&admin, None).await.unwrap().id;
        #[cfg(unix)]
        let spaces = {
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
            let mut spaces = spaces;
            spaces.config_path = alias.join("config.json");
            spaces
        };
        assert!(spaces.set_terminated(&admin_id, true).await.is_err());
        assert_eq!(read_termination(&admin), None);

        let damaged = dir.path().join("damaged");
        std::fs::create_dir_all(damaged.join(".genethub")).unwrap();
        std::fs::write(damaged.join(".genethub/terminated.json"), "not json").unwrap();
        assert_eq!(read_termination(&damaged), Some(0));
    }

    #[tokio::test]
    async fn a_subteam_owns_its_own_workers_and_the_project_cannot_reach_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project", "team", "coder"]).await;
        let (project, team, coder) = (ids[0].clone(), ids[1].clone(), ids[2].clone());

        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        attach(&spaces, &team, &project).await.unwrap();
        mount(
            &spaces,
            &team,
            crate::agent_space::COMPONENT_WORKER,
            Some("coder"),
        )
        .await
        .unwrap();
        mount(&spaces, &team, crate::agent_space::COMPONENT_EXECUTOR, None)
            .await
            .unwrap();
        attach(&spaces, &coder, &team).await.unwrap();
        mount(
            &spaces,
            &coder,
            crate::agent_space::COMPONENT_WORKER,
            Some("coder"),
        )
        .await
        .unwrap();

        assert_eq!(
            spaces
                .schedulable_children(&project)
                .await
                .unwrap()
                .iter()
                .map(|space| space.id.clone())
                .collect::<Vec<_>>(),
            vec![team.clone()],
            "the project sees the subteam itself, never the subteam's Workers"
        );
        assert_eq!(
            spaces
                .schedulable_children(&team)
                .await
                .unwrap()
                .iter()
                .map(|space| space.id.clone())
                .collect::<Vec<_>>(),
            vec![coder.clone()]
        );
        let error = spaces.schedulable_children(&coder).await.unwrap_err();
        assert!(
            error.to_string().contains("enabled executor component"),
            "a Worker cannot enumerate anything: {error}"
        );
    }

    #[tokio::test]
    async fn structure_alone_never_grants_the_right_to_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project", "coder"]).await;
        let (project, coder) = (ids[0].clone(), ids[1].clone());

        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_WORKER,
            Some("planner"),
        )
        .await
        .unwrap();
        attach(&spaces, &coder, &project).await.unwrap();
        mount(
            &spaces,
            &coder,
            crate::agent_space::COMPONENT_WORKER,
            Some("coder"),
        )
        .await
        .unwrap();

        let error = spaces.schedulable_children(&project).await.unwrap_err();
        assert!(
            error.to_string().contains("enabled executor component"),
            "being the parent is ownership, not permission to command: {error}"
        );
    }

    #[tokio::test]
    async fn configuration_requires_the_revision_the_caller_read() {
        let dir = tempfile::tempdir().unwrap();
        let (spaces, ids) = open_verified(dir.path(), &["project"]).await;
        let project = ids[0].clone();

        mount(
            &spaces,
            &project,
            crate::agent_space::COMPONENT_EXECUTOR,
            None,
        )
        .await
        .unwrap();
        let error = spaces
            .configure_agent_space(
                &project,
                0,
                &AgentSpaceOperation::SetComponent {
                    component_id: crate::agent_space::COMPONENT_EXECUTOR.into(),
                    enabled: true,
                    role: None,
                },
                None,
                std::future::ready(Ok(())),
            )
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("is at revision 1, not 0"),
            "a caller working from a stale read is told so: {error}"
        );
        assert_eq!(
            spaces.agent_space(&project).await.components.len(),
            1,
            "the refused call left nothing behind"
        );
    }

    #[tokio::test]
    async fn an_unregistered_folder_reports_a_revision_zero_registration() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let spaces = workspaces(dir.path()).await;
        let plain = spaces.open(&plain, None).await.unwrap();

        let space = spaces.agent_space(&plain.id).await;
        assert_eq!(space.revision, 0);
        assert!(space.components.is_empty());
        assert!(
            plain.agent_space.is_none(),
            "an ordinary folder stays a neutral filesystem fact on the wire"
        );
    }
}
