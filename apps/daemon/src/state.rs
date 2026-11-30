//! Everything the request handlers share.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use genehub_proto::{
    AgentSelectionPreferences, ProviderInfo, ProviderSettingsChange, Settings, SpeechCapabilities,
    SpeechRuntimeStatus, SpeechSettings,
};
use tokio::sync::{Mutex, RwLock};

use crate::adapter::registry::Registry;
use crate::adapter::ProviderMap;
use crate::agent_routing::{canonical_tag, tags_fit_groups, BUILTIN_TAGS};
use crate::config::{Config, MachineState, Paths, ProviderConfig};
use crate::dataplane::{object_versions::ObjectView, sync::Projection};
use crate::devices::Devices;
use crate::link::SharedLink;
use crate::pty::Terminals;
use crate::remote::SharedRemote;
use crate::session::{SessionManager, Store, WorkspaceHomes};
use crate::workspace::Workspaces;

pub struct AppState {
    pub(crate) logical_connections: Arc<crate::dataplane::logical_registry::Registry>,
    pub client_debug: crate::client_debug::Broker,
    pub paths: Paths,
    pub config: Arc<RwLock<Config>>,
    pub machine: MachineState,
    /// Serializes every read-modify-write of the durable machine identity.
    /// Link and rendezvous settings share one file and must never overwrite
    /// each other's fields from independently loaded snapshots.
    machine_state_write: Mutex<()>,
    pub registry: Arc<Registry>,
    pub(crate) paired_machines: Projection,
    pub(crate) transfers: Arc<crate::cli_front::TransferRegistry>,
    pub(crate) hosted_routes: Arc<std::sync::Mutex<crate::cli_front::HostedRoutes>>,
    pub(crate) settings_sync: Projection,
    pub(crate) hub_sync: crate::dataplane::sync::Projection,
    pub speech: Arc<crate::speech::SpeechBroker>,
    pub sessions: SessionManager,
    pub workspaces: Workspaces,
    pub(crate) provider_operations:
        std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>,
    pub terminals: Arc<Terminals>,
    /// What each session's agent has left running.
    pub processes: Arc<crate::processes::Processes>,
    /// Timer hooks: how each project's hook files last ran. The files are the
    /// registry; this only remembers outcomes, in memory.
    pub hooks: Arc<crate::hooks::Hooks>,
    /// Bounded categorical facts safe for explicit feedback attachment.
    pub diagnostics: Arc<crate::diagnostics::Diagnostics>,
    pub(crate) instance_id: String,
    pub version: String,
    /// Owner-only token used to mint loopback control proofs.
    pub token: String,
    /// Who may reach this machine from outside. The judge of that question is
    /// this list, not a relay and not a control plane.
    pub devices: Devices,
    /// This machine's relationship with a Hub. Set once, right after the state
    /// exists, because the link needs the state to serve relayed clients.
    pub link: std::sync::OnceLock<SharedLink>,
    pub(crate) static_preview: Arc<crate::static_preview::Manager>,
    /// The rendezvous relay this machine waits at, if any. Set alongside the
    /// link and for the same reason.
    pub remote: std::sync::OnceLock<SharedRemote>,
    /// Terminal output for every connected client.
    ///
    /// Set from outside because it is created with the listener, after this
    /// state exists. Only terminal frames travel here: a burst of output may
    /// outrun a slow client without affecting its state subscriptions.
    /// What each provider answered when asked for its models. See `discover`.
    models: ObjectView<String, String, Discovery>,
    /// Raised when a local client asks the daemon to stop.
    ///
    /// Signals are the natural way to say this and Windows has no equivalent
    /// that reaches a windowless child, so the desktop shell there would have
    /// to kill the process and skip every bit of cleanup. Asking over the same
    /// loopback connection it already uses works the same everywhere.
    pub shutdown: Arc<tokio::sync::Notify>,
    /// Raised after a host-owned signed guest apply. The run loop returns
    /// `Exit::Reload`; sessions and child processes are dropped.
    pub reload: Arc<tokio::sync::Notify>,
}

pub type Shared = Arc<AppState>;

/// One provider's answer, and what it was asked.
#[derive(Clone)]
struct Discovery {
    /// The key, address and dialect this answer belongs to.
    question: DiscoveryQuestion,
    models: Vec<String>,
    capabilities: std::collections::BTreeMap<String, genehub_proto::ModelCapabilities>,
    problem: Option<String>,
    at: std::time::Instant,
}

impl Discovery {
    fn still_current(&self) -> bool {
        // A list that came back is kept for as long as the process lives; a
        // failure is retried after a minute. Providers do not add models while
        // someone is looking at the picker, but keys get pasted correctly on the
        // second try.
        self.problem.is_none() || self.at.elapsed() < std::time::Duration::from_secs(60)
    }
}

type ProviderDiscoveries = std::collections::HashMap<String, Discovery>;
type DiscoveryQuestion = (String, crate::provider::Dialect, String);

#[derive(Clone)]
struct SettingsFacts {
    lan_enabled: bool,
    speech: SpeechSettings,
    agent_preferences: Option<AgentSelectionPreferences>,
}

/// A model-list response belongs to one exact endpoint, dialect and credential.
fn question_for(id: &str, config: &ProviderConfig) -> DiscoveryQuestion {
    let resolved = crate::provider::resolve(id, config);
    (
        resolved.base_url.unwrap_or_default(),
        resolved.dialect,
        config.api_key.clone().unwrap_or_default(),
    )
}

/// Admit models and capabilities from the same discovery response.
fn apply_discovery(provider: &mut ProviderConfig, found: Option<&Discovery>) {
    let found = found.filter(|_| provider.models.is_empty());
    provider.problem = found.and_then(|found| found.problem.clone());
    if let Some(found) = found {
        provider.models.clone_from(&found.models);
        provider.discovered.clone_from(&found.capabilities);
    }
}

fn provider_info(id: &str, provider: &ProviderConfig, found: Option<&Discovery>) -> ProviderInfo {
    let resolved = crate::provider::resolve(id, provider);
    let mut provider = provider.clone();
    apply_discovery(&mut provider, found);
    let capabilities: std::collections::BTreeMap<_, _> = provider
        .models
        .iter()
        .chain(provider.model_capabilities.keys())
        .map(|model| {
            (
                model.clone(),
                crate::capabilities::info(id, &provider, model),
            )
        })
        .collect();
    ProviderInfo {
        id: id.into(),
        has_api_key: provider
            .api_key
            .as_deref()
            .is_some_and(|key| !key.is_empty()),
        base_url: resolved.base_url,
        label: resolved.label,
        dialect: resolved.dialect.as_str().to_string(),
        custom: resolved.custom,
        model_inputs: Some(
            capabilities
                .iter()
                .filter_map(|(model, info)| Some((model.clone(), info.effective.inputs.clone()?)))
                .collect(),
        ),
        model_capabilities: Some(capabilities),
        models: provider.models,
        problem: provider.problem,
    }
}

impl AppState {
    pub async fn build(paths: Paths) -> Result<Shared> {
        paths.ensure()?;
        let config_path = paths.config_file();
        let mut config = Config::load(&config_path)?;
        config.prepare_workspaces(&config_path)?;
        let machine = MachineState::load_or_create(&paths.state_file())?;
        let devices = Devices::load(paths.devices_file());

        // The front door owns the shared data layout; the daemon owns the
        // product Skill subtree and the exact CLI binding exposed to Agents.
        let skills_dir = crate::skills::builtin_skills_dir(&paths.root);
        let _ = crate::skills::materialize(&skills_dir);
        let front_door_cli = crate::skills::front_door_cli_from_env();
        if front_door_cli.is_none() {
            tracing::warn!(
                "GENEHUB_CLI is unavailable or not absolute; Agent sessions will not guess a channel command"
            );
        }
        let registry = Arc::new(Registry::new(&paths.root, front_door_cli.clone()));
        // Sessions are stored inside their workspace, so the store reaches disk
        // only through what the workspace registry has published.
        let homes = WorkspaceHomes::default();
        let store = Store::new(homes.clone());
        let diagnostics = Arc::new(crate::diagnostics::Diagnostics::new());
        let sessions =
            SessionManager::new_with_diagnostics(store, registry.clone(), diagnostics.clone())
                .with_builtin_skills(skills_dir, front_door_cli.clone());

        let config = Arc::new(RwLock::new(config));
        let workspaces = Workspaces::new_with_projection(
            config.clone(),
            config_path,
            homes,
            crate::dataplane::sync::Projection::with_dependent(sessions.summary_source()),
        );
        workspaces.load().await;
        sessions.follow_workspace_config(config.clone());
        if let Some(root) = paths.default_workspace.clone() {
            // A home directory that cannot be written to is unusual but not
            // fatal: the user can still open a folder by hand, and refusing to
            // start would take that from them too.
            if let Err(error) = workspaces.ensure_default(&root).await {
                tracing::warn!(%error, "no default workspace");
            }
        }

        let processes = sessions.processes();
        let terminals = Terminals::new();
        let settings_sync = Projection::default();

        let state = Arc::new(AppState {
            logical_connections: Arc::new(crate::dataplane::logical_registry::Registry::default()),
            transfers: Arc::new(crate::cli_front::TransferRegistry::new(
                paths.root.join("transfers"),
            )),
            hosted_routes: Default::default(),
            paired_machines: Default::default(),
            paths,
            config,
            machine,
            machine_state_write: Mutex::new(()),
            registry,
            models: settings_sync.object_rows("provider.discovery"),
            settings_sync,
            hub_sync: Default::default(),
            speech: Arc::new(crate::speech::SpeechBroker::new()),
            sessions,
            workspaces,
            provider_operations: Default::default(),
            terminals,
            processes,
            hooks: crate::hooks::Hooks::new(front_door_cli),
            diagnostics,
            client_debug: crate::client_debug::Broker::default(),
            instance_id: uuid::Uuid::new_v4().to_string(),
            version: crate::version::product_version(),
            token: uuid::Uuid::new_v4().simple().to_string(),
            devices,
            link: std::sync::OnceLock::new(),
            static_preview: Default::default(),
            remote: std::sync::OnceLock::new(),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            reload: Arc::new(tokio::sync::Notify::new()),
        });
        // Script Agents ask for the providers a person configured by id; the
        // daemon answers from its own state, never from a copy.
        let weak = Arc::downgrade(&state);
        state.registry.set_provider_lookup(Arc::new(move || {
            let weak = weak.clone();
            Box::pin(async move {
                match weak.upgrade() {
                    Some(state) => state.providers().await,
                    None => Default::default(),
                }
            })
        }));
        Ok(state)
    }

    /// Commit the machine file once and publish any affected views after installation.
    pub(crate) async fn commit_machine_state<T, R>(
        &self,
        sources: &[&crate::dataplane::sync::Projection],
        mutate: impl FnOnce(&mut MachineState) -> Result<T>,
        install: impl FnOnce(T) -> R,
    ) -> Result<R> {
        let _guard = self.machine_state_write.lock().await;
        crate::dataplane::sync::Projection::commit_confirmed_many(
            sources,
            || {
                let path = self.paths.state_file();
                let mut machine = MachineState::load(&path)?;
                let result = mutate(&mut machine)?;
                machine.save(&path)?;
                Ok(result)
            },
            install,
        )
    }

    /// Providers as everything downstream should see them: address filled in,
    /// models known.
    ///
    /// Resolved here rather than by each adapter and by the agent, because that
    /// is how a DeepSeek key ended up at OpenAI — three places deciding what a
    /// missing address means, one of them by falling back to a vendor URL. What
    /// comes out of here either has an address or has no models, and an adapter
    /// never has to guess.
    pub async fn providers(&self) -> ProviderMap {
        let (stored, discovered, _) = self.observed_settings().await;
        stored
            .into_iter()
            .map(|(id, mut config)| {
                let resolved = crate::provider::resolve(&id, &config);
                let credential_problem =
                    if config.api_key.as_deref().is_some_and(|key| !key.is_empty()) {
                        resolved
                            .base_url
                            .as_deref()
                            .and_then(|url| crate::provider::validate_credential_url(url).err())
                            .map(|error| format!("{error:#}"))
                    } else {
                        None
                    };
                config.discovered.clear();
                if let Some(problem) = credential_problem {
                    config.base_url = None;
                    config.models.clear();
                    config.problem = Some(problem);
                } else {
                    config.base_url = resolved.base_url;
                    apply_discovery(&mut config, discovered.get(&id));
                }
                config.label = Some(resolved.label);
                config.dialect = Some(resolved.dialect.as_str().to_string());
                (id, config)
            })
            .collect()
    }

    pub async fn configured_providers(&self) -> Vec<ProviderInfo> {
        self.config
            .read()
            .await
            .agents
            .providers
            .iter()
            .map(|(id, provider)| provider_info(id, provider, None))
            .collect()
    }

    pub(crate) async fn agent_preferences(&self) -> AgentSelectionPreferences {
        self.config
            .read()
            .await
            .agent_preferences
            .clone()
            .unwrap_or_default()
    }

    pub async fn settings(&self) -> Settings {
        let (stored, discovered, facts) = self.observed_settings().await;
        Settings {
            presets: crate::provider::presets(),
            providers: stored
                .iter()
                .map(|(id, provider)| provider_info(id, provider, discovered.get(id)))
                .collect(),
            lan_enabled: facts.lan_enabled,
            speech: Some(facts.speech),
            agent_preferences: facts.agent_preferences,
        }
    }

    /// Execution and the settings page share one cut of configuration and discovery.
    async fn observed_settings(&self) -> (ProviderMap, ProviderDiscoveries, SettingsFacts) {
        self.settings_sync
            .query(Some("settings.confirmed"), |revision| async move {
                let (stored, facts) = {
                    let config = self.config.read().await;
                    (
                        config.agents.providers.clone(),
                        SettingsFacts {
                            lan_enabled: config.lan_enabled,
                            speech: crate::speech::settings(&config.speech),
                            agent_preferences: config.agent_preferences.clone(),
                        },
                    )
                };
                let discovered = self.discover(revision, &stored).await;
                Ok::<_, std::convert::Infallible>((stored, discovered, facts))
            })
            .await
            .unwrap()
    }

    async fn write_settings<T>(&self, update: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let mut current = self.config.write().await;
        let mut next = current.clone();
        let result = update(&mut next)?;
        self.commit_settings(&mut current, next)?;
        Ok(result)
    }

    pub(crate) fn commit_settings(&self, current: &mut Config, next: Config) -> Result<()> {
        let agents = &self.registry.projection;
        let providers_changed = current.agents.providers != next.agents.providers;
        let agents_changed =
            providers_changed || current.agent_preferences != next.agent_preferences;
        let source = if providers_changed {
            &agents.native
        } else {
            &agents.view
        };
        let sources = [&self.settings_sync, source];
        let forgotten: Vec<_> = current
            .agents
            .providers
            .keys()
            .filter(|id| !next.agents.providers.contains_key(*id))
            .cloned()
            .collect();
        current.commit(
            &self.paths.config_file(),
            next,
            &sources[..1 + usize::from(agents_changed)],
            None,
            || {
                for id in forgotten {
                    self.models.evict(&id);
                }
            },
        )
    }

    pub async fn set_agent_preferences(
        &self,
        preferences: AgentSelectionPreferences,
    ) -> Result<()> {
        validate_agent_preferences(&preferences)?;
        self.write_settings(|config| {
            config.agent_preferences = Some(preferences);
            Ok(())
        })
        .await
    }

    pub async fn speech_capabilities(&self) -> SpeechCapabilities {
        let config = self.config.read().await.speech.clone();
        self.speech.capabilities(&config).await
    }

    pub async fn probe_speech_runtime(&self) -> SpeechRuntimeStatus {
        let config = self.config.read().await.speech.clone();
        self.speech.probe(&config).await
    }

    pub async fn configure_speech_runtime(
        &self,
        genehub_proto::SpeechRuntimeChange { command, args }: genehub_proto::SpeechRuntimeChange,
    ) -> Result<SpeechCapabilities> {
        let args = args.unwrap_or_default();
        let registration = match command {
            Some(command) => Some(self.speech.validate_registration(command, args).await?),
            None if args.is_empty() => None,
            None => anyhow::bail!("移除 runtime 时不能提供参数"),
        };
        let (runtime, confirmed) = registration.unzip();
        let applied = self
            .write_settings(|config| {
                if runtime.is_some() {
                    config.speech.stub_enabled = false;
                }
                config.speech.runtime = runtime;
                Ok(config.speech.clone())
            })
            .await?;
        Ok(match confirmed {
            Some(capabilities) => capabilities,
            None => self.speech.capabilities(&applied).await,
        })
    }

    pub async fn set_qwen3_speech(
        &self,
        genehub_proto::SpeechPreferences {
            stub_enabled,
            context_enabled,
            pinned_terms,
            language_hints,
            collect_corrections,
            workspace_id,
        }: genehub_proto::SpeechPreferences,
    ) -> Result<()> {
        let (pinned_terms, language_hints) =
            crate::speech::validate_settings(pinned_terms, language_hints)?;
        if collect_corrections && workspace_id.is_none() {
            anyhow::bail!("开启纠正收集时必须选择一个工作区");
        }
        if let Some(workspace_id) = workspace_id.as_deref() {
            self.workspaces.get(workspace_id).await?;
        }
        self.write_settings(|config| {
            if let Some(stub_enabled) = stub_enabled {
                config.speech.stub_enabled = stub_enabled;
            }
            config.speech.context_enabled = context_enabled;
            config.speech.pinned_terms = pinned_terms;
            config.speech.language_hints = language_hints;
            if let Some(workspace_id) = workspace_id {
                config
                    .speech
                    .correction_workspaces
                    .retain(|configured| configured != &workspace_id);
                if collect_corrections {
                    config.speech.correction_workspaces.push(workspace_id);
                    config.speech.correction_workspaces.sort();
                    config.speech.correction_workspaces.dedup();
                }
            }
            Ok(())
        })
        .await
    }

    /// Asks every configured provider for its models, once per set of details.
    ///
    /// Cached against the key, address and dialect it was asked with, so editing
    /// any of them asks again and nothing else does. That is also why there is no
    /// "refresh" button and no expiry to tune: the answer only changes when the
    /// question does, or when the provider adds a model — and for that, restart.
    ///
    /// A failure is cached too, for a minute. Otherwise a rejected key means
    /// every settings page load and every session start pays a timeout again.
    async fn discover(&self, revision: u64, stored: &ProviderMap) -> ProviderDiscoveries {
        let queries = stored.iter().filter(|(_, config)| config.models.is_empty());
        let observations = futures_util::future::join_all(queries.map(|(id, config)| async move {
            let question = question_for(id, config);
            let known = self
                .models
                .get(id)
                .filter(|found| found.question == question && found.still_current());
            if let Some(known) = known {
                return (id.clone(), known);
            }

            let (listed, problem) = match crate::provider::list_models(id, config).await {
                Ok(listed) => (listed, None),
                Err(error) => (Vec::new(), Some(format!("{error:#}"))),
            };
            let discovered = Discovery {
                question,
                models: listed.iter().map(|model| model.id.clone()).collect(),
                capabilities: listed
                    .into_iter()
                    .filter(|model| !model.capabilities.is_empty())
                    .map(|model| (model.id, model.capabilities))
                    .collect(),
                problem,
                at: std::time::Instant::now(),
            };
            // Admit the discovery at the same settings revision that supplied its configuration.
            let _ = self.settings_sync.commit_at(revision, || {
                self.models
                    .put_in_commit(id.clone(), id.clone(), discovered.clone(), &[]);
                Ok::<_, std::convert::Infallible>(((), false))
            });
            (id.clone(), discovered)
        }))
        .await;
        observations.into_iter().collect()
    }

    /// Stores a provider credential and persists it.
    ///
    /// An empty key clears the entry rather than storing a blank one: a stored
    /// empty string would read as "configured" everywhere and fail only at the
    /// moment the user runs a task.
    pub(crate) async fn change_provider(&self, change: ProviderSettingsChange) -> Result<()> {
        match change {
            ProviderSettingsChange::Forget { provider_id } => {
                self.forget_provider(&provider_id).await
            }
            ProviderSettingsChange::Set {
                provider_id,
                api_key,
                base_url,
                label,
                dialect,
                models,
                model_inputs,
                model_capabilities,
            } => {
                self.write_settings(|config| {
                    let mut entry = config
                        .agents
                        .providers
                        .get(&provider_id)
                        .cloned()
                        .unwrap_or_default();
                    let old_endpoint = crate::provider::resolve(&provider_id, &entry);
                    let supplied_key = api_key.is_some();
                    if let Some(key) = api_key {
                        entry.api_key = (!key.is_empty()).then_some(key);
                    }
                    if let Some(url) = base_url {
                        entry.base_url = (!url.is_empty()).then_some(url);
                    }
                    if let Some(label) = label {
                        entry.label = (!label.is_empty()).then_some(label);
                    }
                    if let Some(dialect) = dialect {
                        entry.dialect = (!dialect.is_empty()).then_some(dialect);
                    }
                    if let Some(models) = models {
                        entry.models = models.into_iter().filter(|m| !m.is_empty()).collect();
                    }
                    // The older field, from clients that only know the media boxes.
                    if let Some(model_inputs) = model_inputs {
                        for (model, inputs) in model_inputs {
                            entry.model_capabilities.entry(model).or_default().inputs =
                                Some(inputs);
                        }
                    }
                    if let Some(model_capabilities) = model_capabilities {
                        for (model, capabilities) in model_capabilities {
                            if capabilities.is_empty() {
                                entry.model_capabilities.remove(&model);
                            } else {
                                entry.model_capabilities.insert(model, capabilities);
                            }
                        }
                    }
                    let new_endpoint = crate::provider::resolve(&provider_id, &entry);
                    if !supplied_key
                        && (new_endpoint.base_url != old_endpoint.base_url
                            || new_endpoint.dialect != old_endpoint.dialect)
                    {
                        // A metadata-only update must never move an existing key to another endpoint.
                        crate::capabilities::retarget(&mut entry);
                    }
                    let dialect = new_endpoint.dialect;
                    crate::capabilities::validate("*", &entry.model_defaults, dialect)?;
                    for (model, capabilities) in &entry.model_capabilities {
                        crate::capabilities::validate(model, capabilities, dialect)?;
                    }
                    if entry.api_key.as_deref().is_some_and(|key| !key.is_empty()) {
                        if let Some(url) = crate::provider::resolve(&provider_id, &entry).base_url {
                            crate::provider::validate_credential_url(&url)?;
                        }
                    }
                    config.agents.providers.insert(provider_id, entry);
                    Ok(())
                })
                .await
            }
        }
    }

    /// Drops a provider entirely. Only ones the user added: removing `deepseek`
    /// would leave a row that comes back on the next start, which reads as a bug.
    async fn forget_provider(&self, provider_id: &str) -> Result<()> {
        self.write_settings(|config| {
            if config
                .agents
                .providers
                .get(provider_id)
                .is_some_and(|entry| !crate::provider::resolve(provider_id, entry).custom)
            {
                anyhow::bail!("{provider_id} 是内置的，只能清空它的 Key");
            }
            config.agents.providers.remove(provider_id);
            Ok(())
        })
        .await
    }

    /// Publishes the loopback address and token for same-machine clients.
    ///
    /// A file rather than a fixed port because the port is chosen at startup,
    /// and a fixed one collides the moment a second instance or another app
    /// wants it.
    pub fn publish_endpoint(&self, port: u16) -> Result<PathBuf> {
        let path = self.paths.endpoint_file();
        let body = serde_json::json!({
            "port": port,
            "token": self.token,
            "machineId": self.machine.machine_id,
            "fingerprint": self.machine.fingerprint(),
            "pid": crate::host_pid::current(),
        });
        crate::config::save_private(&path, serde_json::to_string_pretty(&body)?.as_bytes())?;
        Ok(path)
    }
}

fn validate_agent_preferences(preferences: &AgentSelectionPreferences) -> Result<()> {
    if preferences.runtimes.len() > 64 {
        anyhow::bail!("最多记住 64 个 Agent 的运行设置");
    }
    for (agent_id, runtime) in &preferences.runtimes {
        validate_id("Agent", agent_id, 128)?;
        if let Some(effort_id) = &runtime.effort_id {
            validate_id("思考强度", effort_id, 128)?;
        }
        if let Some(mode_id) = &runtime.mode_id {
            validate_id("权限", mode_id, 128)?;
        }
        if runtime.runtime_values.len() > 16 {
            anyhow::bail!("一个 Agent 最多记住 16 个运行参数");
        }
        for (axis_id, value_id) in &runtime.runtime_values {
            validate_id("运行参数", axis_id, 128)?;
            validate_id("运行参数值", value_id, 128)?;
        }
    }
    if preferences.model_profiles.len() > 512 {
        anyhow::bail!("最多保存 512 组 Agent 与模型画像");
    }
    if preferences.disabled_agent_ids.len() > 64 {
        anyhow::bail!("最多停用 64 个 Agent");
    }
    let mut disabled_agents = std::collections::BTreeSet::new();
    for agent_id in &preferences.disabled_agent_ids {
        validate_id("Agent", agent_id, 128)?;
        if !disabled_agents.insert(agent_id.trim().to_lowercase()) {
            anyhow::bail!("不能重复停用同一个 Agent");
        }
    }
    validate_tag_groups(preferences)?;
    let mut profiles = std::collections::BTreeSet::new();
    for profile in &preferences.model_profiles {
        validate_id("Agent", &profile.agent_id, 128)?;
        if disabled_agents.contains(&profile.agent_id.trim().to_lowercase()) {
            anyhow::bail!("已停用的 Agent 不能保留模型画像");
        }
        if let Some(model_id) = &profile.model_id {
            validate_id("模型", model_id, 512)?;
        }
        if let Some(display_name) = &profile.display_name {
            let display_name = display_name.trim();
            if display_name.is_empty()
                || display_name.chars().count() > 80
                || display_name.chars().any(char::is_control)
            {
                anyhow::bail!("模型显示名不能为空、不能包含控制字符且不能超过 80 个字符");
            }
        }
        validate_tags(&profile.tags, true)?;
        validate_tag_group_selection(&profile.tags, preferences)?;
        if !profiles.insert((&profile.agent_id, &profile.model_id)) {
            anyhow::bail!("不能重复保存同一个 Agent 与模型画像");
        }
    }
    validate_tags(&preferences.selected_tags, false)?;
    validate_tag_group_selection(&preferences.selected_tags, preferences)?;
    Ok(())
}

fn validate_tag_groups(preferences: &AgentSelectionPreferences) -> Result<()> {
    if preferences.tag_groups.len() > 32 {
        anyhow::bail!("最多配置 32 个标签组");
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut grouped_tags = std::collections::BTreeSet::new();
    for group in &preferences.tag_groups {
        validate_id("标签组", &group.id, 64)?;
        validate_id("标签组名称", &group.label, 40)?;
        if group.id.trim().eq_ignore_ascii_case("builtin-intelligence") {
            anyhow::bail!("自定义标签组不能使用内置标签组标识");
        }
        if !ids.insert(group.id.trim().to_lowercase()) {
            anyhow::bail!("标签组标识不能重复");
        }
        if group.tags.len() > 64 {
            anyhow::bail!("一个标签组最多包含 64 个标签");
        }
        validate_tags(&group.tags, false)?;
        for tag in &group.tags {
            let key = canonical_tag(tag).to_lowercase();
            if BUILTIN_TAGS
                .iter()
                .any(|builtin| builtin.eq_ignore_ascii_case(&key))
            {
                anyhow::bail!("内置标签不能加入自定义标签组");
            }
            if !grouped_tags.insert(key) {
                anyhow::bail!("同一个标签只能属于一个标签组");
            }
        }
    }
    Ok(())
}

fn validate_tag_group_selection(
    tags: &[String],
    preferences: &AgentSelectionPreferences,
) -> Result<()> {
    anyhow::ensure!(
        tags_fit_groups(tags, preferences),
        "同一个标签组只能选择一个标签"
    );
    Ok(())
}

fn validate_tags(tags: &[String], required: bool) -> Result<()> {
    if required && tags.is_empty() {
        anyhow::bail!("每组 Agent 与模型至少需要 1 个标签");
    }
    if tags.len() > 4 {
        anyhow::bail!("最多选择 4 个标签");
    }
    let mut seen = std::collections::BTreeSet::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() || tag.chars().count() > 40 || tag.chars().any(char::is_control) {
            anyhow::bail!("标签不能为空、不能包含控制字符且不能超过 40 个字符");
        }
        if !seen.insert(tag.to_lowercase()) {
            anyhow::bail!("同一组设置不能重复标签");
        }
    }
    Ok(())
}

fn validate_id(label: &str, value: &str, max_chars: usize) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > max_chars {
        anyhow::bail!("{label} 标识不能为空且不能超过 {max_chars} 个字符");
    }
    Ok(())
}

#[cfg(test)]
mod machine_state_tests {
    use super::*;
    use crate::config::{Enrollment, Rendezvous};

    #[test]
    fn tag_settings_enforce_profile_identity_and_tag_bounds() {
        let profile =
            |agent: &str, model: &str, tags: Vec<&str>| genehub_proto::AgentModelProfile {
                agent_id: agent.into(),
                model_id: Some(model.into()),
                display_name: None,
                tags: tags.into_iter().map(str::to_string).collect(),
                cost: Some(genehub_proto::AgentCostLevel::Medium),
            };
        let mut preferences = AgentSelectionPreferences {
            model_profiles: vec![profile(
                "codex",
                "model",
                vec!["Max", "图片理解", "视频理解", "私有"],
            )],
            ..AgentSelectionPreferences::default()
        };
        validate_agent_preferences(&preferences).expect("four distinct tags are valid");

        preferences.model_profiles[0].tags.push("第五个".into());
        let too_many = validate_agent_preferences(&preferences)
            .expect_err("a fifth tag must be rejected")
            .to_string();
        assert!(too_many.contains("最多选择 4"), "{too_many}");

        preferences.model_profiles = vec![
            profile("codex", "model", vec!["Flash"]),
            profile("codex", "model", vec!["Pro"]),
        ];
        let duplicate = validate_agent_preferences(&preferences)
            .expect_err("the same exact profile cannot be saved twice")
            .to_string();
        assert!(duplicate.contains("不能重复"), "{duplicate}");

        preferences.model_profiles = vec![profile("codex", "model", vec!["Flash"])];
        preferences.disabled_agent_ids = vec!["codex".into()];
        let disabled = validate_agent_preferences(&preferences)
            .expect_err("a disabled Agent cannot retain a route")
            .to_string();
        assert!(disabled.contains("已停用"), "{disabled}");

        preferences.disabled_agent_ids.clear();
        preferences.model_profiles[0].display_name = Some("bad\nname".into());
        let display_name = validate_agent_preferences(&preferences)
            .expect_err("a display name cannot contain controls")
            .to_string();
        assert!(display_name.contains("模型显示名"), "{display_name}");
    }

    #[test]
    fn tag_settings_enforce_builtin_and_custom_group_exclusivity() {
        let profile = |tags: Vec<&str>| genehub_proto::AgentModelProfile {
            agent_id: "codex".into(),
            model_id: Some("model".into()),
            display_name: None,
            tags: tags.into_iter().map(str::to_string).collect(),
            cost: Some(genehub_proto::AgentCostLevel::Medium),
        };
        let mut preferences = AgentSelectionPreferences {
            model_profiles: vec![profile(vec!["Max", "Pro"])],
            ..Default::default()
        };
        let builtin = validate_agent_preferences(&preferences)
            .expect_err("Max and Pro belong to one exclusive group")
            .to_string();
        assert!(builtin.contains("只能选择一个"), "{builtin}");

        preferences.tag_groups = vec![genehub_proto::AgentTagGroup {
            id: "quality".into(),
            label: "质量".into(),
            tags: vec!["审慎".into(), "快速".into()],
        }];
        preferences.model_profiles = vec![profile(vec!["Flash", "审慎", "快速"])];
        let custom = validate_agent_preferences(&preferences)
            .expect_err("a custom group is exclusive too")
            .to_string();
        assert!(custom.contains("只能选择一个"), "{custom}");

        preferences.tag_groups[0].tags = vec!["été".into(), "soir".into()];
        preferences.model_profiles = vec![profile(vec!["ÉTÉ", "SOIR"])];
        let unicode = validate_agent_preferences(&preferences)
            .expect_err("custom tags use the same Unicode case matching as dispatch")
            .to_string();
        assert!(unicode.contains("只能选择一个"), "{unicode}");

        preferences.model_profiles = vec![profile(vec!["Flush", "Flash"])];
        let alias = validate_agent_preferences(&preferences)
            .expect_err("the legacy tier spelling claims the same group")
            .to_string();
        assert!(alias.contains("只能选择一个"), "{alias}");

        preferences.tag_groups = vec![genehub_proto::AgentTagGroup {
            id: "builtin-intelligence".into(),
            label: "冲突".into(),
            tags: vec!["自定义".into()],
        }];
        preferences.model_profiles.clear();
        let reserved = validate_agent_preferences(&preferences)
            .expect_err("the built-in group id is reserved")
            .to_string();
        assert!(reserved.contains("内置标签组标识"), "{reserved}");
    }

    #[tokio::test]
    async fn independent_machine_state_updates_merge_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let state_path = paths.state_file();
        let state = AppState::build(paths).await.unwrap();
        let enrollment = Enrollment {
            hub_url: "https://hub.example".into(),
            machine_id: "mch_test".into(),
            daemon_id: "dmn_test".into(),
            secret: "secret".into(),
            workspace_catalog_generation: Some("wcg_test".into()),
        };
        let rendezvous = Rendezvous {
            relay_url: "https://self-hosted.example".into(),
            join_token: Some("join".into()),
            channel_count: 1,
        };

        let hub_views = [&state.hub_sync];
        let relay_views = [&state.devices.projection];
        let (hub, remote) = tokio::join!(
            state.commit_machine_state(
                &hub_views,
                |machine| {
                    machine.enrollment = Some(enrollment);
                    Ok(())
                },
                |()| {},
            ),
            state.commit_machine_state(
                &relay_views,
                |machine| {
                    machine.rendezvous = Some(rendezvous);
                    Ok(())
                },
                |()| {},
            ),
        );
        hub.unwrap();
        remote.unwrap();
        let persisted = MachineState::load(&state_path).unwrap();
        assert!(persisted.enrollment.is_some());
        assert!(persisted.rendezvous.is_some());
        assert_eq!(state.hub_sync.revision(), 1);
        assert_eq!(state.devices.projection.revision(), 1);
    }

    #[tokio::test]
    async fn settings_commit_selects_agent_sources_from_persisted_changes() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::build(Paths::new(dir.path())).await.unwrap();
        let settings = &state.settings_sync;
        let agents = &state.registry.projection;
        let revisions = || {
            (
                settings.revision(),
                agents.view.revision(),
                agents.native.revision(),
            )
        };
        let (saved, view, native) = revisions();

        let preferences = AgentSelectionPreferences {
            selected_tags: vec!["Pro".into()],
            ..Default::default()
        };
        state
            .set_agent_preferences(preferences.clone())
            .await
            .unwrap();
        assert_eq!(revisions(), (saved + 1, view + 1, native));
        state.set_agent_preferences(preferences).await.unwrap();
        assert_eq!(revisions(), (saved + 2, view + 1, native));

        state
            .write_settings(|config| {
                config
                    .agents
                    .providers
                    .insert("fixture".into(), ProviderConfig::default());
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(revisions(), (saved + 3, view + 2, native + 1));
        state
            .write_settings(|config| {
                config.lan_enabled = !config.lan_enabled;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(revisions(), (saved + 4, view + 2, native + 1));
    }

    #[tokio::test]
    async fn storing_a_provider_cannot_send_its_key_over_non_loopback_http() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::build(Paths::new(dir.path())).await.unwrap();

        let result = state
            .change_provider(ProviderSettingsChange::Set {
                provider_id: "private".into(),
                api_key: Some("sk-secret".into()),
                base_url: Some("http://192.168.1.20:8080/v1".into()),
                label: None,
                dialect: None,
                models: Some(vec!["model".into()]),
                model_inputs: None,
                model_capabilities: None,
            })
            .await;
        assert!(result.is_err());
        assert!(!state
            .config
            .read()
            .await
            .agents
            .providers
            .contains_key("private"));
    }

    #[tokio::test]
    async fn an_unsafe_provider_from_legacy_config_never_reaches_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        paths.ensure().unwrap();
        let mut config = Config::default();
        config.agents.providers.insert(
            "private".into(),
            ProviderConfig {
                api_key: Some("sk-secret".into()),
                base_url: Some("http://192.168.1.20:8080/v1".into()),
                models: vec!["model".into()],
                ..Default::default()
            },
        );
        config.save(&paths.config_file()).unwrap();
        let state = AppState::build(paths).await.unwrap();

        let provider = state.providers().await.remove("private").unwrap();
        assert!(provider.base_url.is_none());
        assert!(provider.models.is_empty());
        assert!(provider.problem.as_deref().unwrap().contains("https"));
    }

    #[tokio::test]
    async fn a_late_discovery_cannot_replace_models_from_a_new_endpoint() {
        late_discovery(false).await;
    }

    #[tokio::test]
    async fn a_forgotten_provider_cannot_adopt_a_response_from_before_readding_it() {
        late_discovery(true).await;
    }

    use tokio::sync::oneshot;

    type ProviderReadGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    async fn model_endpoint(responses: Vec<(&'static str, Option<ProviderReadGate>)>) -> String {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (model, gate) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    assert!(socket.read(&mut request).await.unwrap() > 0);
                    if let Some((entered, release)) = gate {
                        entered.send(()).unwrap();
                        release.await.unwrap();
                    }
                    let body = serde_json::json!({"data": [{"id": model}]}).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn settings_and_execution_share_one_confirmed_probe() {
        let (entered, accepted) = oneshot::channel();
        let (release, model) = oneshot::channel();
        let url = model_endpoint(vec![("shared-model", Some((entered, model)))]).await;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        paths.ensure().unwrap();
        let mut config = Config::default();
        config.agents.providers.insert(
            "route".into(),
            ProviderConfig {
                api_key: Some("test-key".into()),
                base_url: Some(url),
                ..Default::default()
            },
        );
        config.save(&paths.config_file()).unwrap();
        let state = AppState::build(paths).await.unwrap();

        let reader = state.clone();
        let routing = tokio::spawn(async move { reader.providers().await });
        tokio::time::timeout(std::time::Duration::from_secs(5), accepted)
            .await
            .unwrap()
            .unwrap();
        let mut settings = std::pin::pin!(state.settings());
        assert!(futures_util::poll!(&mut settings).is_pending());
        release.send(()).unwrap();
        assert_eq!(routing.await.unwrap()["route"].models, ["shared-model"]);
        let row = settings
            .await
            .providers
            .into_iter()
            .find(|provider| provider.id == "route")
            .unwrap();
        assert_eq!(row.models, ["shared-model"]);
        assert!(row.problem.is_none());
    }

    async fn late_discovery(recreate: bool) {
        let (entered, old_waiting) = oneshot::channel();
        let (release, old_answer) = oneshot::channel();
        let old_response = ("old-model", Some((entered, old_answer)));
        let current_response = ("current-model", None);
        let (old, current) = if recreate {
            let shared = model_endpoint(vec![old_response, current_response]).await;
            (shared.clone(), shared)
        } else {
            (
                model_endpoint(vec![old_response]).await,
                model_endpoint(vec![current_response]).await,
            )
        };

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        paths.ensure().unwrap();
        let mut config = Config::default();
        config.agents.providers.insert(
            "route".into(),
            ProviderConfig {
                api_key: Some("old-test-key".into()),
                base_url: Some(old),
                ..Default::default()
            },
        );
        config.save(&paths.config_file()).unwrap();
        let state = AppState::build(paths).await.unwrap();
        let reader = state.clone();
        let stale = tokio::spawn(async move { reader.providers().await });

        tokio::time::timeout(std::time::Duration::from_secs(5), old_waiting)
            .await
            .unwrap()
            .unwrap();
        let lan_enabled = !state.config.read().await.lan_enabled;
        let mut stale_settings = std::pin::pin!(state.settings());
        assert!(futures_util::poll!(&mut stale_settings).is_pending());
        if recreate {
            state
                .change_provider(ProviderSettingsChange::Forget {
                    provider_id: "route".into(),
                })
                .await
                .unwrap();
        }
        state
            .change_provider(ProviderSettingsChange::Set {
                provider_id: "route".into(),
                api_key: Some(
                    if recreate {
                        "old-test-key"
                    } else {
                        "current-test-key"
                    }
                    .into(),
                ),
                base_url: Some(current),
                label: None,
                dialect: None,
                models: None,
                model_inputs: None,
                model_capabilities: None,
            })
            .await
            .unwrap();
        state
            .write_settings(|config| {
                config.lan_enabled = lan_enabled;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(state.providers().await["route"].models, ["current-model"]);
        release.send(()).unwrap();
        assert_eq!(stale.await.unwrap()["route"].models, ["current-model"]);
        let settings = stale_settings.await;
        assert_eq!(settings.lan_enabled, lan_enabled);
        assert_eq!(settings.providers[0].models, ["current-model"]);
        assert_eq!(state.providers().await["route"].models, ["current-model"]);
    }

    /// A gateway alias says nothing about the model behind it, so the thinking
    /// mode the user wrote down is the only signal there is. It must survive
    /// the migration from the pre-§3 fields and `AppState::providers()`, and
    /// reach the models file the agent reads, or an aliased Opus 5.5 gets
    /// `budget_tokens` again.
    #[tokio::test]
    async fn the_thinking_mode_the_user_wrote_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        paths.ensure().unwrap();
        // Written by the previous release: the legacy field names.
        std::fs::write(
            paths.config_file(),
            serde_json::to_vec(&serde_json::json!({"agents": {"providers": {"gateway": {
                "apiKey": "sk-test",
                "baseUrl": "https://gateway.example.test/v1",
                "dialect": "anthropic",
                "models": ["vendor--claude-opus-latest", "legacy-model"],
                "thinkingMode": "adaptive",
                "modelThinking": {"legacy-model": "budget"},
                "modelInputs": {"legacy-model": ["image"]}
            }}}}))
            .unwrap(),
        )
        .unwrap();
        let state = AppState::build(paths.clone()).await.unwrap();

        let providers = state.providers().await;
        let provider = &providers["gateway"];
        assert_eq!(
            provider.model_defaults.thinking.as_deref(),
            Some("adaptive")
        );
        assert_eq!(
            provider.model_capabilities["legacy-model"]
                .thinking
                .as_deref(),
            Some("budget")
        );
        let alias = crate::capabilities::resolve("gateway", provider, "vendor--claude-opus-latest");
        assert_eq!(alias.caps.thinking.as_deref(), Some("adaptive"));
        assert_eq!(alias.sources["thinking"], crate::capabilities::SOURCE_USER);

        // The settings page sees the same merge, with its sources.
        let settings = state.settings().await;
        let info = settings
            .providers
            .iter()
            .find(|p| p.id == "gateway")
            .unwrap();
        let caps = info.model_capabilities.as_ref().unwrap();
        assert_eq!(
            caps["legacy-model"].effective.thinking.as_deref(),
            Some("budget")
        );
        assert_eq!(caps["legacy-model"].sources["inputs"], "user");
        assert_eq!(
            info.model_inputs.as_ref().unwrap()["legacy-model"],
            vec!["image".to_string()]
        );

        // Saving anything writes the new shape and drops the old field names.
        state
            .change_provider(ProviderSettingsChange::Set {
                provider_id: "gateway".into(),
                api_key: None,
                base_url: None,
                label: None,
                dialect: None,
                models: None,
                model_inputs: None,
                model_capabilities: Some(
                    [(
                        "vendor--claude-opus-latest".to_string(),
                        genehub_proto::ModelCapabilities {
                            context_window: Some(200_000),
                            max_tokens: Some(64_000),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                ),
            })
            .await
            .unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(paths.config_file()).unwrap()).unwrap();
        let gateway = &written["agents"]["providers"]["gateway"];
        for legacy in ["thinkingMode", "modelThinking", "modelInputs"] {
            assert!(gateway.get(legacy).is_none(), "{legacy} written back");
        }
        assert_eq!(gateway["modelDefaults"]["thinking"], "adaptive");
        assert_eq!(
            gateway["modelCapabilities"]["legacy-model"]["inputs"][0],
            "image"
        );
        assert_eq!(
            gateway["modelCapabilities"]["vendor--claude-opus-latest"]["contextWindow"],
            200_000
        );
        // The key stays: the endpoint did not change.
        assert!(gateway["apiKey"].is_string());

        // An empty entry hands the model back to discovery and the rules.
        state
            .change_provider(ProviderSettingsChange::Set {
                provider_id: "gateway".into(),
                api_key: None,
                base_url: None,
                label: None,
                dialect: None,
                models: None,
                model_inputs: None,
                model_capabilities: Some(
                    [(
                        "vendor--claude-opus-latest".to_string(),
                        genehub_proto::ModelCapabilities::default(),
                    )]
                    .into_iter()
                    .collect(),
                ),
            })
            .await
            .unwrap();
        let providers = state.providers().await;
        assert!(!providers["gateway"]
            .model_capabilities
            .contains_key("vendor--claude-opus-latest"));
    }

    #[tokio::test]
    async fn an_unusable_capability_is_refused_before_it_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::build(Paths::new(dir.path())).await.unwrap();
        let result = state
            .change_provider(ProviderSettingsChange::Set {
                provider_id: "anthropic".into(),
                api_key: Some("sk-test".into()),
                base_url: None,
                label: None,
                dialect: None,
                models: Some(vec!["claude-opus-5".into()]),
                model_inputs: None,
                model_capabilities: Some(
                    [(
                        "claude-opus-5".to_string(),
                        genehub_proto::ModelCapabilities {
                            inputs: Some(vec!["video".into()]),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                ),
            })
            .await;
        assert!(result.is_err());
        assert!(!state
            .config
            .read()
            .await
            .agents
            .providers
            .contains_key("anthropic"));
    }

    /// Changing the address keeps what the user said about each model and
    /// drops the key and everything discovery said — on both write paths.
    #[test]
    fn retargeting_keeps_user_capabilities_and_drops_the_rest() {
        let mut entry = ProviderConfig {
            api_key: Some("sk-old".into()),
            ..Default::default()
        };
        entry.model_capabilities.insert(
            "alias".into(),
            genehub_proto::ModelCapabilities {
                thinking: Some("adaptive".into()),
                ..Default::default()
            },
        );
        entry.discovered.insert(
            "alias".into(),
            genehub_proto::ModelCapabilities {
                context_window: Some(1_000_000),
                ..Default::default()
            },
        );
        crate::capabilities::retarget(&mut entry);
        assert!(entry.api_key.is_none());
        assert!(entry.discovered.is_empty());
        assert_eq!(
            entry.model_capabilities["alias"].thinking.as_deref(),
            Some("adaptive")
        );
    }
}
