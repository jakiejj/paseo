//! The model catalog: manifest, thinking levels, fast mode, ultracode and discovery.
//!
//! [`Catalog`] is Claude's catalog for one native transport, as `ClaudeWorkerCatalog`
//! (rs-worker-catalog.ts) and `ClaudeAgentClient.fetchCatalog` (agent.ts) keep it. A catalog probe
//! (`session/new` without `_meta.paseo`) discovers the models from Claude Code. A session reads the
//! saved catalog and discovers again beside its first turn when that is outdated.
//!
//! Submodules: `manifest` (model-manifest.ts), `models` (models.ts), `discovery` (the parsing half
//! of model-discovery.ts), `process` (the `claude` processes), `saved` (the shared catalog file),
//! `options` (what a session's options mean), `js` (JS string and number semantics).

mod discovery;
mod js;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the repository uses the typed manifest API; the JSON boundary is for the rust-anything bridge"
    )
)]
pub(super) mod manifest;
mod models;
mod options;
mod process;
mod saved;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use discovery::DiscoveryResult;
use manifest::{Capabilities, Effort, ModelDefinition, ResolvedCatalog, ThinkingOption};
use paseo_provider::acp::Launch;

pub(crate) use options::OptionState;

/// `MODEL_ALIASES`: the aliases Claude Code accepts although the list does not name them.
const MODEL_ALIASES: [&str; 4] = ["default", "opus", "sonnet", "haiku"];

/// `DEFAULT_THINKING`.
const DEFAULT_THINKING: ThinkingOption = ThinkingOption {
    id: "default",
    label: "Default",
    is_default: false,
    replaces_thinking_option_id: None,
};

/// Claude's catalog for one native transport.
pub(crate) struct Catalog {
    launch: Launch,
    /// The environment the `claude` processes run in.
    env: std::collections::BTreeMap<String, String>,
    /// `defaultClaudeCatalogFile`: the saved catalog for this configuration.
    file: PathBuf,
    /// Ends discoveries and version reads when the transport closes.
    closing: CancellationToken,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The worker's models: the rows of the catalog last published.
    models: Vec<ModelDefinition>,
    /// Discovered alias to the model it resolves to (`targets`).
    targets: HashMap<String, String>,
    /// What the saved file held when the transport opened.
    saved: Option<DiscoveryResult>,
    /// True until a catalog matches the installed Claude Code.
    outdated: Option<bool>,
    /// The client's catalog: the one `capabilities` reads (`activeCatalog`).
    active: Option<ResolvedCatalog>,
    /// The client's Claude Code version (`this.version`). `None`: not resolved yet.
    version: Option<Option<String>>,
}

/// A fetch of the catalog, with what publishing it needs (`FetchedCatalog`).
struct Fetched {
    catalog: ResolvedCatalog,
    incomplete: bool,
    /// The discovery the worker keeps: what it last discovered.
    discovery: DiscoveryResult,
    claude_code_version: Option<String>,
}

impl Catalog {
    /// A catalog for `launch`, saved beside the other transports' files.
    pub(crate) fn new(launch: &Launch) -> Catalog {
        let env = process::process_env(launch);
        let file = saved::default_catalog_file(&env);
        Catalog {
            launch: launch.clone(),
            env,
            file,
            closing: CancellationToken::new(),
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `ClaudeWorkerCatalog.open`: a probe discovers, a session opens with the saved catalog.
    pub(crate) async fn open(&self, probe: bool) -> Result<(), String> {
        self.read_saved();
        if probe {
            let fetched = self.fetch_live().await?;
            // Keep the last discovered catalog over a failed refresh.
            if !fetched.incomplete || self.state().saved.is_none() {
                self.publish(fetched);
                return Ok(());
            }
        }
        let fetched = self.fetch_saved().await?;
        self.publish(fetched);
        Ok(())
    }

    /// `ClaudeWorkerCatalog.refresh`: discovers again for a running session. False when the
    /// current catalog stays.
    pub(crate) async fn refresh(&self) -> Result<bool, String> {
        let fetched = self.fetch_live().await?;
        if fetched.incomplete {
            return Ok(false);
        }
        self.publish(fetched);
        Ok(true)
    }

    /// `outdated`: true until this transport has a catalog that matches the installed Claude Code.
    pub(crate) fn outdated(&self) -> bool {
        self.state().outdated.unwrap_or(true)
    }

    /// `ClaudeWorkerCatalog.close`: ends the discovery or version read in progress.
    pub(crate) fn close(&self) {
        self.closing.cancel();
    }

    /// `availableModels()`: the `session/new` and `session/load` model list.
    pub(crate) fn available_models(&self) -> Vec<Value> {
        let models = self.state().models.clone();
        let mut out: Vec<Value> = models
            .iter()
            .map(|model| {
                let mut row = Map::new();
                row.insert(
                    "_meta".into(),
                    thinking_meta(
                        model.thinking_options.as_deref().unwrap_or(&[]),
                        model.default_thinking_option_id.map(Effort::as_str),
                    ),
                );
                row.insert("modelId".into(), json!(model.id));
                row.insert("name".into(), json!(model.label));
                if let Some(description) = &model.description {
                    row.insert("description".into(), json!(description));
                }
                Value::Object(row)
            })
            .collect();
        for alias in MODEL_ALIASES {
            if models.iter().any(|model| model.id == alias) {
                continue;
            }
            let levels = self.thinking_options(Some(alias));
            let options: Vec<ThinkingOption> = if levels.is_empty() {
                Vec::new()
            } else {
                std::iter::once(DEFAULT_THINKING).chain(levels).collect()
            };
            out.push(json!({
                "_meta": thinking_meta(&options, Some(DEFAULT_THINKING.id)),
                "modelId": alias,
                "name": alias,
            }));
        }
        out
    }

    /// `thinkingOptions(selected)`: the thinking levels of a model. `None` is Claude Code's default
    /// model.
    pub(crate) fn thinking_options(&self, selected: Option<&str>) -> Vec<ThinkingOption> {
        let state = self.state();
        let id = selected.unwrap_or("default");
        let target = state.targets.get(id).map_or(id, String::as_str);
        // A gateway's `provider/claude-...` id is not the first-party model.
        let prefixed = manifest::is_listed_model(Some(target))
            && manifest::find_manifest_entry(Some(target), false).is_none();
        let known = if prefixed {
            Some(target.to_string())
        } else {
            models::resolve_catalog_runtime_model_id(Some(target), &state.models)
        };
        let model = state
            .models
            .iter()
            .find(|candidate| Some(&candidate.id) == known.as_ref())
            .or_else(|| {
                if id == "default" {
                    state.models.iter().find(|candidate| candidate.is_default)
                } else {
                    None
                }
            });
        if let Some(model) = model {
            return model.thinking_options.clone().unwrap_or_default();
        }
        let custom = ModelDefinition::bare(target, target);
        models::resolve_configured_model(&custom, &state.models)
            .thinking_options
            .unwrap_or_default()
    }

    /// `resolveCapabilities(model)` of the client's catalog.
    pub(crate) fn capabilities(&self, model: Option<&str>) -> Capabilities {
        models::resolve_model_capabilities(model, self.state().active.as_ref())
    }

    /// `resolveCapabilities(model).contextWindowMaxTokens`.
    pub(crate) fn context_window(&self, model: Option<&str>) -> Option<f64> {
        let tokens = self.capabilities(model).context_window_max_tokens;
        tokens.map(|tokens| tokens as f64)
    }

    /// `resolveRuntimeModelId(model)` of the client's catalog.
    pub(crate) fn runtime_model_id(&self, model: &str) -> Option<String> {
        let state = self.state();
        let models = state
            .active
            .as_ref()
            .map_or(&[][..], |active| &active.models);
        models::resolve_catalog_runtime_model_id(Some(model), models)
    }

    /// `supportsIndependentClaudeUltracode` of this client's Claude Code. Resolves the version
    /// on first use (`this.version ??= resolveVersion()`).
    pub(crate) async fn supports_independent_ultracode(&self) -> bool {
        let known = self.state().version.clone();
        let version = match known {
            Some(version) => version,
            None => {
                let version = process::read_version(&self.launch, &self.env, &self.closing)
                    .await
                    .ok()
                    .flatten();
                self.state().version = Some(version.clone());
                version
            }
        };
        manifest::supports_independent_ultracode(version.as_deref())
    }

    /// `getCatalogBinaryFingerprint`: changes with the executable or settings.json.
    fn binary_fingerprint(&self) -> String {
        let binary = process::resolve_binary(&self.launch, &self.env);
        saved::binary_fingerprint(binary.as_deref(), &saved::config_dir(&self.env))
    }

    /// `readSaved`: loads the saved catalog, and marks it outdated when the binary, the settings
    /// or the file's age say so.
    fn read_saved(&self) {
        let Some(saved) = saved::read_saved(&self.file) else {
            return;
        };
        let current = saved.fingerprint == self.binary_fingerprint();
        let age = now_ms() - saved.saved_at;
        let mut state = self.state();
        state.outdated = Some(!current || age > saved::SAVED_CATALOG_MAX_AGE_MS);
        state.saved = Some(if current {
            saved.discovery
        } else {
            // Another binary can report another version, which the client then reads itself.
            DiscoveryResult {
                claude_code_version: None,
                ..saved.discovery
            }
        });
    }

    /// `fetchLive`: discovers, and saves the result when it is complete.
    async fn fetch_live(&self) -> Result<Fetched, String> {
        process::remove_abandoned_dirs();
        // Read first, so an update during discovery leaves the saved catalog outdated.
        let fingerprint = self.binary_fingerprint();
        let discovered = match process::discover(
            &self.launch_binary(),
            &self.launch.args,
            &self.env,
            &self.closing,
        )
        .await
        {
            Ok(raw) => Some(discovery::parse_initialization_result(&raw)),
            Err(error) => {
                if self.closing.is_cancelled() {
                    return Err(error);
                }
                tracing::warn!(target: "paseo_agents::claude_native::catalog",
                    "Claude model discovery failed; falling back to manifest catalog: {error}"
                );
                None
            }
        };
        let fetched = self.fetch_catalog(discovered).await?;
        if !fetched.incomplete {
            self.state().outdated = Some(false);
            let _ = saved::write_saved(&self.file, now_ms(), &fingerprint, &fetched.discovery);
        }
        Ok(fetched)
    }

    /// `fetch(false)`: the saved discovery, or none, which is incomplete.
    async fn fetch_saved(&self) -> Result<Fetched, String> {
        let saved = self.state().saved.clone().unwrap_or_default();
        self.fetch_catalog(Some(saved)).await
    }

    /// `ClaudeAgentClient.fetchCatalog` for this worker: the catalog that `discovered` resolves to,
    /// or the manifest fallback. `discovered` is `None` when discovery failed.
    async fn fetch_catalog(&self, discovered: Option<DiscoveryResult>) -> Result<Fetched, String> {
        let config_dir = saved::config_dir(&self.env);
        let mut incomplete = discovered.is_none();
        let claude_code_version = self.resolve_catalog_version(discovered.as_ref()).await?;
        let mut resolved = None;
        if let Some(discovery) = discovered.as_ref() {
            if discovery.models.is_empty() {
                incomplete = true;
            } else {
                let resolved_discovery =
                    if discovery.claude_code_version.is_some() || claude_code_version.is_none() {
                        discovery.clone()
                    } else {
                        DiscoveryResult {
                            claude_code_version: claude_code_version.clone(),
                            ..discovery.clone()
                        }
                    };
                let settings =
                    models::read_settings_catalog_info(std::path::Path::new(&config_dir));
                let custom_gateway = models::is_custom_anthropic_base_url(
                    self.env.get("ANTHROPIC_BASE_URL").map(String::as_str),
                ) || settings.has_custom_base_url;
                resolved = models::resolve_discovered_catalog(
                    &resolved_discovery,
                    custom_gateway,
                    settings.has_restricted_model_picker,
                );
            }
        }
        let catalog = match resolved {
            Some(catalog) => catalog,
            None => models::resolve_fallback_catalog(
                std::path::Path::new(&config_dir),
                claude_code_version.as_deref(),
            ),
        };
        Ok(Fetched {
            catalog,
            incomplete,
            discovery: discovered.unwrap_or_default(),
            claude_code_version,
        })
    }

    /// `resolveCatalogVersion`: the discovered version, else `claude --version`.
    async fn resolve_catalog_version(
        &self,
        discovered: Option<&DiscoveryResult>,
    ) -> Result<Option<String>, String> {
        if let Some(version) = discovered.and_then(|d| d.claude_code_version.clone()) {
            return Ok(Some(version));
        }
        if self.closing.is_cancelled() {
            return Err("Claude session closed".into());
        }
        match process::read_version(&self.launch, &self.env, &self.closing).await {
            Ok(version) => Ok(version),
            Err(error) => {
                tracing::warn!(target: "paseo_agents::claude_native::catalog", "Failed to resolve Claude Code version for model catalog: {error}");
                Ok(None)
            }
        }
    }

    /// `publish`: the catalog a fetch produced becomes the client's and the worker's.
    fn publish(&self, fetched: Fetched) {
        let mut state = self.state();
        // Models and version move together, so version-derived controls match the rows.
        if fetched.claude_code_version.is_some() || state.version.is_none() {
            state.version = Some(fetched.claude_code_version.clone());
        }
        state.models = fetched.catalog.models.clone();
        state.targets = fetched
            .discovery
            .models
            .iter()
            .filter_map(|row| {
                row.resolved_model
                    .as_ref()
                    .map(|resolved| (row.value.clone(), resolved.clone()))
            })
            .collect();
        state.active = Some(fetched.catalog);
    }

    /// The executable a discovery runs: the launch's command on `PATH`, or the bare name when it
    /// is not installed (the discovery then fails and the fallback applies).
    fn launch_binary(&self) -> PathBuf {
        process::resolve_binary(&self.launch, &self.env)
            .unwrap_or_else(|| PathBuf::from(&self.launch.command))
    }
}

/// `thinkingMeta`: the `_meta` of a model row, with its levels and default when it has any.
fn thinking_meta(options: &[ThinkingOption], default_id: Option<&str>) -> Value {
    if options.is_empty() {
        return json!({"supportsReasoningEffort": false});
    }
    let mut meta = Map::new();
    meta.insert(
        "reasoningEfforts".into(),
        Value::Array(options.iter().map(manifest::thinking_option_json).collect()),
    );
    if let Some(default_id) = default_id {
        meta.insert("reasoningEffort".into(), json!(default_id));
    }
    Value::Object(meta)
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}
