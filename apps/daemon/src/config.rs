//! Configuration and the on-disk layout.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

// The on-disk layout and its owner-only hardening live in the native front door:
// `genet daemon start|stop|status` creates and inspects the very same files this
// daemon writes, and two definitions of that layout would be two products
// sharing a name (`docs/cli-thin-forwarder.md` §6). What stays here is the
// `Config` that only the guest reads, plus these names, because layout and
// settings are answered together everywhere this crate asks.
pub use genet_frontdoor::paths::{home_dir, Paths};
#[cfg(windows)]
pub(crate) use genet_frontdoor::perms::windows_acl;
pub(crate) use genet_frontdoor::perms::{
    ensure_real_directory, reject_link_or_reparse, replace_private, restrict_dir_to_owner,
    sensitive_metadata,
};
pub use genet_frontdoor::perms::{open_append, restrict_to_owner};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// 0 asks the OS for a free port, which is the normal case: the chosen port
    /// is published through `endpoint.json` rather than being agreed in advance.
    pub port: u16,
    /// Off by default. Listening beyond loopback is a decision the user makes,
    /// not something that happens because they installed the app.
    pub lan_enabled: bool,
    pub agents: AgentsConfig,
    /// Capability routing and runtime choices belong to this machine, not to
    /// any workspace opened on it.
    pub agent_preferences: Option<genehub_proto::AgentSelectionPreferences>,
    /// Qwen3-ASR input is independent of Agent/LLM providers. GeneHub stores
    /// only prompt and local correction preferences; model installation and
    /// runtime configuration belong to the community adapter.
    pub speech: SpeechConfig,
    /// Device-local, project-independent filesystem roots.
    ///
    /// Projects only reference these opaque handles. Keeping the mapping here
    /// makes one physical directory keep the same locator when it is opened as
    /// a folder or appears in any number of `.code-workspace` files.
    #[serde(default)]
    pub workspace_roots: Vec<WorkspaceRootEntry>,
    pub workspaces: Vec<WorkspaceEntry>,
    pub file_access: FileAccessConfig,
    /// AgentSpace tree position and mounted components keyed by workspace id.
    /// Kept outside WorkspaceEntry so ordinary folder registrations remain a
    /// neutral, backwards-compatible filesystem fact.
    #[serde(default)]
    pub agent_spaces: Vec<AgentSpaceEntry>,
    #[serde(skip_serializing_if = "std::collections::VecDeque::is_empty")]
    pub(crate) agent_space_receipts: std::collections::VecDeque<AgentSpaceReceipt>,
    /// Identifies one lifetime of the local workspace catalogue.
    ///
    /// This is deliberately unrelated to the machine identity and to any Hub
    /// row id. If the local configuration is recreated, the new generation
    /// cannot be mistaken for a delayed snapshot from the old one.
    pub workspace_catalog_generation: String,
    /// Monotonically increases whenever the safe, path-free catalogue changes.
    /// The Hub uses it to reject a delayed snapshot after a newer one.
    pub workspace_catalog_revision: u64,
    /// Where to look when someone asks whether there is a newer build.
    ///
    /// Empty turns the check off, which is the setting for a deployment that
    /// wants no outbound call at all — and the reason this is an address rather
    /// than a flag is that a self-hosted copy can point it at its own file
    /// instead of at somebody else's releases.
    pub update_manifest_url: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 0,
            lan_enabled: false,
            agents: AgentsConfig::default(),
            agent_preferences: None,
            speech: SpeechConfig::default(),
            workspace_roots: Vec::new(),
            workspaces: Vec::new(),
            file_access: FileAccessConfig::default(),
            agent_spaces: Vec::new(),
            agent_space_receipts: Default::default(),
            workspace_catalog_generation: String::new(),
            workspace_catalog_revision: 0,
            update_manifest_url: crate::channel::DEFAULT_MANIFEST_URL.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentSpaceReceipt {
    pub id: String,
    pub request_digest: String,
    pub workspace: genehub_proto::WorkspaceInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentsConfig {
    /// Credentials for the built-in agent's providers, keyed by provider id.
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SpeechConfig {
    /// A machine-level community adapter. GeneHub never invokes this through a
    /// shell and never stores it in project files.
    pub runtime: Option<SpeechRuntimeConfig>,
    /// Runs GeneHub's deterministic no-model protocol Stub instead of the
    /// registered community adapter. The registration is preserved so turning
    /// the Stub off returns to the real runtime without reinstalling it.
    pub stub_enabled: bool,
    pub context_enabled: bool,
    pub pinned_terms: Vec<String>,
    pub language_hints: Vec<String>,
    /// Explicit project-local correction consent, keyed by stable workspace id.
    pub correction_workspaces: Vec<String>,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            runtime: None,
            stub_enabled: false,
            context_enabled: true,
            pinned_terms: Vec::new(),
            language_hints: Vec::new(),
            correction_workspaces: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechRuntimeConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    pub api_key: Option<String>,
    /// Empty for a provider we ship an address for; see `crate::provider`.
    pub base_url: Option<String>,
    /// What to call it on screen. Only a provider the user added needs this.
    pub label: Option<String>,
    /// `openai` | `anthropic`. Which wire protocol the address speaks, which is
    /// not decided by whose name is on it: most services copy Chat Completions.
    pub dialect: Option<String>,
    /// Why this provider produced no models, in its own words.
    ///
    /// Never stored: it describes one attempt to reach a service, not a setting.
    #[serde(skip)]
    pub problem: Option<String>,
    /// Models the user listed by hand.
    ///
    /// For an endpoint that does not implement a list call — a local llama.cpp,
    /// a gateway that only proxies — this is the only way to have anything in
    /// the picker. Non-empty means we do not ask.
    pub models: Vec<String>,
    /// Capabilities the user stated for every model of this provider; a
    /// per-model entry overrides it field by field.
    #[serde(skip_serializing_if = "genehub_proto::ModelCapabilities::is_empty")]
    pub model_defaults: genehub_proto::ModelCapabilities,
    /// Capabilities the user stated per model. They win over discovery and
    /// endpoint rules (`crate::capabilities`). A gateway that only proxies
    /// reports nothing about the model behind it, so this is the only way to
    /// name a requirement the id does not reveal.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_capabilities: std::collections::BTreeMap<String, genehub_proto::ModelCapabilities>,
    /// What the provider's own model list said, per model. Filled in by
    /// `AppState::providers()` from the discovery cache; never stored, because
    /// it belongs to one endpoint and goes stale when the endpoint changes.
    #[serde(skip)]
    pub discovered: std::collections::BTreeMap<String, genehub_proto::ModelCapabilities>,
    /// Read-only predecessors of `model_capabilities`: `modelInputs` (per-model
    /// media), `thinkingMode` (provider-wide) and `modelThinking` (per model).
    /// `migrate` folds them in on load; they are never written back.
    #[serde(skip_serializing, rename = "modelInputs")]
    pub legacy_model_inputs: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing, rename = "thinkingMode")]
    pub legacy_thinking_mode: Option<String>,
    #[serde(skip_serializing, rename = "modelThinking")]
    pub legacy_model_thinking: std::collections::BTreeMap<String, String>,
}

impl ProviderConfig {
    /// Moves the pre-§3 fields into `model_defaults`/`model_capabilities`.
    /// An explicit new-style value wins over the legacy one it would replace.
    pub fn migrate(&mut self) {
        for (model, inputs) in std::mem::take(&mut self.legacy_model_inputs) {
            let entry = self.model_capabilities.entry(model).or_default();
            entry.inputs.get_or_insert(inputs);
        }
        for (model, thinking) in std::mem::take(&mut self.legacy_model_thinking) {
            let entry = self.model_capabilities.entry(model).or_default();
            entry.thinking.get_or_insert(thinking);
        }
        if let Some(thinking) = self.legacy_thinking_mode.take() {
            self.model_defaults.thinking.get_or_insert(thinking);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRootEntry {
    pub handle: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFolderEntry {
    pub name: String,
    pub root: PathBuf,
    /// Stable device-local identity of `root`. It is independent of every
    /// project and display label that references the directory.
    #[serde(default)]
    pub root_handle: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    pub id: String,
    pub name: String,
    /// The first folder is deliberately duplicated here as a first-class fact:
    /// it remains the Agent/session/terminal/git working directory.
    pub root: PathBuf,
    /// Every filesystem root visible in Explorer and Asset Preview, in order.
    /// Empty only while loading a pre-multi-root config; startup migrates it.
    #[serde(default)]
    pub folders: Vec<WorkspaceFolderEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_file: Option<PathBuf>,
    /// Hidden from the active registry, but retained so reopening the same
    /// project restores its id and therefore its on-disk conversation history.
    #[serde(default)]
    pub removed: bool,
    /// A revisioned catalogue fact, sampled when the daemon starts or the
    /// workspace is first opened. Keeping it in config prevents a filesystem
    /// change from producing a different Hub snapshot at the same revision.
    #[serde(default)]
    pub is_git_repo: bool,
}

/// Where one AgentSpace sits in the ownership tree, and what it is.
///
/// `revision` covers the parent, the lifecycle and the whole component set at
/// once. One counter rather than one per field: callers reason about "the
/// registration I read", and a component change can invalidate a parent
/// decision just as much as a reparent can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpaceEntry {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_workspace_id: Option<String>,
    pub revision: u64,
    pub lifecycle: String,
    #[serde(default)]
    pub components: Vec<AgentComponentEntry>,
    /// User-facing Session starters supplied by the owning Workflow package.
    /// Empty for hand-composed Spaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentComponentEntry {
    pub component_id: String,
    pub schema_version: u32,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyPipeSpaceEntry {
    workspace_id: String,
    parent_workspace_id: Option<String>,
    worker_role: Option<String>,
    lifecycle: String,
}

impl Config {
    pub(crate) fn registered_workspaces(&self) -> impl Iterator<Item = &WorkspaceEntry> {
        self.workspaces.iter().filter(|entry| !entry.removed)
    }

    pub(crate) fn commit(
        &mut self,
        path: &Path,
        next: Self,
        sources: &[&crate::dataplane::sync::Projection],
        workspace: Option<(&Path, &str, &str)>,
        after: impl FnOnce(),
    ) -> Result<()> {
        crate::dataplane::sync::Projection::commit_confirmed_many(
            sources,
            || {
                next.persist(path, workspace)?;
                Ok(next)
            },
            |saved| {
                *self = saved;
                after();
            },
        )
    }

    pub fn load(path: &Path) -> Result<Self> {
        recover_workspace_bundle(path)?;
        match fs::read_to_string(path) {
            Ok(raw) => {
                let mut value: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("parsing {}", path.display()))?;
                let remove_legacy_speech_provider = value
                    .get_mut("speech")
                    .and_then(serde_json::Value::as_object_mut)
                    .is_some_and(|speech| {
                        ["region", "dashscopeWorkspaceId", "apiKey"]
                            .iter()
                            .filter_map(|field| speech.remove(*field))
                            .count()
                            > 0
                    });
                // Defer every write until all legacy inputs have parsed and
                // the Space tree is valid. A bad pipeSpaces entry must not
                // rewrite a mixed old config just to remove Speech fields.
                let speech_rewrite = remove_legacy_speech_provider
                    .then(|| serde_json::to_vec_pretty(&value))
                    .transpose()?;
                let legacy = value
                    .get("pipeSpaces")
                    .cloned()
                    .map(serde_json::from_value::<Vec<LegacyPipeSpaceEntry>>)
                    .transpose()?;
                let mut config: Self = serde_json::from_value(value)
                    .with_context(|| format!("parsing {}", path.display()))?;
                config.normalize_workspace_paths();
                let migrate_spaces = legacy.is_some();
                if let Some(legacy) = legacy {
                    config.adopt_legacy_pipe_spaces(legacy);
                    for entry in &config.agent_spaces {
                        crate::agent_space::check_tree(&config.agent_spaces, entry)?;
                    }
                    let backup = path.with_extension(format!(
                        "pre-agent-spaces-{}.json",
                        uuid::Uuid::new_v4().simple()
                    ));
                    save_private(&backup, raw.as_bytes())?;
                }
                for provider in config.agents.providers.values_mut() {
                    provider.migrate();
                }
                if migrate_spaces {
                    config.save(path)?;
                } else if let Some(rewritten) = speech_rewrite {
                    save_private(path, &rewritten).with_context(|| {
                        format!(
                            "removing obsolete speech credentials from {}",
                            path.display()
                        )
                    })?;
                }
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub(crate) fn agent_space_receipt(
        &self,
        workspace_id: &str,
        action_id: &str,
    ) -> Option<&AgentSpaceReceipt> {
        self.agent_space_receipts
            .iter()
            .find(|receipt| receipt.id == action_id && receipt.workspace.id == workspace_id)
    }

    fn persist(&self, path: &Path, workspace: Option<(&Path, &str, &str)>) -> Result<()> {
        recover_workspace_bundle(path)?;
        let saved = serde_json::to_vec_pretty(self)?;
        if let Some((workspace_path, expected_workspace, next_workspace)) = workspace {
            WorkspaceBundle {
                workspace_path: workspace_path.to_path_buf(),
                expected_workspace: expected_workspace.to_owned(),
                next_workspace: next_workspace.to_owned(),
                expected_config: read_optional(path)?,
                next_config: saved,
            }
            .commit(path)
        } else {
            save_private_confirmed(path, &saved)
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.persist(path, None)
    }

    /// Reads the exclusive-role registrations an older build wrote and states
    /// them as component mounts.
    ///
    /// Directional on purpose. The old shape cannot express a Space with two
    /// responsibilities, so a round trip through it would silently drop one;
    /// the legacy field is therefore never written back. An entry already
    /// present in `agentSpaces` wins, which makes a partially upgraded config
    /// converge instead of resurrecting a stale relationship.
    fn adopt_legacy_pipe_spaces(&mut self, legacy: Vec<LegacyPipeSpaceEntry>) {
        for legacy in legacy {
            if self
                .agent_spaces
                .iter()
                .any(|space| space.workspace_id == legacy.workspace_id)
            {
                continue;
            }
            let mut components = Vec::new();
            match legacy.worker_role.as_deref() {
                None => {}
                Some(crate::agent_space::LEGACY_EXECUTOR_ROLE) => {
                    components.push(AgentComponentEntry {
                        component_id: crate::agent_space::COMPONENT_EXECUTOR.to_string(),
                        schema_version: crate::agent_space::COMPONENT_SCHEMA_VERSION,
                        enabled: true,
                        role: None,
                    });
                }
                Some(role) => components.push(AgentComponentEntry {
                    component_id: crate::agent_space::COMPONENT_WORKER.to_string(),
                    schema_version: crate::agent_space::COMPONENT_SCHEMA_VERSION,
                    enabled: true,
                    role: Some(role.to_string()),
                }),
            }
            components.sort_by(|left, right| left.component_id.cmp(&right.component_id));
            self.agent_spaces.push(AgentSpaceEntry {
                workspace_id: legacy.workspace_id,
                parent_workspace_id: legacy.parent_workspace_id,
                revision: 1,
                lifecycle: legacy.lifecycle,
                components,
                guidance: Vec::new(),
            });
        }
    }

    /// Rewrites workspace roots from a Windows host's spelling into the
    /// component's preopen namespace. Configs written by a pre-component
    /// (native) daemon carry `F:\…` or the `\\?\` verbatim form, which no
    /// WASI call can resolve; a no-op everywhere else.
    fn normalize_workspace_paths(&mut self) {
        for mapping in &mut self.workspace_roots {
            mapping.root = crate::guest_paths::guest_path(&mapping.root);
        }
        for workspace in &mut self.workspaces {
            workspace.root = crate::guest_paths::guest_path(&workspace.root);
            for folder in &mut workspace.folders {
                folder.root = crate::guest_paths::guest_path(&folder.root);
            }
            if let Some(workspace_file) = &mut workspace.workspace_file {
                *workspace_file = crate::guest_paths::guest_path(workspace_file);
            }
        }
    }

    /// Returns the device-wide locator for one already-canonical directory,
    /// creating it in this pending configuration snapshot when first seen.
    pub(crate) fn ensure_workspace_root(&mut self, root: &Path) -> String {
        if let Some(mapping) = self
            .workspace_roots
            .iter()
            .find(|mapping| mapping.root == root)
        {
            return mapping.handle.clone();
        }
        let handle = new_workspace_root_handle(
            self.workspace_roots
                .iter()
                .map(|mapping| mapping.handle.as_str()),
        );
        self.workspace_roots.push(WorkspaceRootEntry {
            handle: handle.clone(),
            root: root.to_path_buf(),
        });
        handle
    }

    /// Validate and commit the startup workspace registry before publishing it.
    pub(crate) fn prepare_workspaces(&mut self, path: &Path) -> Result<()> {
        let mut next = self.clone();
        let (folders, revision) = next.normalize_workspace_entries()?;
        let mut changed = next.normalize_workspace_roots() || folders || revision > 0;
        next.workspace_catalog_revision = next.workspace_catalog_revision.saturating_add(revision);
        if next.workspace_catalog_generation.is_empty() {
            next.workspace_catalog_generation = format!("wcg_{}", uuid::Uuid::new_v4().simple());
            changed = true;
        }
        if changed {
            self.commit(path, next, &[], None, || {})?;
        }
        Ok(())
    }

    fn normalize_workspace_entries(&mut self) -> Result<(bool, u64)> {
        let mut ids = std::collections::HashSet::new();
        let (mut repaired_folders, mut repaired_ids, mut changed_facts) = (false, false, false);
        for workspace in &mut self.workspaces {
            if workspace.folders.is_empty() {
                workspace.folders.push(WorkspaceFolderEntry {
                    name: workspace
                        .root
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| workspace.name.clone()),
                    root: workspace.root.clone(),
                    root_handle: String::new(),
                });
                repaired_folders = true;
            }
            if workspace.folders.first().map(|folder| &folder.root) != Some(&workspace.root) {
                anyhow::bail!(
                    "workspace {} primary root does not match its first folder",
                    workspace.id
                );
            }
            if workspace.id.trim().is_empty() || !ids.insert(workspace.id.clone()) {
                workspace.id = format!("w_{}", uuid::Uuid::new_v4().simple());
                ids.insert(workspace.id.clone());
                repaired_ids = true;
            }
            let is_git_repo = workspace.root.join(".git").exists();
            changed_facts |= workspace.is_git_repo != is_git_repo;
            workspace.is_git_repo = is_git_repo;
        }
        // Preserve both catalogue transitions when they occur on the same start.
        Ok((
            repaired_folders,
            u64::from(repaired_ids) + u64::from(changed_facts),
        ))
    }

    /// A physical directory has one durable locator, independent of its projects.
    fn normalize_workspace_roots(&mut self) -> bool {
        let mut changed = false;
        let mut handles = std::collections::HashMap::<String, PathBuf>::new();
        let mut roots = std::collections::HashMap::<PathBuf, String>::new();
        let mut normalized = Vec::with_capacity(self.workspace_roots.len());

        for mut mapping in std::mem::take(&mut self.workspace_roots) {
            if !valid_workspace_root_handle(&mapping.handle)
                || handles
                    .get(&mapping.handle)
                    .is_some_and(|root| root != &mapping.root)
            {
                mapping.handle = new_workspace_root_handle(handles.keys().map(String::as_str));
                changed = true;
            }
            if roots.contains_key(&mapping.root) {
                changed = true;
                continue;
            }
            handles.insert(mapping.handle.clone(), mapping.root.clone());
            roots.insert(mapping.root.clone(), mapping.handle.clone());
            normalized.push(mapping);
        }
        self.workspace_roots = normalized;

        for workspace in &mut self.workspaces {
            for folder in &mut workspace.folders {
                let handle = match roots.get(&folder.root) {
                    Some(handle) => handle.clone(),
                    None => {
                        let handle = new_workspace_root_handle(handles.keys().map(String::as_str));
                        roots.insert(folder.root.clone(), handle.clone());
                        handles.insert(handle.clone(), folder.root.clone());
                        self.workspace_roots.push(WorkspaceRootEntry {
                            handle: handle.clone(),
                            root: folder.root.clone(),
                        });
                        changed = true;
                        handle
                    }
                };
                if folder.root_handle != handle {
                    folder.root_handle = handle;
                    changed = true;
                }
            }
        }

        changed
    }
}

fn valid_workspace_root_handle(handle: &str) -> bool {
    handle.len() >= 3
        && handle.len() <= 128
        && handle.starts_with("r_")
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn new_workspace_root_handle<'a>(existing: impl Iterator<Item = &'a str>) -> String {
    let existing = existing.collect::<std::collections::HashSet<_>>();
    loop {
        let candidate = format!("r_{}", uuid::Uuid::new_v4().simple());
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
}

/// Identity that must survive restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineState {
    pub machine_id: String,
    pub secret: String,
    /// Set once the machine is enrolled with a Hub.
    pub enrollment: Option<Enrollment>,
    /// Set once the owner points this machine at a relay to be reachable from
    /// outside. Independent of `enrollment`: self-hosting needs no Hub.
    pub rendezvous: Option<Rendezvous>,
}

/// A relay this machine waits at, and the token it needs to hang there.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rendezvous {
    pub relay_url: String,
    pub join_token: Option<String>,
    #[serde(default = "default_remote_channel_count")]
    pub channel_count: u8,
}

fn default_remote_channel_count() -> u8 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Enrollment {
    pub hub_url: String,
    /// The Hub's id for this machine, shown in the owner's list.
    pub machine_id: String,
    pub daemon_id: String,
    /// Presented only to the Hub HTTPS boundary to mint short-lived uplink
    /// admissions. Only its hash is persisted by the Hub, and the reusable
    /// value must never be sent to a Relay.
    pub secret: String,
    /// Last workspace catalogue generation durably acknowledged by this Hub.
    ///
    /// This lives beside the enrollment rather than in `config.json`: if the
    /// local workspace registry is recreated, the daemon must still be able to
    /// name the generation it is replacing. Without that compare-and-swap an
    /// old process could overwrite a newer registry snapshot.
    pub workspace_catalog_generation: Option<String>,
}

impl MachineState {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("reading machine state at {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("parsing machine state at {}", path.display()))
    }

    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let state = MachineState {
            machine_id: format!("m_{}", uuid::Uuid::new_v4().simple()),
            secret: uuid::Uuid::new_v4().simple().to_string(),
            enrollment: None,
            rendezvous: None,
        };
        state.save(path)?;
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        save_private_confirmed(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Short, readable form of the machine identity for out-of-band comparison
    /// between the desktop tray and a browser that just connected.
    pub fn fingerprint(&self) -> String {
        let digest = simple_digest(format!("{}:{}", self.machine_id, self.secret).as_bytes());
        digest
            .chunks(2)
            .take(4)
            .map(|pair| format!("{:02X}{:02X}", pair[0], pair[1]))
            .collect::<Vec<_>>()
            .join("-")
    }
}

/** Writes secrets without a world-readable creation window and survives crashes. */
pub fn save_private(path: &Path, body: &[u8]) -> Result<()> {
    #[cfg(test)]
    if take_injected_save_failure(path) {
        anyhow::bail!("injected private-save failure for {}", path.display());
    }
    replace_file(path, None, |file| file.write_all(body))
}

/// Stream a private payload through the same temporary-file replacement.
pub(crate) fn copy_private(path: &Path, source: &mut impl std::io::Read) -> Result<()> {
    replace_file(path, None, |file| std::io::copy(source, file).map(drop))
}

/// Confirm a private replacement after an ambiguous filesystem error so callers
/// publish state only when the complete intended bytes are durable.
pub(crate) fn save_private_confirmed(path: &Path, body: &[u8]) -> Result<()> {
    crate::dataplane::sync::Projection::confirm_write(
        || save_private(path, body),
        |write_error| {
            confirm_private_save(path, body)
                .map(|confirmed| confirmed.then_some(()))
                .with_context(|| {
                    format!(
                        "confirming {} after commit error: {write_error:#}",
                        path.display()
                    )
                })
        },
    )
}

/// Replace a workspace definition while preserving its existing permissions
/// and rejecting intervening edits.
pub(crate) fn replace_workspace_file(path: &Path, expected: &str, body: &str) -> Result<()> {
    replace_file(path, Some(expected), |file| file.write_all(body.as_bytes()))
}

#[derive(Serialize, Deserialize)]
struct WorkspaceBundle {
    workspace_path: PathBuf,
    expected_workspace: String,
    next_workspace: String,
    expected_config: Option<Vec<u8>>,
    next_config: Vec<u8>,
}

impl WorkspaceBundle {
    fn commit(&self, config_path: &Path) -> Result<()> {
        let journal = workspace_bundle_journal(config_path);
        save_private_confirmed(&journal, &serde_json::to_vec(self)?)?;
        crate::dataplane::sync::Projection::confirm_write(
            || apply_workspace_bundle(config_path, self),
            |error| {
                self.confirm_or_rollback(config_path).with_context(|| {
                    format!("workspace transaction failed ({error:#}); recovery record retained")
                })
            },
        )
    }

    fn confirm_or_rollback(&self, path: &Path) -> Result<Option<()>> {
        let config = read_optional(path)?;
        let workspace = fs::read_to_string(&self.workspace_path);
        let advanced = workspace
            .as_ref()
            .is_ok_and(|text| *text == self.next_workspace);
        if advanced && config.as_ref() == Some(&self.next_config) {
            sync_parent(&self.workspace_path)?;
            sync_parent(path)?;
            return Ok(Some(()));
        }
        anyhow::ensure!(
            config == self.expected_config,
            "config already advanced; refusing workspace rollback"
        );
        workspace?;
        if advanced {
            replace_workspace_file(
                &self.workspace_path,
                &self.next_workspace,
                &self.expected_workspace,
            )?;
        }
        remove_workspace_bundle_journal(path).map(|()| None)
    }
}

fn workspace_bundle_journal(config_path: &Path) -> PathBuf {
    config_path.with_extension("workspace-transaction")
}

pub(crate) fn ignore_not_found<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    ignore_not_found(fs::read(path)).with_context(|| format!("reading {}", path.display()))
}

pub(crate) fn read_optional_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read_optional(path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        })
        .transpose()
}

fn apply_workspace_bundle(config_path: &Path, record: &WorkspaceBundle) -> Result<()> {
    match fs::read_to_string(&record.workspace_path)
        .with_context(|| format!("reading {}", record.workspace_path.display()))?
        .as_str()
    {
        current if current == record.next_workspace => sync_parent(&record.workspace_path)?,
        current if current == record.expected_workspace => replace_workspace_file(
            &record.workspace_path,
            &record.expected_workspace,
            &record.next_workspace,
        )?,
        _ => anyhow::bail!(
            "workspace file changed during recoverable registration commit; reopen and retry"
        ),
    }

    match read_optional(config_path)? {
        Some(current) if current == record.next_config => {}
        current if current == record.expected_config => {
            save_private_confirmed(config_path, &record.next_config)?;
        }
        _ => anyhow::bail!("config changed during recoverable workspace registration commit"),
    }
    remove_workspace_bundle_journal(config_path)
}

fn recover_workspace_bundle(config_path: &Path) -> Result<()> {
    let Some(record) = read_optional_json(&workspace_bundle_journal(config_path))? else {
        return Ok(());
    };
    apply_workspace_bundle(config_path, &record)
}

fn remove_workspace_bundle_journal(config_path: &Path) -> Result<()> {
    remove_file_confirmed(&workspace_bundle_journal(config_path))
}

/// Confirm absence before publishing a change that removes a durable fact.
pub(crate) fn remove_file_confirmed(path: &Path) -> Result<()> {
    crate::dataplane::sync::Projection::confirm_write(
        || {
            #[cfg(test)]
            tests::file_replace_test_hooks::fail_at(
                path,
                tests::file_replace_test_hooks::Step::BeforeReplace,
            )?;
            ignore_not_found(fs::remove_file(path))?;
            #[cfg(test)]
            tests::file_replace_test_hooks::fail_at(
                path,
                tests::file_replace_test_hooks::Step::Replaced,
            )?;
            sync_parent(path)?;
            Ok(())
        },
        |_| {
            if ignore_not_found(fs::symlink_metadata(path))?.is_some() {
                return Ok(None);
            }
            sync_parent(path)?;
            Ok(Some(()))
        },
    )
    .with_context(|| format!("removing {}", path.display()))
}

/// Some hosts cannot open directories as files. Report a failed flush
/// when a directory handle is available.
pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    fs::File::open(path).map_or(Ok(()), |directory| directory.sync_all())
}

pub(crate) fn sync_parent(path: &Path) -> std::io::Result<()> {
    path.parent().map_or(Ok(()), sync_directory)
}

fn replace_file(
    path: &Path,
    expected: Option<&str>,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let private = expected.is_none();
    let parent = match path.parent() {
        Some(parent) => parent,
        None if private => Path::new("."),
        None => anyhow::bail!("workspace file has no parent"),
    };
    let name = if private {
        ensure_real_directory(parent)?;
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("private")
    } else {
        "genehub-workspace"
    };
    #[cfg(not(target_family = "wasm"))]
    let permissions = expected
        .map(|_| fs::metadata(path).map(|metadata| metadata.permissions()))
        .transpose()?;
    let tmp = parent.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let mut cleanup = ReplacementTemp(Some(&tmp));
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::TempCreated,
        private
    );
    if private {
        restrict_to_owner(&tmp)?;
        #[cfg(test)]
        crate::file_replace_fault_point!(
            path,
            tests::file_replace_test_hooks::Step::PermissionsSet,
            private
        );
    }
    write(&mut file)?;
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::BodyWritten,
        private
    );
    #[cfg(not(target_family = "wasm"))]
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()?;
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::FileSynced,
        private
    );
    drop(file);
    if let Some(expected) = expected {
        anyhow::ensure!(
            fs::read_to_string(path)? == expected,
            "workspace file changed; reopen and retry"
        );
    }
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::BeforeReplace,
        private
    );
    replace_private(&tmp, path)?;
    cleanup.0 = None;
    if private {
        validate_published_private_file(path)?;
        // Windows replacement can retain the destination ACL.
        restrict_to_owner(path)?;
    }
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::Replaced,
        private
    );
    sync_directory(parent)?;
    #[cfg(test)]
    crate::file_replace_fault_point!(
        path,
        tests::file_replace_test_hooks::Step::DirectorySynced,
        private
    );
    Ok(())
}

/// Confirms a private replacement after a caller observed an error. Callers
/// publish only if the atomically replaced file contains the complete intended
/// value and still satisfies the private-file checks.
fn confirm_private_save(path: &Path, expected: &[u8]) -> Result<bool> {
    if read_optional(path)?.as_deref() != Some(expected) {
        return Ok(false);
    }
    validate_published_private_file(path)?;
    sync_parent(path)?;
    Ok(true)
}

fn validate_published_private_file(path: &Path) -> Result<()> {
    let metadata = sensitive_metadata(path)
        .with_context(|| format!("inspecting published private file {}", path.display()))?;
    reject_link_or_reparse(path, &metadata)?;
    anyhow::ensure!(
        metadata.is_file(),
        "published private path is not a file: {}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
static PRIVATE_SAVE_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();
#[cfg(test)]
pub(crate) fn fail_next_private_save(path: &Path) {
    use std::collections::HashSet;
    use std::sync::Mutex;

    PRIVATE_SAVE_FAILURES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap()
        .insert(path.to_path_buf());
}

#[cfg(test)]
fn take_injected_save_failure(path: &Path) -> bool {
    use std::collections::HashSet;
    use std::sync::Mutex;

    PRIVATE_SAVE_FAILURES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap()
        .remove(path)
}

struct ReplacementTemp<'a>(Option<&'a Path>);

impl Drop for ReplacementTemp<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// A small non-cryptographic digest used only for display fingerprints.
///
/// Deliberately not used for anything that needs collision resistance; the
/// authentication path uses random secrets compared in full.
fn simple_digest(input: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, byte) in input.iter().enumerate() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
        out[i % 16] ^= (hash >> ((i % 8) * 8)) as u8;
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) mod file_replace_test_hooks {
        use super::super::Path;
        use std::collections::HashMap;
        use std::sync::Mutex;

        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub(crate) enum Step {
            TempCreated,
            PermissionsSet,
            BodyWritten,
            FileSynced,
            BeforeReplace,
            Replaced,
            DirectorySynced,
        }

        static STEP_FAILURES: std::sync::OnceLock<
            std::sync::Mutex<HashMap<std::path::PathBuf, Step>>,
        > = std::sync::OnceLock::new();
        static STEP_PAUSES: std::sync::OnceLock<
            std::sync::Mutex<
                HashMap<
                    std::path::PathBuf,
                    (
                        Step,
                        std::sync::Arc<std::sync::Barrier>,
                        std::sync::Arc<std::sync::Barrier>,
                    ),
                >,
            >,
        > = std::sync::OnceLock::new();

        pub(crate) fn fail_next_file_replace_at(path: &Path, step: Step) {
            STEP_FAILURES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), step);
        }

        pub(crate) fn pause_next_file_replace_at(
            path: &Path,
            step: Step,
            reached: std::sync::Arc<std::sync::Barrier>,
            proceed: std::sync::Arc<std::sync::Barrier>,
        ) {
            STEP_PAUSES
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), (step, reached, proceed));
        }

        pub(crate) fn fail_at(path: &Path, step: Step) -> anyhow::Result<()> {
            let pause = STEP_PAUSES
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .get(path)
                .filter(|(at, _, _)| *at == step)
                .cloned();
            if let Some((_, reached, proceed)) = pause {
                STEP_PAUSES.get().unwrap().lock().unwrap().remove(path);
                reached.wait();
                proceed.wait();
            }
            let mut failures = STEP_FAILURES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap();
            if failures.get(path) == Some(&step) {
                failures.remove(path);
                anyhow::bail!(
                    "injected private-save failure at {step:?} for {}",
                    path.display()
                );
            }
            Ok(())
        }
    }

    #[macro_export]
    macro_rules! file_replace_fault_point {
        ($path:expr, $step:expr, $private:expr) => {
            let _ = $private;
            $crate::config::tests::file_replace_test_hooks::fail_at($path, $step)?;
        };
    }

    #[test]
    fn a_missing_config_reads_as_defaults_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load(&dir.path().join("nope.json")).unwrap();
        assert_eq!(config.port, 0);
        assert!(!config.lan_enabled);
        assert!(!config.speech.stub_enabled);
    }

    #[test]
    fn config_before_agent_space_relationships_loads_with_an_empty_registry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::to_value(Config::default()).unwrap();
        value.as_object_mut().unwrap().remove("agentSpaces");
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let loaded = Config::load(&path).unwrap();

        assert!(loaded.agent_spaces.is_empty());
    }

    #[test]
    fn exclusive_role_registrations_are_read_as_mounted_components() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::to_value(Config::default()).unwrap();
        value.as_object_mut().unwrap().insert(
            "pipeSpaces".into(),
            serde_json::json!([
                {
                    "workspaceId": "ws_project",
                    "pm": true,
                    "lifecycle": "persistent",
                },
                {
                    "workspaceId": "ws_executor",
                    "parentWorkspaceId": "ws_project",
                    "pm": false,
                    "workerRole": "workflow-executor",
                    "lifecycle": "pooled",
                },
                {
                    "workspaceId": "ws_tester",
                    "parentWorkspaceId": "ws_project",
                    "pm": false,
                    "workerRole": "tester",
                    "lifecycle": "persistent",
                },
            ]),
        );
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let loaded = Config::load(&path).unwrap();

        let components = |workspace_id: &str| {
            loaded
                .agent_spaces
                .iter()
                .find(|space| space.workspace_id == workspace_id)
                .map(|space| {
                    space
                        .components
                        .iter()
                        .map(|component| (component.component_id.clone(), component.role.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };
        assert_eq!(
            components("ws_project"),
            Vec::<(String, Option<String>)>::new()
        );
        assert_eq!(components("ws_executor"), vec![("executor".into(), None)]);
        assert_eq!(
            components("ws_tester"),
            vec![("worker".into(), Some("tester".into()))],
            "an ordinary worker role becomes the worker component's role"
        );
        assert!(loaded.agent_spaces.iter().all(|space| space.revision == 1));

        loaded.save(&path).unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            rewritten.get("pipeSpaces").is_none(),
            "the replaced shape is never written back, so there is only one truth on disk"
        );
        assert_eq!(
            Config::load(&path).unwrap().agent_spaces,
            loaded.agent_spaces,
            "the migrated registry survives the rewrite it just caused"
        );
    }

    #[test]
    fn an_already_migrated_registration_is_not_overwritten_by_the_legacy_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::to_value(Config {
            agent_spaces: vec![AgentSpaceEntry {
                workspace_id: "ws_project".into(),
                parent_workspace_id: None,
                revision: 7,
                lifecycle: "persistent".into(),
                components: vec![AgentComponentEntry {
                    component_id: "executor".into(),
                    schema_version: 1,
                    enabled: true,
                    role: None,
                }],
                guidance: Vec::new(),
            }],
            ..Default::default()
        })
        .unwrap();
        value.as_object_mut().unwrap().insert(
            "pipeSpaces".into(),
            serde_json::json!([{
                "workspaceId": "ws_project",
                "pm": true,
                "lifecycle": "ephemeral",
            }]),
        );
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let loaded = Config::load(&path).unwrap();

        assert_eq!(loaded.agent_spaces.len(), 1);
        assert_eq!(loaded.agent_spaces[0].revision, 7);
        assert_eq!(loaded.agent_spaces[0].lifecycle, "persistent");
    }

    #[test]
    fn config_survives_a_save_and_load_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config {
            port: 1234,
            ..Default::default()
        };
        config.speech.runtime = Some(SpeechRuntimeConfig {
            command: "/opt/genehub-speech/adapter".into(),
            args: vec!["--model".into(), "Qwen/Qwen3-ASR-1.7B-hf".into()],
        });
        config.speech.stub_enabled = true;
        config.workspaces.push(WorkspaceEntry {
            id: "w1".into(),
            name: "demo".into(),
            root: PathBuf::from("/tmp/demo"),
            folders: vec![WorkspaceFolderEntry {
                name: "demo".into(),
                root: PathBuf::from("/tmp/demo"),
                root_handle: "r_demo".into(),
            }],
            workspace_file: None,
            removed: false,
            is_git_repo: false,
        });
        config.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.port, 1234);
        assert_eq!(loaded.workspaces.len(), 1);
        assert_eq!(loaded.workspaces[0].name, "demo");
        assert_eq!(loaded.speech.runtime, config.speech.runtime);
        assert!(loaded.speech.stub_enabled);
    }

    #[test]
    fn config_load_finishes_a_workspace_bundle_interrupted_after_file_replace() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let workspace_path = dir.path().join("project.code-workspace");
        let before_workspace = r#"{ "folders": [{ "path": "primary" }] }"#;
        let next_workspace = r#"{ "folders": [{ "path": "primary" }, { "path": "extra" }] }"#;
        let before = Config {
            port: 1234,
            ..Default::default()
        };
        before.save(&config_path).unwrap();
        std::fs::write(&workspace_path, before_workspace).unwrap();
        let next = Config {
            port: 2345,
            ..before.clone()
        };
        let record = WorkspaceBundle {
            workspace_path: workspace_path.clone(),
            expected_workspace: before_workspace.into(),
            next_workspace: next_workspace.into(),
            expected_config: Some(std::fs::read(&config_path).unwrap()),
            next_config: serde_json::to_vec_pretty(&next).unwrap(),
        };

        let journal = workspace_bundle_journal(&config_path);
        save_private(&journal, &serde_json::to_vec(&record).unwrap()).unwrap();
        replace_workspace_file(&workspace_path, before_workspace, next_workspace).unwrap();
        // Simulate process loss: Config::load is the first recovery owner on restart.
        let loaded = Config::load(&config_path).unwrap();

        assert_eq!(loaded.port, 2345);
        assert_eq!(
            std::fs::read_to_string(&workspace_path).unwrap(),
            next_workspace
        );
        assert!(!journal.exists());
    }

    #[test]
    fn config_commit_confirms_a_replacement_that_reported_an_error_after_replace() {
        use file_replace_test_hooks::Step;

        for step in [Step::BeforeReplace, Step::Replaced, Step::DirectorySynced] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut current = Config {
                port: 41_111,
                ..Config::default()
            };
            current.save(&path).unwrap();
            let mut next = current.clone();
            next.port = 42_222;

            file_replace_test_hooks::fail_next_file_replace_at(&path, step);
            let settings = crate::dataplane::sync::Projection::default();
            let agents = crate::dataplane::sync::Projection::default();
            let mut published = false;
            let result = current.commit(&path, next, &[&settings, &agents], None, || {
                published = true
            });
            let confirmed = step != Step::BeforeReplace;
            let port = if confirmed { 42_222 } else { 41_111 };
            assert_eq!(result.is_ok(), confirmed, "{step:?}");
            assert_eq!(Config::load(&path).unwrap().port, port, "{step:?}");
            assert_eq!(current.port, port, "{step:?}");
            assert_eq!(published, confirmed, "{step:?}");
            assert_eq!(settings.revision(), u64::from(confirmed), "{step:?}");
            assert_eq!(agents.revision(), u64::from(confirmed), "{step:?}");
        }
    }

    #[test]
    fn legacy_speech_consent_never_grants_project_access() {
        let config: SpeechConfig = serde_json::from_value(serde_json::json!({
            "collectCorrections": true
        }))
        .unwrap();
        let observed = crate::speech::settings(&config);
        assert!(observed.correction_workspaces.is_empty());
        assert!(!serde_json::to_value(observed)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("collectCorrections"));
    }

    #[test]
    fn loading_removes_obsolete_cloud_speech_credentials_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "port": 1234,
                "speech": {
                    "region": "beijing",
                    "dashscopeWorkspaceId": "legacy-workspace",
                    "apiKey": "legacy-secret",
                    "contextEnabled": false,
                    "pinnedTerms": ["GeneHub"],
                    "languageHints": ["zh"]
                },
                "futureField": {"keep": true}
            }"#,
        )
        .unwrap();

        let loaded = Config::load(&path).unwrap();

        assert!(!loaded.speech.context_enabled);
        assert_eq!(loaded.speech.pinned_terms, ["GeneHub"]);
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert!(!rewritten.contains("legacy-secret"));
        assert!(!rewritten.contains("legacy-workspace"));
        assert!(!rewritten.contains("dashscopeWorkspaceId"));
        assert!(!rewritten.contains("\"region\""));
        assert!(rewritten.contains("futureField"));
    }

    #[test]
    fn legacy_workspace_roots_are_migrated_once_to_folder_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let root = dir.path().join("project");
        let mut config = Config::default();
        config.workspaces.push(WorkspaceEntry {
            id: "w1".into(),
            name: "Project".into(),
            root: root.clone(),
            folders: Vec::new(),
            workspace_file: None,
            removed: false,
            is_git_repo: false,
        });
        config.save(&path).unwrap();

        let mut loaded = Config::load(&path).unwrap();
        loaded.prepare_workspaces(&path).unwrap();
        assert_eq!(loaded.workspaces[0].folders.len(), 1);
        assert_eq!(loaded.workspaces[0].folders[0].root, root);
        assert!(loaded.workspaces[0].folders[0]
            .root_handle
            .starts_with("r_"));

        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.workspaces[0].folders.len(), 1);
        assert_eq!(saved.workspace_roots.len(), 1);
        assert_eq!(
            saved.workspaces[0].folders[0].root_handle,
            saved.workspace_roots[0].handle
        );
    }

    #[test]
    fn folder_and_workspace_projects_keep_distinct_ids_but_share_global_roots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let root = dir.path().join("product");
        let docs = dir.path().join("docs");
        let definition = dir.path().join("suite.code-workspace");
        let folder = WorkspaceFolderEntry {
            name: "product".into(),
            root: root.clone(),
            root_handle: String::new(),
        };
        let mut config = Config {
            workspaces: vec![
                WorkspaceEntry {
                    id: "w_folder".into(),
                    name: "product".into(),
                    root: root.clone(),
                    folders: vec![folder.clone()],
                    workspace_file: None,
                    removed: false,
                    is_git_repo: false,
                },
                WorkspaceEntry {
                    id: "w_suite".into(),
                    name: "suite".into(),
                    root: root.clone(),
                    folders: vec![
                        WorkspaceFolderEntry {
                            name: "Product".into(),
                            root: root.clone(),
                            root_handle: String::new(),
                        },
                        WorkspaceFolderEntry {
                            name: "Docs".into(),
                            root: docs,
                            root_handle: String::new(),
                        },
                    ],
                    workspace_file: Some(definition.clone()),
                    removed: true,
                    is_git_repo: false,
                },
            ],
            ..Config::default()
        };

        config.prepare_workspaces(&path).unwrap();

        assert_eq!(config.workspaces.len(), 2);
        assert_eq!(config.workspaces[0].id, "w_folder");
        assert_eq!(config.workspaces[1].id, "w_suite");
        assert_eq!(
            config.workspaces[0].folders[0].root_handle,
            config.workspaces[1].folders[0].root_handle
        );
        assert_ne!(
            config.workspaces[0].folders[0].root_handle,
            config.workspaces[1].folders[1].root_handle
        );
        assert_eq!(config.workspace_roots.len(), 2);
        assert_eq!(config.workspace_catalog_revision, 0);
        assert_eq!(Config::load(&path).unwrap().workspaces.len(), 2);
    }

    #[test]
    fn malformed_root_handles_are_repaired_before_runtime_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let root = dir.path().join("project");
        let mut config = Config {
            workspace_roots: vec![WorkspaceRootEntry {
                handle: "../project".into(),
                root: root.clone(),
            }],
            workspaces: vec![WorkspaceEntry {
                id: "w_project".into(),
                name: "project".into(),
                root: root.clone(),
                folders: vec![WorkspaceFolderEntry {
                    name: "project".into(),
                    root,
                    root_handle: "../project".into(),
                }],
                workspace_file: None,
                removed: false,
                is_git_repo: false,
            }],
            ..Config::default()
        };

        config.prepare_workspaces(&path).unwrap();

        let handle = &config.workspace_roots[0].handle;
        assert!(valid_workspace_root_handle(handle));
        assert_eq!(config.workspaces[0].folders[0].root_handle, *handle);
        assert!(!handle.contains('/'));
    }

    #[test]
    fn private_save_atomically_replaces_the_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        save_private(&path, br#"{"version":1}"#).unwrap();
        save_private(&path, br#"{"version":2}"#).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"version":2}"#);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn workspace_bundle_faults_leave_one_complete_config_and_definition_pair() {
        use file_replace_test_hooks::Step;

        let steps = [
            Step::TempCreated,
            Step::PermissionsSet,
            Step::BodyWritten,
            Step::FileSynced,
            Step::BeforeReplace,
            Step::Replaced,
            Step::DirectorySynced,
        ];
        for target in ["journal", "workspace", "config"] {
            for step in steps {
                if target == "workspace" && step == Step::PermissionsSet {
                    continue;
                }

                let dir = tempfile::tempdir().unwrap();
                let config_path = dir.path().join("config.json");
                let workspace_path = dir.path().join("project.code-workspace");
                let journal = workspace_bundle_journal(&config_path);
                let old_workspace = r#"{"folders":[{"path":"old"}]}"#;
                let next_workspace = r#"{"folders":[{"path":"old"},{"path":"new"}]}"#;
                fs::write(&workspace_path, old_workspace).unwrap();

                let mut current = Config {
                    port: 41_111,
                    ..Config::default()
                };
                current.save(&config_path).unwrap();
                let old_config = current.clone();
                let mut next = old_config.clone();
                next.port = 42_222;

                let failure_path = match target {
                    "journal" => journal.as_path(),
                    "workspace" => workspace_path.as_path(),
                    "config" => config_path.as_path(),
                    _ => unreachable!(),
                };
                file_replace_test_hooks::fail_next_file_replace_at(failure_path, step);

                let source = crate::dataplane::sync::Projection::default();
                let result = current.commit(
                    &config_path,
                    next,
                    &[&source],
                    Some((&workspace_path, old_workspace, next_workspace)),
                    || {},
                );
                let expected_new =
                    target != "workspace" && matches!(step, Step::Replaced | Step::DirectorySynced);
                assert_eq!(result.is_ok(), expected_new, "{target} at {step:?}");

                let saved = Config::load(&config_path).unwrap();
                let expected_workspace = if expected_new {
                    next_workspace
                } else {
                    old_workspace
                };
                let expected_port = if expected_new { 42_222 } else { 41_111 };
                assert_eq!(
                    fs::read_to_string(&workspace_path).unwrap(),
                    expected_workspace,
                    "workspace definition diverged at {target} {step:?}"
                );
                assert_eq!(
                    saved.port, expected_port,
                    "config diverged at {target} {step:?}"
                );
                assert_eq!(
                    current.port, expected_port,
                    "in-memory config diverged at {target} {step:?}"
                );
                assert!(!journal.exists(), "journal retained at {target} {step:?}");
                assert_eq!(
                    source.revision(),
                    u64::from(expected_new),
                    "projection published the wrong bundle state at {target} {step:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn planted_sensitive_symlinks_never_touch_their_external_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let outer = tempfile::tempdir().unwrap();
        let victim_dir = outer.path().join("victim-dir");
        fs::create_dir(&victim_dir).unwrap();
        fs::set_permissions(&victim_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let linked_root = outer.path().join("linked-data");
        symlink(&victim_dir, &linked_root).unwrap();
        assert!(Paths::new(&linked_root).ensure().is_err());
        assert_eq!(
            victim_dir.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );

        let root_with_linked_logs = outer.path().join("data-with-linked-logs");
        fs::create_dir(&root_with_linked_logs).unwrap();
        symlink(&victim_dir, root_with_linked_logs.join("logs")).unwrap();
        assert!(Paths::new(&root_with_linked_logs).ensure().is_err());
        assert_eq!(
            victim_dir.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );

        let root = outer.path().join("real-data");
        fs::create_dir(&root).unwrap();
        let victim_file = outer.path().join("victim.json");
        fs::write(&victim_file, b"outside secret").unwrap();
        fs::set_permissions(&victim_file, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&victim_file, root.join("config.json")).unwrap();
        assert!(Paths::new(&root).ensure().is_err());
        assert_eq!(fs::read(&victim_file).unwrap(), b"outside secret");
        assert_eq!(
            victim_file.metadata().unwrap().permissions().mode() & 0o777,
            0o644
        );

        let path = outer.path().join("published.json");
        let stale_fixed_temp = path.with_extension("json.tmp");
        symlink(&victim_file, &stale_fixed_temp).unwrap();
        save_private(&path, b"new private data").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new private data");
        assert_eq!(fs::read(&victim_file).unwrap(), b"outside secret");
        assert_eq!(
            victim_file.metadata().unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_secrets_are_saved_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.agents.providers.insert(
            "private".into(),
            ProviderConfig {
                api_key: Some("secret".into()),
                ..Default::default()
            },
        );
        config.save(&path).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_data_root_and_secret_files_have_protected_owner_only_dacls() {
        let parent = tempfile::tempdir().unwrap();
        let paths = Paths::new(parent.path().join("data"));
        let nested = paths.logs_dir().join("archive");
        let old_rotation = nested.join("daemon.log.1");
        let old_log = paths.logs_dir().join("old.log");
        fs::create_dir_all(&nested).unwrap();
        fs::write(&old_rotation, b"legacy log").unwrap();
        fs::write(&old_log, b"legacy log").unwrap();
        windows_acl::make_unprotected_for_test(&nested).unwrap();
        windows_acl::make_unprotected_for_test(&old_rotation).unwrap();
        windows_acl::make_unprotected_for_test(&old_log).unwrap();
        paths.ensure().unwrap();
        windows_acl::verify_owner_only(&paths.root, true).unwrap();
        windows_acl::verify_owner_only(&paths.logs_dir(), true).unwrap();
        windows_acl::verify_owner_only(&nested, true).unwrap();
        windows_acl::verify_owner_only(&old_rotation, false).unwrap();
        windows_acl::verify_owner_only(&old_log, false).unwrap();

        let mut config = Config::default();
        config.agents.providers.insert(
            "private".into(),
            ProviderConfig {
                api_key: Some("secret".into()),
                ..Default::default()
            },
        );
        config.save(&paths.config_file()).unwrap();
        config.port = 4242;
        config.save(&paths.config_file()).unwrap();
        assert_eq!(Config::load(&paths.config_file()).unwrap().port, 4242);
        windows_acl::verify_owner_only(&paths.config_file(), false).unwrap();
    }

    #[test]
    fn an_old_config_gets_one_durable_workspace_catalog_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"port":1234}"#).unwrap();

        let mut first = Config::load(&path).unwrap();
        assert!(first.workspace_catalog_generation.is_empty());
        first.prepare_workspaces(&path).unwrap();
        let generation = first.workspace_catalog_generation.clone();
        assert!(generation.starts_with("wcg_"));

        let mut restarted = Config::load(&path).unwrap();
        restarted.prepare_workspaces(&path).unwrap();
        assert_eq!(restarted.workspace_catalog_generation, generation);
    }

    #[test]
    fn a_failed_startup_workspace_commit_keeps_the_old_config() {
        use file_replace_test_hooks::{fail_next_file_replace_at, Step};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let raw = br#"{"port":1234,"workspaces":[{"id":"w1","name":"project","root":"/project","removed":false,"isGitRepo":false}]}"#;
        fs::write(&path, raw).unwrap();
        let mut config = Config::load(&path).unwrap();
        fail_next_private_save(&path);
        assert!(config.prepare_workspaces(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert!(config.workspace_catalog_generation.is_empty());
        assert!(config.workspaces[0].folders.is_empty());

        fail_next_file_replace_at(&path, Step::Replaced);
        config.prepare_workspaces(&path).unwrap();
        let saved = Config::load(&path).unwrap();
        assert_eq!(
            saved.workspace_catalog_generation,
            config.workspace_catalog_generation
        );
        assert_eq!(
            saved.workspaces[0].folders[0].root_handle,
            saved.workspace_roots[0].handle
        );
    }

    #[test]
    fn filesystem_catalog_facts_advance_the_revision_before_upload() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = dir.path().join("config.json");
        let mut config = Config::default();
        config.workspaces.push(WorkspaceEntry {
            id: "w1".into(),
            name: "project".into(),
            root: project.clone(),
            folders: vec![WorkspaceFolderEntry {
                name: "project".into(),
                root: project.clone(),
                root_handle: "r_project".into(),
            }],
            workspace_file: None,
            removed: false,
            is_git_repo: false,
        });

        config.prepare_workspaces(&path).unwrap();
        assert_eq!(config.workspace_catalog_revision, 0);
        std::fs::create_dir(project.join(".git")).unwrap();
        config.prepare_workspaces(&path).unwrap();
        assert!(config.workspaces[0].is_git_repo);
        assert_eq!(config.workspace_catalog_revision, 1);
        config.prepare_workspaces(&path).unwrap();
        assert_eq!(config.workspace_catalog_revision, 1);
    }

    /// The two roots must never be the same tree: uninstall deletes the data
    /// root, and the user's files are not ours to delete.
    #[test]
    fn the_working_folder_is_not_inside_the_data_folder() {
        let paths = Paths {
            root: PathBuf::from("/data/GeneHub"),
            default_workspace: Some(PathBuf::from("/home/me/GeneHub")),
        };
        let workspace = paths.default_workspace.unwrap();
        assert!(!workspace.starts_with(&paths.root));
    }

    #[test]
    fn a_test_gets_an_empty_machine_unless_it_asks_otherwise() {
        assert!(Paths::new("/tmp/whatever").default_workspace.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_data_and_sensitive_subdirectories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("daemon-data");
        // Simulate an older build (or permissive umask) which left the data
        // directory traversable by other local accounts.
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths::new(&root);
        paths.ensure().unwrap();

        for path in [&root, &paths.logs_dir()] {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn machine_identity_is_stable_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let first = MachineState::load_or_create(&path).unwrap();
        let second = MachineState::load_or_create(&path).unwrap();
        assert_eq!(first.machine_id, second.machine_id);
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert!(first.fingerprint().contains('-'));
    }
}

/// Automatic project roots are derived, never copied into this configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileAccessConfig {
    pub additional_directories: Vec<PathBuf>,
    pub revision: u64,
}
