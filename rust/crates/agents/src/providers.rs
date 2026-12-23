//! Provider catalog: the provider plugins (the built-in ones from
//! [`crate::builtin`], then the enabled plugins') plus `[agents.providers.<id>]` from the
//! daemon config. Models and modes are whatever the adapter reported
//! for its last session (or a probe, before any), cached in SQLite.
//!
//! The enabled plugins' providers change when the plugin settings do
//! ([`Providers::set_plugins`]); a running adapter keeps going, and the next
//! launch uses the new list.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_plugin::{
    ModePermission, ModePrivilege, OfferedMode, ProviderLaunch, ProviderPlugin, ProviderPlugins,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::acp::{Adapter, Launch, which, which_in};
use crate::builtin::Native;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// After a restart, send [`AgentsConfig::resume_prompt`] to agents whose
    /// turn the restart interrupted. Off by default: they resume idle.
    #[serde(default)]
    pub resume_on_startup: bool,
    /// Default "Resume working.".
    #[serde(default)]
    pub resume_prompt: Option<String>,
    /// Enable collection of idle resumable sessions (default true).
    #[serde(default)]
    pub idle_runtime_cleanup: Option<bool>,
    /// Ignore provider vetoes and pending deliveries after the same idle period.
    #[serde(default)]
    pub force_idle_runtime_cleanup: bool,
    /// Override the one-hour idle period.
    #[serde(default)]
    pub idle_stop_secs: Option<u64>,
    /// Run a host command after an idle sweep releases the last runtime.
    #[serde(default)]
    pub idle_release_hook: Option<String>,
    /// Start an installed provider's adapter once to learn its models and
    /// modes: once per run, and again when its CLI changes (default true).
    #[serde(default)]
    pub probe: Option<bool>,
    /// Largest seed transcript in characters (default 200000); over it the
    /// newest items stay verbatim and older ones are summarized or dropped.
    #[serde(default)]
    pub seed_max_chars: Option<usize>,
    /// Which side decides a Claude SDK worker session's background inventory and whether
    /// its runtime can stop: `rust` (default) or `typescript`. The other side's decision is
    /// still compared on every frame. Read when a session opens.
    #[serde(default)]
    pub claude_runtime_safety: RuntimeSafetyAuthority,
    /// Which side supplies each Claude background task's real id, description, command and
    /// start time: `rust` (default; resolved from the runtime safety frames, falling back to the
    /// worker's inventory for a task whose labels are unresolved) or `typescript` (the
    /// worker's inventory). Applies while Rust decides runtime safety. Read when a session opens.
    #[serde(default)]
    pub claude_task_details: RuntimeSafetyAuthority,
    /// Decide Claude child lifecycle, history and completion routing at session open.
    #[serde(default)]
    pub claude_subagents: RuntimeSafetyAuthority,
    /// How the daemon drives Claude Code: `native` (default), the daemon's own client for
    /// the `claude` CLI (`crate::claude_native`), or `sdk-worker`. A plugin or a configured
    /// `[agents.providers.claude]` command or adapter wins over it.
    #[serde(default)]
    pub claude_transport: ClaudeTransport,
}

/// `[agents] claude_transport`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaudeTransport {
    SdkWorker,
    #[default]
    Native,
}

/// Owner of the Claude runtime safety decisions (`[agents] claude_runtime_safety`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeSafetyAuthority {
    /// The daemon's port of `runtime-safety.ts`, replaying the worker's frames.
    #[default]
    Rust,
    /// The SDK worker's own inventory and `canStopRuntime`.
    Typescript,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Required for a provider that is not built in. For a built-in one it
    /// replaces the command; without it `env` and `name` apply on top.
    #[serde(default)]
    pub command: Option<String>,
    /// `acp` (default for custom commands) or, for a built-in provider that has one, `native`:
    /// its native adapter (for `codex`, `codex app-server` driven directly,
    /// which adds background-task listing and `agent.task.stop`).
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Choice {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The adapter's current choice when it reported the list: for a catalog,
    /// what a new session starts with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
    /// Models only: the thinking (reasoning effort) levels, from the model's
    /// own `_meta.reasoningEfforts`, else the session's `thought_level` option.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_options: Vec<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_option_id: Option<String>,
    /// Modes only: the app's icon name for the mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Modes only: the app's color tier for the mode (`dangerous` for one that approves
    /// without asking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_tier: Option<String>,
    /// Modes only: what the mode lets the agent do unasked: `planning`, `safe`, `moderate` or
    /// `dangerous`, least first. Absent when the provider does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<String>,
    /// Modes only: the provider's no-prompt mode, which unattended work such as a scheduled run
    /// starts in unless it names one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_unattended: bool,
}

impl Choice {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Catalog {
    pub models: Vec<Choice>,
    pub modes: Vec<Choice>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// What the provider's plugin reports about it: why it cannot run, or
    /// facts that help when it fails (several lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    pub models: Vec<Choice>,
    pub modes: Vec<Choice>,
    /// The mode clients preselect for a new agent, when the provider's plugin declares one
    /// (`ProviderPlugin::default_mode`, or a default `ProviderPlugin::auto_accept_mode`). An
    /// agent created without a mode starts in the latter only. The modes' `is_default` only
    /// says what a session last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
}

struct Provider {
    name: String,
    /// Tried in order; the first whose command exists wins.
    candidates: Vec<Launch>,
    /// Listed until the adapter reports its own (the probe takes seconds).
    fallback: Catalog,
    /// The plugin that contributed it; kept when the config replaces the
    /// launch.
    plugin: Option<Arc<dyn ProviderPlugin>>,
    /// A built-in provider's native adapter, for `adapter = "native"`.
    native: Option<Native>,
    /// On until the user turns it off. A plugin's provider starts off; the built-ins and
    /// providers written into `[agents.providers]` start on.
    enabled_by_default: bool,
}

impl From<paseo_plugin::ProviderChoice> for Choice {
    fn from(c: paseo_plugin::ProviderChoice) -> Self {
        Self {
            description: c.description,
            is_default: c.is_default,
            icon: c.icon,
            color_tier: c.color_tier,
            ..Choice::new(&c.id, &c.name)
        }
    }
}

impl From<paseo_plugin::ProviderCatalog> for Catalog {
    fn from(c: paseo_plugin::ProviderCatalog) -> Self {
        Self {
            models: c.models.into_iter().map(Into::into).collect(),
            modes: c.modes.into_iter().map(Into::into).collect(),
        }
    }
}

/// A provider from `[agents.providers.<id>]`, over the built-in one of
/// that id if any.
fn configured(id: &str, p: ProviderConfig, builtin: Option<Provider>) -> anyhow::Result<Provider> {
    let (name, fallback, candidates, plugin, native, enabled_by_default) = match builtin {
        Some(b) => (
            b.name,
            b.fallback,
            b.candidates,
            b.plugin,
            b.native,
            b.enabled_by_default,
        ),
        None => (id.to_string(), Catalog::default(), vec![], None, None, true),
    };
    let chosen = match p.adapter.as_deref() {
        None | Some("acp") => None,
        Some("native") => Some(native.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "[agents.providers.{id}] adapter = \"native\": {id} has no native adapter"
            )
        })?),
        Some(other) => {
            anyhow::bail!("[agents.providers.{id}] unknown adapter {other:?} (acp or native)")
        }
    };
    let candidates = match (p.command, chosen) {
        (Some(command), chosen) => vec![Launch {
            command,
            args: p.args,
            env: p.env,
            adapter: chosen.map_or(Adapter::Acp, |n| Adapter::Native(n.spawn)),
        }],
        (None, Some(n)) => vec![Launch {
            command: n.launch.command,
            args: if p.args.is_empty() {
                n.launch.args
            } else {
                p.args
            },
            env: p.env,
            adapter: Adapter::Native(n.spawn),
        }],
        (None, None) if !candidates.is_empty() => candidates
            .into_iter()
            .map(|mut l| {
                l.env.extend(p.env.clone());
                l
            })
            .collect(),
        (None, None) => {
            anyhow::bail!("[agents.providers.{id}] needs a command")
        }
    };
    Ok(Provider {
        name: p.name.unwrap_or(name),
        candidates,
        fallback,
        plugin,
        native,
        enabled_by_default,
    })
}

/// The built-in providers, then the plugins', then `[agents.providers]` over them.
fn build(
    configured_providers: &BTreeMap<String, ProviderConfig>,
    claude_transport: ClaudeTransport,
    bundled: Option<&std::path::Path>,
    plugins: &[Arc<dyn ProviderPlugin>],
) -> anyhow::Result<BTreeMap<String, Provider>> {
    let mut list = BTreeMap::new();
    // A custom command has always spoken ACP unless explicitly marked native.
    let native_by_default = |id: &str| {
        configured_providers
            .get(id)
            .is_none_or(|cfg| match cfg.adapter.as_deref() {
                Some(adapter) => adapter == "native",
                None => cfg.command.is_none(),
            })
    };
    let codex = configured_providers.get("codex");
    let codex_native = native_by_default("codex");
    let claude_native = claude_transport == ClaudeTransport::Native && native_by_default("claude");
    let builtin = crate::builtin::providers(codex_native);
    let all = builtin
        .into_iter()
        .map(|b| (b.plugin, b.native, true))
        .chain(plugins.iter().map(|p| (p.clone(), None, false)));
    for (plugin, native, enabled_by_default) in all {
        let (launches, adapter) = match &native {
            Some(n)
                if match plugin.id() {
                    "codex" => codex_native,
                    "claude" => claude_native,
                    _ => false,
                } =>
            {
                (vec![n.launch.clone()], Adapter::Native(n.spawn))
            }
            _ => (plugin.launches(), Adapter::Acp),
        };
        list.insert(
            plugin.id().to_string(),
            Provider {
                name: plugin.name().to_string(),
                candidates: launches
                    .into_iter()
                    .map(|l| Launch {
                        command: l.command,
                        args: l.args,
                        env: l.env,
                        adapter,
                    })
                    .collect(),
                fallback: plugin.fallback_catalog().into(),
                plugin: Some(plugin),
                native,
                enabled_by_default,
            },
        );
    }
    for (id, p) in configured_providers {
        let builtin = list.remove(id);
        let provider = configured(id, p.clone(), builtin)?;
        list.insert(id.clone(), provider);
    }
    if let Some(launch) = list.get_mut("codex").and_then(|p| p.candidates.first_mut())
        && matches!(launch.adapter, Adapter::Native(_))
        && !codex.is_some_and(|cfg| cfg.command.is_some())
        && let Some(path) = launch
            .env
            .get("CODEX_PATH")
            .cloned()
            .or_else(|| std::env::var("CODEX_PATH").ok())
    {
        launch.command = path;
    }
    // Only the unmodified built-in launcher opts in. A plugin or a configured
    // command named "claude" owns its protocol and must remain untouched.
    if claude_transport == ClaudeTransport::SdkWorker
        && let Some(path) =
            std::env::var_os(CLAUDE_WORKER).or_else(|| bundled.map(|p| p.as_os_str().to_owned()))
        && !plugins.iter().any(|p| p.id() == "claude")
        && !configured_providers
            .get("claude")
            .is_some_and(|c| c.command.is_some() || c.adapter.is_some())
        && let Some(claude) = list.get_mut("claude")
    {
        let env = claude
            .candidates
            .first()
            .map(|c| c.env.clone())
            .unwrap_or_default();
        claude.candidates = vec![Launch {
            command: "node".into(),
            args: vec![path.into_string().unwrap_or_default()],
            env,
            adapter: Adapter::ClaudeSdkWorker,
        }];
    }
    Ok(list)
}

const CLAUDE_WORKER: &str = "PASEO_CLAUDE_SDK_WORKER";

fn invalid_worker(p: &Provider) -> Option<String> {
    let launch = p.candidates.first()?;
    if launch.adapter != Adapter::ClaudeSdkWorker {
        return None;
    }
    let path = std::path::Path::new(&launch.args[0]);
    if !path.is_absolute() || !path.is_file() {
        return Some(format!(
            "{CLAUDE_WORKER} requires an absolute path to an existing JavaScript worker: {}",
            path.display()
        ));
    }
    if which("node").is_none() {
        return Some(format!("{CLAUDE_WORKER} requires node on PATH"));
    }
    if std::env::var_os(CLAUDE_WORKER).is_none() && which("claude").is_none() {
        return Some("The bundled Claude SDK worker requires claude on PATH".into());
    }
    None
}

fn read_set(ctx: &Ctx, key: &str) -> anyhow::Result<BTreeSet<String>> {
    Ok(match ctx.db.kv_get_now(key)? {
        Some(value) => serde_json::from_str(&value)?,
        None => BTreeSet::new(),
    })
}

/// Table `provider_cache`: part of the crate's baseline step
/// ([`crate::store::MIGRATIONS`]).
pub(crate) fn init_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS provider_cache (provider TEXT PRIMARY KEY, json TEXT NOT NULL);",
    )?;
    Ok(())
}

const DISABLED_KEY: &str = "agents.disabled_providers";
/// Providers the user turned on that start off (a plugin's).
const ENABLED_KEY: &str = "agents.enabled_providers";

// The holder can outlive the daemon and its staged app directory. Keep its own
// private copy of this build's worker until that runtime drops its providers.
fn bundled_worker() -> anyhow::Result<Option<tempfile::TempPath>> {
    #[cfg(bundled_claude_worker)]
    {
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix("paseo-claude-")
            .suffix(".mjs")
            .tempfile()?;
        file.write_all(include_bytes!(env!("PASEO_BUNDLED_CLAUDE_WORKER")))?;
        Ok(Some(file.into_temp_path()))
    }
    #[cfg(not(bundled_claude_worker))]
    Ok(None)
}

pub struct Providers {
    claude_transport: ClaudeTransport,
    bundled: Option<tempfile::TempPath>,
    /// `[agents.providers]`, laid over the plugins' providers on every change.
    configured: BTreeMap<String, ProviderConfig>,
    list: Mutex<Arc<BTreeMap<String, Provider>>>,
    cache: Mutex<HashMap<String, Catalog>>,
    /// The user's choices: `disabled` beats `enabled`, and a provider in neither is
    /// `enabled_by_default`.
    disabled: Mutex<BTreeSet<String>>,
    enabled: Mutex<BTreeSet<String>>,
}

impl Providers {
    pub fn load(ctx: &Ctx) -> anyhow::Result<Self> {
        let cfg: AgentsConfig = ctx.config.section("agents")?;
        let plugins = ctx.services.get::<ProviderPlugins>();
        let plugins = plugins.as_ref().map_or(&[][..], |p| &p.0[..]);
        let bundled = if cfg.claude_transport == ClaudeTransport::Native
            || cfg
                .providers
                .get("claude")
                .is_some_and(|p| p.command.is_some() || p.adapter.is_some())
            || std::env::var_os(CLAUDE_WORKER).is_some()
        {
            None
        } else {
            bundled_worker()?
        };
        let list = build(
            &cfg.providers,
            cfg.claude_transport,
            bundled.as_deref(),
            plugins,
        )?;
        ctx.db.migrate(&[&crate::store::MIGRATIONS])?;
        let cache = ctx.db.with(|c| {
            let mut s = c.prepare("SELECT provider, json FROM provider_cache")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = HashMap::new();
            for row in rows {
                let (id, json) = row?;
                if let Ok(cat) = serde_json::from_str(&json) {
                    out.insert(id, cat);
                }
            }
            Ok(out)
        })?;
        Ok(Self {
            claude_transport: cfg.claude_transport,
            bundled,
            configured: cfg.providers,
            list: Mutex::new(Arc::new(list)),
            cache: Mutex::new(cache),
            disabled: Mutex::new(read_set(ctx, DISABLED_KEY)?),
            enabled: Mutex::new(read_set(ctx, ENABLED_KEY)?),
        })
    }

    /// Take the enabled plugins' providers anew (the plugin settings changed).
    pub fn set_plugins(&self, plugins: &[Arc<dyn ProviderPlugin>]) -> anyhow::Result<()> {
        let list = build(
            &self.configured,
            self.claude_transport,
            self.bundled.as_deref(),
            plugins,
        )?;
        *paseo_core::lock(&self.list) = Arc::new(list);
        Ok(())
    }

    fn current(&self) -> Arc<BTreeMap<String, Provider>> {
        paseo_core::lock(&self.list).clone()
    }

    /// The env a provider's adapter runs with on top of the daemon's (its
    /// first candidate's; the built-ins add none).
    pub fn env(&self, id: &str) -> BTreeMap<String, String> {
        self.current()
            .get(id)
            .and_then(|p| p.candidates.first())
            .map(|l| l.env.clone())
            .unwrap_or_default()
    }

    pub fn ids(&self) -> Vec<String> {
        self.current().keys().cloned().collect()
    }

    pub fn exists(&self, id: &str) -> bool {
        self.current().contains_key(id)
    }

    pub(crate) fn enabled(&self, id: &str) -> bool {
        if paseo_core::lock(&self.disabled).contains(id) {
            return false;
        }
        paseo_core::lock(&self.enabled).contains(id)
            || self.current().get(id).is_some_and(|p| p.enabled_by_default)
    }

    pub(crate) fn require_enabled(&self, id: &str) -> ApiResult<()> {
        if !self.exists(id) {
            return Err(ApiError::bad_request(format!("unknown provider {id}")));
        }
        if !self.enabled(id) {
            return Err(ApiError::unavailable(format!("provider {id} is disabled")));
        }
        Ok(())
    }

    pub(crate) async fn set_enabled(
        self: &Arc<Self>,
        ctx: &Ctx,
        changes: BTreeMap<String, bool>,
    ) -> ApiResult<()> {
        for id in changes.keys() {
            if !self.exists(id) {
                return Err(ApiError::bad_request(format!("unknown provider {id}")));
            }
        }
        let providers = self.clone();
        ctx.db
            .call(move |c| {
                // Keep the persisted preference and the live launch policy in step,
                // including concurrent edits and clients that disconnect mid-write.
                let mut disabled = paseo_core::lock(&providers.disabled);
                let mut enabled = paseo_core::lock(&providers.enabled);
                let (mut next_off, mut next_on) = (disabled.clone(), enabled.clone());
                for (id, on) in changes {
                    if on {
                        next_off.remove(&id);
                        next_on.insert(id);
                    } else {
                        next_on.remove(&id);
                        next_off.insert(id);
                    }
                }
                let tx = c.transaction()?;
                for (key, set) in [(DISABLED_KEY, &next_off), (ENABLED_KEY, &next_on)] {
                    tx.execute(
                        "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
                        rusqlite::params![key, serde_json::to_string(set)?],
                    )?;
                }
                tx.commit()?;
                (*disabled, *enabled) = (next_off, next_on);
                Ok(())
            })
            .await
            .map_err(internal)
    }

    /// The command to run for a provider, or `unavailable` when none is
    /// installed. Skips the plugin's check; tests only.
    #[cfg(test)]
    pub fn resolve(&self, id: &str) -> ApiResult<Launch> {
        self.candidate(id)
    }

    /// The command that starts a provider's adapter, or `unavailable` when
    /// none is installed or its plugin reports it unavailable (too old, say),
    /// with the plugin's report.
    pub async fn resolve_agent(&self, id: &str) -> ApiResult<Launch> {
        let launch = self.candidate(id)?;
        self.check(id, &launch).await?;
        Ok(launch)
    }

    /// [`Providers::resolve_agent`], also refused when the provider is disabled.
    pub async fn resolve_checked(&self, id: &str) -> ApiResult<Launch> {
        self.require_enabled(id)?;
        self.resolve_agent(id).await
    }

    /// Every enabled, installed provider's launch, with its [`Fingerprint`] now. Looks at files.
    pub(crate) fn launches(&self) -> Vec<(String, Launch, Fingerprint)> {
        self.ids()
            .into_iter()
            .filter(|id| self.enabled(id))
            .filter_map(|id| {
                let launch = self.candidate(&id).ok()?;
                let fingerprint = Fingerprint::read(&launch, self.plugin(&id).as_deref());
                Some((id, launch, fingerprint))
            })
            .collect()
    }

    /// Whether the provider's plugin reports that `launch` can run.
    pub(crate) async fn check(&self, id: &str, launch: &Launch) -> ApiResult<()> {
        let Some(plugin) = self.plugin(id) else {
            return Ok(());
        };
        let status = plugin.status(Some(&plugin_launch(launch))).await;
        if status.available {
            return Ok(());
        }
        Err(ApiError::unavailable(status.diagnostic.unwrap_or_else(
            || format!("provider {id} is not available"),
        )))
    }

    /// Side chats (`/btw`) on provider `id`'s sessions, from its plugin.
    pub fn side(&self, id: &str) -> Option<Arc<dyn paseo_plugin::SideConversations>> {
        self.plugin(id)?.side_conversations()
    }

    /// The background tasks of provider `id`'s sessions, from its plugin.
    pub fn tasks(&self, id: &str) -> Option<Arc<dyn paseo_plugin::BackgroundTasks>> {
        self.plugin(id)?.background_tasks()
    }

    pub fn subagent_transcripts(
        &self,
        id: &str,
        live: bool,
    ) -> Option<(Arc<dyn paseo_plugin::Transcripts>, std::path::PathBuf)> {
        let list = self.current();
        let provider = list.get(id)?;
        let args = provider
            .candidates
            .first()
            .map_or(&[][..], |l| l.args.as_slice());
        let reader = provider.plugin.as_ref()?.subagent_transcripts(args, live)?;
        let env = self.env(id);
        let dir =
            reader.state_dir(&|key| env.get(key).cloned().or_else(|| std::env::var(key).ok()))?;
        Some((reader, dir))
    }

    /// The transcripts of provider `id`'s CLI and where it keeps them, with
    /// the provider's env over the daemon's.
    pub fn transcripts(
        &self,
        id: &str,
    ) -> Option<(Arc<dyn paseo_plugin::Transcripts>, std::path::PathBuf)> {
        self.transcripts_in(id, &self.env(id))
    }

    /// [`Providers::transcripts`] for an adapter that runs with `env` on top
    /// of the daemon's.
    pub fn transcripts_in(
        &self,
        id: &str,
        env: &BTreeMap<String, String>,
    ) -> Option<(Arc<dyn paseo_plugin::Transcripts>, std::path::PathBuf)> {
        let transcripts = self.plugin(id)?.transcripts()?;
        let lookup = |k: &str| env.get(k).cloned().or_else(|| std::env::var(k).ok());
        let dir = transcripts.state_dir(&lookup)?;
        Some((transcripts, dir))
    }

    pub(crate) fn verified(&self, id: &str) -> Option<paseo_plugin::VerifiedVersions> {
        let list = self.current();
        let provider = list.get(id)?;
        // The external adapter's verified pair does not describe the SDK worker.
        if provider.candidates.first()?.adapter == Adapter::ClaudeSdkWorker {
            // External worker paths can point at a different SDK build.
            return self
                .bundled
                .as_ref()
                .map(|_| paseo_plugin::VerifiedVersions {
                    adapter: "@anthropic-ai/claude-agent-sdk 0.3.326".into(),
                    cli: "2.1.346".into(),
                });
        }
        // The plugin's pair describes claude-agent-acp, not the native transport.
        if id == "claude" && matches!(provider.candidates.first()?.adapter, Adapter::Native(_)) {
            return crate::builtin::claude_native_verified();
        }
        provider.plugin.as_ref()?.verified()
    }

    /// The plugin that contributed provider `id`.
    pub fn plugin(&self, id: &str) -> Option<Arc<dyn ProviderPlugin>> {
        self.current().get(id).and_then(|p| p.plugin.clone())
    }

    fn candidate(&self, id: &str) -> ApiResult<Launch> {
        let list = self.current();
        let p = list
            .get(id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown provider {id}")))?;
        if let Some(message) = invalid_worker(p) {
            return Err(ApiError::unavailable(message));
        }
        p.candidates
            .iter()
            .find(|l| which(&l.command).is_some())
            .cloned()
            .ok_or_else(|| {
                let cmds: Vec<_> = p.candidates.iter().map(|l| l.command.as_str()).collect();
                ApiError::unavailable(format!(
                    "provider {id} is not installed (looked for {})",
                    cmds.join(", ")
                ))
            })
    }

    /// What the adapter last reported (empty before it ever did).
    pub fn catalog(&self, id: &str) -> Catalog {
        paseo_core::lock(&self.cache)
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// The modes a new agent can pick, with what the provider says about them, and whether that
    /// is all of them: until the adapter has reported its own, only what the plugin declares.
    pub(crate) fn offered_modes(&self, id: &str) -> (Vec<OfferedMode>, bool) {
        let list = self.current();
        let Some(p) = list.get(id) else {
            return (vec![], false);
        };
        let reported = paseo_core::lock(&self.cache)
            .get(id)
            .map(|cat| cat.modes.clone());
        let (mut modes, all) = match reported {
            Some(modes) if !modes.is_empty() => (modes, true),
            _ if !p.fallback.modes.is_empty() => (p.fallback.modes.clone(), true),
            reported => (vec![], reported.is_some()),
        };
        if let Some(auto) = p.plugin.as_ref().and_then(|p| p.auto_accept_mode()) {
            with_auto_accept(&mut modes, auto);
        }
        let offer = |mode: Choice| OfferedMode {
            permission: mode_permission(p, &mode.id),
            id: mode.id,
        };
        (modes.into_iter().map(offer).collect(), all)
    }

    /// What an agent of provider `id` in `mode` may do unasked.
    pub(crate) fn privilege(&self, id: &str, mode: Option<String>) -> ModePrivilege {
        let list = self.current();
        let permission = mode
            .as_ref()
            .and_then(|mode| mode_permission(list.get(id)?, mode));
        ModePrivilege {
            provider: id.into(),
            mode,
            permission,
        }
    }

    /// Remember what an adapter reported. Empty lists keep the previous value
    /// (an adapter that omits models on `session/load` still has them).
    ///
    /// For a plugin whose adapter lists thinking levels for the selected model
    /// only, the other models keep the levels learned while they were selected.
    pub async fn remember(&self, ctx: &Ctx, id: &str, mut cat: Catalog) -> ApiResult<()> {
        let per_model = self.plugin(id).is_some_and(|p| p.thinking_per_model());
        let changed = {
            let mut cache = paseo_core::lock(&self.cache);
            let old = cache.get(id).cloned().unwrap_or_default();
            if per_model {
                let unknown = |m: &&mut Choice| !m.is_default && m.thinking_options.is_empty();
                for m in cat.models.iter_mut().filter(unknown) {
                    if let Some(o) = old.models.iter().find(|o| o.id == m.id) {
                        m.thinking_options = o.thinking_options.clone();
                        m.default_thinking_option_id = o.default_thinking_option_id.clone();
                    }
                }
            }
            if cat.models.is_empty() {
                cat.models = old.models.clone();
            }
            if cat.modes.is_empty() {
                cat.modes = old.modes.clone();
            }
            let changed = old != cat;
            cache.insert(id.to_string(), cat.clone());
            changed
        };
        if changed {
            self.persist(ctx, id, &cat).await?;
        }
        Ok(())
    }

    /// The thinking levels of `model` as its session reported them, for an
    /// adapter that lists them for the selected model only.
    pub async fn remember_thinking(
        &self,
        ctx: &Ctx,
        id: &str,
        model: &str,
        levels: Vec<Choice>,
    ) -> ApiResult<()> {
        let mut cat = self.catalog(id);
        let Some(m) = cat.models.iter_mut().find(|m| m.id == model) else {
            return Ok(());
        };
        if m.thinking_options == levels {
            return Ok(());
        }
        m.default_thinking_option_id = levels.iter().find(|c| c.is_default).map(|c| c.id.clone());
        m.thinking_options = levels;
        // Stored as is: `remember` would put back the cached levels of a model
        // that is not the default.
        paseo_core::lock(&self.cache).insert(id.to_string(), cat.clone());
        self.persist(ctx, id, &cat).await
    }

    async fn persist(&self, ctx: &Ctx, id: &str, cat: &Catalog) -> ApiResult<()> {
        let (id, json) = (
            id.to_string(),
            serde_json::to_string(cat).map_err(internal)?,
        );
        ctx.db
            .call(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO provider_cache (provider, json) VALUES (?1, ?2)",
                    [id, json],
                )?;
                Ok(())
            })
            .await
            .map_err(internal)
    }

    /// Every provider. A plugin's status check runs for its provider (they
    /// run concurrently; plugins cache what is slow).
    pub async fn list(&self) -> Vec<ProviderInfo> {
        let list = self.current();
        let statuses = futures::future::join_all(list.iter().map(|(id, p)| async move {
            if let Some(message) = invalid_worker(p) {
                return (id, p, None, (false, Some(message)));
            }
            let installed = p.candidates.iter().find(|l| which(&l.command).is_some());
            let launch = installed.map(plugin_launch);
            let status = match &p.plugin {
                Some(plugin) => {
                    let s = plugin.status(launch.as_ref()).await;
                    (s.available, s.diagnostic)
                }
                None => (installed.is_some(), None),
            };
            (id, p, launch, status)
        }))
        .await;
        statuses
            .into_iter()
            .map(|(id, p, launch, (available, diagnostic))| {
                let mut cat = self.catalog(id);
                if cat.models.is_empty() {
                    cat.models = p.fallback.models.clone();
                }
                if cat.modes.is_empty() {
                    cat.modes = p.fallback.modes.clone();
                }
                // Probes and live sessions share this catalog, including entries cached on disk.
                if let Some(plugin) = &p.plugin {
                    for mode in &mut cat.modes {
                        if let Some(icon) = plugin.mode_icon(&mode.id) {
                            mode.icon = Some(icon.into());
                        }
                    }
                }
                let ids: Vec<&str> = cat.modes.iter().map(|m| m.id.as_str()).collect();
                let mut default_mode = p
                    .plugin
                    .as_ref()
                    .zip(launch.as_ref())
                    .and_then(|(plugin, launch)| plugin.default_mode(launch, &ids))
                    .filter(|mode| ids.is_empty() || ids.contains(&mode.as_str()));
                if let Some(auto) = p.plugin.as_ref().and_then(|p| p.auto_accept_mode()) {
                    if auto.mode.is_default {
                        default_mode = Some(auto.mode.id.clone());
                    }
                    with_auto_accept(&mut cat.modes, auto);
                }
                for mode in &mut cat.modes {
                    let permission = mode_permission(p, &mode.id);
                    mode.permission_tier = permission.map(|p| p.tier.as_str().into());
                    mode.is_unattended = permission.is_some_and(|p| p.unattended);
                }
                ProviderInfo {
                    id: id.clone(),
                    name: p.name.clone(),
                    available,
                    enabled: Some(self.enabled(id)),
                    diagnostic,
                    models: cat.models,
                    modes: cat.modes,
                    default_mode,
                }
            })
            .collect()
    }
}

/// What a provider's model list was read from: the launch and the files behind it. Compared on
/// every catalog read, so it stats files and starts nothing. Only kept in memory: each daemon
/// run probes once anyway, and the launch's env can hold secrets.
#[derive(Clone, PartialEq)]
pub(crate) struct Fingerprint {
    launch: Launch,
    /// `None`: missing or unreadable.
    files: Vec<Option<FileStamp>>,
}

/// Changes when a file is rewritten or replaced (TS `readFileStamp`), or when a link to it moves
/// to another version.
#[derive(Clone, PartialEq)]
struct FileStamp {
    path: std::path::PathBuf,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn read(path: &std::path::Path) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        let meta = path.metadata().ok()?;
        Some(Self {
            path,
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

impl Fingerprint {
    pub(crate) fn read(launch: &Launch, plugin: Option<&dyn ProviderPlugin>) -> Self {
        let resolved = plugin_launch(launch);
        // The adapter process looks commands up on the provider's own PATH.
        let path = resolved.env.get("PATH").cloned().unwrap_or_default();
        // The first argument is the script when the command is an interpreter.
        let script = launch.args.first().map(std::path::PathBuf::from);
        let files = std::iter::once(std::path::PathBuf::from(&launch.command))
            .chain(script.filter(|p| p.is_absolute() && p.is_file()))
            .chain(plugin.map_or_else(Vec::new, |p| p.catalog_files(&resolved)))
            .map(|file| which_in(&file, path.as_ref()).and_then(|f| FileStamp::read(&f)))
            .collect();
        Self {
            launch: launch.clone(),
            files,
        }
    }
}

/// What `p`'s plugin says mode `id` allows; the mode the daemon adds approves unasked.
fn mode_permission(p: &Provider, id: &str) -> Option<ModePermission> {
    let plugin = p.plugin.as_ref()?;
    if plugin.auto_accept_mode().is_some_and(|a| a.mode.id == id) {
        return Some(ModePermission::UNATTENDED);
    }
    plugin.mode_permission(id)
}

/// The provider's modes with its unattended mode added (TS `autoAcceptMode`): last, and the
/// default when the plugin makes it one.
fn with_auto_accept(modes: &mut Vec<Choice>, auto: paseo_plugin::AutoAcceptMode) {
    let mode: Choice = auto.mode.into();
    modes.retain(|m| m.id != mode.id);
    if mode.is_default {
        for m in modes.iter_mut() {
            m.is_default = false;
        }
    }
    modes.push(mode);
}

/// What a plugin's status check gets: `command` resolved to a path, and the
/// complete environment the adapter runs with (the daemon's minus `PASEO_*`,
/// see `Conn::spawn`, plus the provider's).
pub(crate) fn plugin_launch(l: &Launch) -> ProviderLaunch {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PASEO_"))
        .collect();
    env.extend(l.env.clone());
    ProviderLaunch {
        command: which(&l.command)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| l.command.clone()),
        args: l.args.clone(),
        env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::config::Config;
    use paseo_core::db::Db;

    #[test]
    fn claude_runs_natively_unless_it_is_configured_otherwise() -> anyhow::Result<()> {
        struct Override;
        impl ProviderPlugin for Override {
            fn id(&self) -> &str {
                "claude"
            }
            fn name(&self) -> &str {
                "Custom Claude"
            }
            fn launches(&self) -> Vec<ProviderLaunch> {
                vec![ProviderLaunch::new("custom-claude", &[])]
            }
        }
        let load = |body: &str| -> anyhow::Result<Providers> {
            let dir = tempfile::tempdir()?;
            std::fs::write(dir.path().join("config.toml"), body)?;
            let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
            Providers::load(&ctx)
        };
        let launch = |p: &Providers| p.current()["claude"].candidates[0].clone();
        for body in [
            "",
            "[agents]\nclaude_transport = \"native\"\n",
            "[agents.providers.claude]\nenv = { A = \"1\" }\n",
            "[agents.providers.claude]\nadapter = \"native\"\n",
        ] {
            let providers = load(body)?;
            let native = launch(&providers);
            assert!(matches!(native.adapter, Adapter::Native(_)), "{body}");
            assert_eq!(native.command, "claude", "{body}");
            assert_eq!(native.env.contains_key("A"), body.contains("A ="), "{body}");
            assert_eq!(
                providers.verified("claude"),
                crate::builtin::claude_native_verified()
            );
        }
        // A plugin enabled later takes the id, and gives it back when it goes.
        let providers = load("")?;
        providers.set_plugins(&[Arc::new(Override)])?;
        assert_eq!(launch(&providers).command, "custom-claude");
        assert_eq!(launch(&providers).adapter, Adapter::Acp);
        providers.set_plugins(&[])?;
        assert!(matches!(launch(&providers).adapter, Adapter::Native(_)));
        // A configured command or adapter keeps its own protocol.
        for (body, command) in [
            ("command = \"x\"", "x"),
            ("adapter = \"acp\"", "claude-agent-acp"),
        ] {
            let providers = load(&format!("[agents.providers.claude]\n{body}\n"))?;
            assert_eq!(launch(&providers).command, command);
            assert_eq!(launch(&providers).adapter, Adapter::Acp);
        }
        assert!(load("[agents]\nclaude_transport = \"sdk\"\n").is_err());
        Ok(())
    }

    #[test]
    fn claude_runtime_safety_defaults_to_rust_and_switches_back() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let read = |body: &str| -> anyhow::Result<RuntimeSafetyAuthority> {
            std::fs::write(dir.path().join("config.toml"), body)?;
            let cfg: AgentsConfig = Config::load(dir.path())?.section("agents")?;
            Ok(cfg.claude_runtime_safety)
        };
        assert_eq!(read("[agents]\n")?, RuntimeSafetyAuthority::Rust);
        assert_eq!(
            read("[agents]\nclaude_runtime_safety = \"typescript\"\n")?,
            RuntimeSafetyAuthority::Typescript
        );
        assert!(read("[agents]\nclaude_runtime_safety = \"ts\"\n").is_err());
        let children = |body: &str| -> anyhow::Result<RuntimeSafetyAuthority> {
            std::fs::write(dir.path().join("config.toml"), body)?;
            let cfg: AgentsConfig = Config::load(dir.path())?.section("agents")?;
            Ok(cfg.claude_subagents)
        };
        assert_eq!(children("[agents]\n")?, RuntimeSafetyAuthority::Rust);
        assert_eq!(
            children("[agents]\nclaude_subagents = \"typescript\"\n")?,
            RuntimeSafetyAuthority::Typescript
        );
        let details = |body: &str| -> anyhow::Result<RuntimeSafetyAuthority> {
            std::fs::write(dir.path().join("config.toml"), body)?;
            let cfg: AgentsConfig = Config::load(dir.path())?.section("agents")?;
            Ok(cfg.claude_task_details)
        };
        assert_eq!(details("[agents]\n")?, RuntimeSafetyAuthority::Rust);
        assert_eq!(
            details("[agents]\nclaude_task_details = \"typescript\"\n")?,
            RuntimeSafetyAuthority::Typescript
        );
        Ok(())
    }

    /// Set in the child process of [`path_adapter_is_required`]: what
    /// `resolve("claude")` must give with the `PATH` it was started with.
    const EXPECT: &str = "PASEO_TEST_RESOLVE_EXPECT";

    /// The adapter must be installed on `PATH`; without it the provider is
    /// `unavailable`. `PATH` is process state, so each case runs this test
    /// again in a child process with its own `PATH`.
    #[test]
    #[cfg(unix)]
    fn path_adapter_is_required() -> anyhow::Result<()> {
        if let Ok(expect) = std::env::var(EXPECT) {
            return check_resolve(&expect);
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let bin = |name: &str| -> anyhow::Result<std::path::PathBuf> {
            let d = dir.path().join(name);
            std::fs::create_dir_all(&d)?;
            let f = d.join(name);
            std::fs::write(&f, "#!/bin/sh\nexit 1\n")?;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755))?;
            Ok(d)
        };
        let adapter = bin("claude-agent-acp")?;
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty)?;
        for (path, expect) in [
            (vec![&adapter], "claude-agent-acp"),
            (vec![&empty], "unavailable"),
        ] {
            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "providers::tests::path_adapter_is_required",
                    "--exact",
                    "--nocapture",
                ])
                .env("PATH", std::env::join_paths(path)?)
                .env(EXPECT, expect)
                .output()?;
            let log = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{expect}: {log}");
            assert!(log.contains("1 passed"), "{expect}: {log}");
        }
        Ok(())
    }

    fn check_resolve(expect: &str) -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[agents.providers.claude]\nadapter = 'acp'\n",
        )?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let providers = Providers::load(&ctx)?;
        match (providers.resolve("claude"), expect) {
            (Ok(l), "claude-agent-acp") => {
                assert_eq!(l.command, "claude-agent-acp");
                assert!(l.args.is_empty());
            }
            (Err(e), "unavailable") => {
                assert_eq!(e.code, "unavailable");
                assert!(e.message.contains("claude-agent-acp"), "{}", e.message);
            }
            (got, _) => anyhow::bail!("expected {expect}, got {got:?}"),
        }
        Ok(())
    }

    /// The advertised default follows the provider's own environment, and is left out when the
    /// adapter does not list it.
    #[tokio::test]
    async fn the_default_mode_is_one_the_provider_lists() -> anyhow::Result<()> {
        for (env, listed, expected) in [
            ("0", None, Some("auto")),
            ("1", None, Some("default")),
            ("0", Some("auto"), Some("auto")),
            ("0", Some("plan"), None),
        ] {
            let dir = tempfile::tempdir()?;
            std::fs::write(
                dir.path().join("config.toml"),
                format!(
                    "[agents.providers.claude]\ncommand = '/bin/sh'\nenv = {{ CLAUDE_CODE_USE_BEDROCK = '{env}', CLAUDE_CODE_USE_VERTEX = '' }}\n"
                ),
            )?;
            let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
            let providers = Providers::load(&ctx)?;
            if let Some(mode) = listed {
                let modes = vec![Choice::new(mode, mode)];
                let models = vec![];
                providers
                    .remember(&ctx, "claude", Catalog { models, modes })
                    .await?;
            }
            let list = providers.list().await;
            let claude = list.iter().find(|p| p.id == "claude");
            assert_eq!(
                claude.and_then(|p| p.default_mode.as_deref()),
                expected,
                "{env} {listed:?}"
            );
        }
        Ok(())
    }

    fn launch(command: &str, args: &[&str]) -> Launch {
        Launch {
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::new(),
            adapter: Default::default(),
        }
    }

    /// The binary that matters can be behind the launch command: `node <worker>` runs `claude`.
    #[test]
    #[cfg(unix)]
    fn fingerprint_follows_the_cli_behind_the_adapter() -> anyhow::Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let bin = dir.path().join("bin");
        let config = dir.path().join("config");
        let versions = dir.path().join("versions");
        for d in [&bin, &config, &versions] {
            std::fs::create_dir(d)?;
        }
        // Same size; `claude` is a link to a version, as its installer makes it.
        for v in ["1", "2"] {
            std::fs::write(versions.join(v), "cli")?;
        }
        let install = |v: &str| -> anyhow::Result<()> {
            let link = bin.join("claude");
            let _ = std::fs::remove_file(&link);
            Ok(std::os::unix::fs::symlink(versions.join(v), link)?)
        };
        install("1")?;
        let worker = dir.path().join("worker.mjs");
        std::fs::write(&worker, "worker")?;
        let env =
            json!({"PATH": bin, "CLAUDE_CONFIG_DIR": config, "CLAUDE_CODE_EXECUTABLE": "claude"});
        let list = build(
            &BTreeMap::from([("claude".into(), provider(json!({"env": env})))]),
            ClaudeTransport::SdkWorker,
            Some(&worker),
            &[],
        )?;
        let claude = &list["claude"];
        assert_eq!(claude.candidates[0].command, "node");
        let read = || Fingerprint::read(&claude.candidates[0], claude.plugin.as_deref());

        let first = read();
        assert!(read() == first, "unchanged files changed the fingerprint");
        install("2")?;
        let upgraded = read();
        assert!(upgraded != first, "the upgraded CLI was missed");
        std::fs::write(versions.join("2"), "rewritten")?;
        let rewritten = read();
        assert!(rewritten != upgraded, "the rewritten CLI was missed");
        std::fs::write(config.join("settings.json"), "{}")?;
        let settings = read();
        assert!(settings != rewritten, "the settings were missed");
        std::fs::write(&worker, "new worker")?;
        assert!(read() != settings, "the adapter script was missed");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn fingerprint_follows_the_codex_behind_codex_acp() -> anyhow::Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let codex = dir.path().join("codex");
        std::fs::write(&codex, "1")?;
        let cfg = provider(json!({"adapter": "acp", "env": {"CODEX_PATH": codex}}));
        let list = build(
            &BTreeMap::from([("codex".into(), cfg)]),
            ClaudeTransport::Native,
            None,
            &[],
        )?;
        let p = &list["codex"];
        assert_eq!(p.candidates[0].command, "codex-acp");
        let read = || Fingerprint::read(&p.candidates[0], p.plugin.as_deref());
        let first = read();
        assert!(read() == first);
        std::fs::write(&codex, "2.0")?;
        assert!(read() != first);
        // Another launch is another catalog, whatever the files.
        let mut launch = p.candidates[0].clone();
        let before = read();
        launch.env.insert("ACCOUNT".into(), "other".into());
        assert!(Fingerprint::read(&launch, p.plugin.as_deref()) != before);
        Ok(())
    }

    /// A provider that lists thinking levels for the selected model only keeps the others' levels,
    /// and only for models it still lists.
    #[tokio::test]
    async fn remember_replaces_the_models_and_keeps_learned_levels() -> anyhow::Result<()> {
        struct PerModel;
        impl ProviderPlugin for PerModel {
            fn id(&self) -> &str {
                "per-model"
            }
            fn name(&self) -> &str {
                "Per model"
            }
            fn launches(&self) -> Vec<ProviderLaunch> {
                vec![]
            }
            fn thinking_per_model(&self) -> bool {
                true
            }
        }
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let plugins: Vec<Arc<dyn ProviderPlugin>> = vec![Arc::new(PerModel)];
        ctx.services.put(Arc::new(ProviderPlugins(plugins)));
        let providers = Providers::load(&ctx)?;
        let model = |id: &str, levels: &[&str]| Choice {
            thinking_options: levels.iter().map(|l| Choice::new(l, l)).collect(),
            ..Choice::new(id, id)
        };
        let remember = |models: Vec<Choice>| {
            let modes = vec![];
            providers.remember(&ctx, "per-model", Catalog { models, modes })
        };
        let old = vec![
            model("gone", &["low"]),
            model("kept", &["high"]),
            model("own", &["low"]),
        ];
        remember(old).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let new = vec![
            model("kept", &[]),
            model("own", &["max"]),
            model("new", &[]),
        ];
        remember(new).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let want = vec![
            model("kept", &["high"]),
            model("own", &["max"]),
            model("new", &[]),
        ];
        assert_eq!(providers.catalog("per-model").models, want);
        Ok(())
    }

    fn provider(v: serde_json::Value) -> ProviderConfig {
        serde_json::from_value(v).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn bundled_worker_respects_explicit_claude_launchers() -> anyhow::Result<()> {
        use serde_json::json;
        let bundle = tempfile::NamedTempFile::new()?;
        let resolve = |cfg| -> anyhow::Result<Launch> {
            let list = build(
                &BTreeMap::from([("claude".into(), provider(cfg))]),
                ClaudeTransport::SdkWorker,
                Some(bundle.path()),
                &[],
            )?;
            Ok(list["claude"].candidates[0].clone())
        };
        let sdk = resolve(json!({"env":{"CLAUDE_CONFIG_DIR":"test"}}))?;
        assert_eq!(sdk.adapter, Adapter::ClaudeSdkWorker);
        assert_eq!(sdk.command, "node");
        assert_eq!(sdk.env["CLAUDE_CONFIG_DIR"], "test");
        assert_eq!(
            resolve(json!({"adapter":"acp"}))?.command,
            "claude-agent-acp"
        );
        assert_eq!(
            resolve(json!({"command":"/opt/custom"}))?.command,
            "/opt/custom"
        );
        Ok(())
    }

    #[test]
    fn codex_defaults_to_app_server_without_reinterpreting_overrides() -> anyhow::Result<()> {
        use serde_json::json;
        let providers = build(&BTreeMap::new(), ClaudeTransport::Native, None, &[])?;
        let default = &providers["codex"].candidates[0];
        assert!(matches!(default.adapter, Adapter::Native(_)));
        assert_eq!(default.args, ["app-server"]);
        assert_eq!(
            default.command,
            std::env::var("CODEX_PATH").unwrap_or_else(|_| "codex".into())
        );

        struct Override;
        impl ProviderPlugin for Override {
            fn id(&self) -> &str {
                "codex"
            }
            fn name(&self) -> &str {
                "Custom Codex"
            }
            fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
                vec![paseo_plugin::ProviderLaunch::new("custom-codex", &[])]
            }
        }
        let plugins = build(
            &BTreeMap::new(),
            ClaudeTransport::Native,
            None,
            &[Arc::new(Override)],
        )?;
        assert_eq!(plugins["codex"].candidates[0].command, "custom-codex");
        assert_eq!(plugins["codex"].candidates[0].adapter, Adapter::Acp);

        let resolve = |config| -> anyhow::Result<Provider> {
            Ok(build(
                &BTreeMap::from([("codex".into(), provider(config))]),
                ClaudeTransport::Native,
                None,
                &[],
            )?
            .remove("codex")
            .unwrap())
        };
        let pinned = resolve(json!({"env":{"CODEX_PATH":"/opt/codex"}}))?;
        assert_eq!(pinned.candidates[0].command, "/opt/codex");
        assert!(matches!(pinned.candidates[0].adapter, Adapter::Native(_)));
        let acp = resolve(json!({"adapter":"acp"}))?;
        assert_eq!(acp.candidates[0].command, "codex-acp");
        assert_eq!(acp.candidates[0].adapter, Adapter::Acp);
        assert!(
            acp.plugin
                .unwrap()
                .verified()
                .unwrap()
                .adapter
                .contains("codex-acp")
        );
        let custom = resolve(json!({"command":"/opt/custom","args":["--acp"]}))?;
        assert_eq!(custom.candidates[0].command, "/opt/custom");
        assert_eq!(custom.candidates[0].args, ["--acp"]);
        assert_eq!(custom.candidates[0].adapter, Adapter::Acp);
        Ok(())
    }

    #[test]
    fn adapter_picks_how_codex_runs() -> anyhow::Result<()> {
        use serde_json::json;
        let builtin = || {
            Some(Provider {
                name: "Codex".into(),
                candidates: vec![launch("codex-acp", &[])],
                fallback: Catalog::default(),
                plugin: None,
                native: crate::builtin::providers(false)
                    .into_iter()
                    .find(|b| b.plugin.id() == "codex")
                    .and_then(|b| b.native),
                enabled_by_default: true,
            })
        };
        // Native without a command runs `codex app-server`.
        let p = configured("codex", provider(json!({"adapter": "native"})), builtin())?;
        assert_eq!(p.candidates.len(), 1);
        assert_eq!(p.candidates[0].command, "codex");
        assert_eq!(p.candidates[0].args, ["app-server"]);
        assert!(matches!(p.candidates[0].adapter, Adapter::Native(_)));
        assert_eq!(p.name, "Codex");
        // Explicit ACP keeps the compatibility launcher.
        let p = configured(
            "codex",
            provider(json!({"adapter":"acp","env": {"A": "1"}})),
            builtin(),
        )?;
        assert_eq!(p.candidates.len(), 1);
        assert!(p.candidates.iter().all(|l| l.adapter == Adapter::Acp));
        assert!(
            p.candidates
                .iter()
                .all(|l| l.env.get("A").map(String::as_str) == Some("1"))
        );
        let p = configured(
            "codex",
            provider(json!({"adapter": "native", "command": "/opt/codex"})),
            builtin(),
        )?;
        assert_eq!(p.candidates[0].command, "/opt/codex");
        assert!(matches!(p.candidates[0].adapter, Adapter::Native(_)));
        // A provider without a native adapter cannot use one; unknown values
        // are errors.
        assert!(configured("claude", provider(json!({"adapter": "native"})), None).is_err());
        assert!(configured("codex", provider(json!({"adapter": "grpc"})), builtin()).is_err());
        assert!(configured("mine", provider(json!({"name": "x"})), None).is_err());
        Ok(())
    }
}
