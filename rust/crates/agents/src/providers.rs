use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_plugin::{
    ModePermission, ModePrivilege, OfferedMode, ProviderLaunch, ProviderPlugin, ProviderPlugins,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::builtin::Native;
use crate::instances::Saved;
use paseo_provider::acp::{Adapter, Launch, which, which_in};
use paseo_provider::instances::{InstancePort, InstanceStorage};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub resume_on_startup: bool,
    #[serde(default)]
    pub resume_prompt: Option<String>,
    #[serde(default)]
    pub idle_runtime_cleanup: Option<bool>,
    #[serde(default)]
    pub force_idle_runtime_cleanup: bool,
    #[serde(default)]
    pub idle_stop_secs: Option<u64>,
    #[serde(default)]
    pub idle_release_hook: Option<String>,
    #[serde(default)]
    pub probe: Option<bool>,
    #[serde(default)]
    pub seed_max_chars: Option<usize>,
    // COMPAT(claude-worker-config): added in v0.1.0, remove after 2027-06-30. These chose
    // between the native transport and the TypeScript worker it replaced. They have no
    // effect, but a home that still sets one must load.
    #[serde(default)]
    pub claude_transport: Option<String>,
    #[serde(default)]
    pub claude_runtime_safety: Option<String>,
    #[serde(default)]
    pub claude_task_details: Option<String>,
    #[serde(default)]
    pub claude_subagents: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub instance_settings: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub order: Option<f64>,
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
    /// The provider this one is another account of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// Why the provider's configuration keeps it from starting, such as a missing key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Provider {
    pub(crate) name: String,
    pub(crate) extends: Option<String>,
    pub(crate) description: Option<String>,
    candidates: Vec<Launch>,
    fallback: Catalog,
    plugin: Option<Arc<dyn ProviderPlugin>>,
    native: Option<Native>,
    enabled_by_default: bool,
    pub(crate) error: Option<String>,
    pub(crate) instance: Option<InstancePort>,
    order: Option<f64>,
    place: usize,
}

impl Provider {
    pub(crate) fn is_native(&self) -> bool {
        self.candidates
            .first()
            .is_some_and(|l| matches!(l.adapter, Adapter::Native(_)))
    }

    pub(crate) fn is_builtin(&self) -> bool {
        self.native.is_some()
    }

    pub(crate) fn is_base(&self) -> bool {
        self.extends.is_none() && self.plugin.is_some()
    }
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

fn configured(id: &str, p: ProviderConfig, builtin: Option<Provider>) -> anyhow::Result<Provider> {
    let Provider {
        name,
        fallback,
        candidates,
        plugin,
        native,
        enabled_by_default,
        ..
    } = builtin.unwrap_or_else(|| Provider {
        name: id.to_string(),
        enabled_by_default: true,
        ..Provider::default()
    });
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
            ..Default::default()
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
            ..Default::default()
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
        description: p.description,
        candidates,
        fallback,
        plugin,
        native,
        enabled_by_default,
        order: p.order,
        ..Provider::default()
    })
}

fn derived(
    id: &str,
    extends: &str,
    p: ProviderConfig,
    list: &BTreeMap<String, Provider>,
) -> anyhow::Result<Provider> {
    anyhow::ensure!(
        paseo_provider::instances::storage::valid_id(id),
        "[agents.providers.{id}] an id that extends a provider has lowercase letters, digits and dashes, and starts with a letter"
    );
    let Some(name) = p.name.filter(|name| !name.trim().is_empty()) else {
        anyhow::bail!("[agents.providers.{id}] extends = \"{extends}\" needs a name")
    };
    let mut out = Provider {
        name,
        extends: Some(extends.to_owned()),
        description: p.description,
        enabled_by_default: true,
        order: p.order,
        ..Provider::default()
    };
    let Some(base) = list.get(extends).filter(|base| base.is_base()) else {
        out.error = Some(format!(
            "Custom provider '{id}' extends unknown provider '{extends}'"
        ));
        return Ok(out);
    };
    out.fallback = base.fallback.clone();
    out.plugin = base.plugin.clone();
    out.native = base.native.clone();
    let native = match p.adapter.as_deref() {
        None => base.is_native(),
        Some("acp") => false,
        Some("native") if base.native.is_some() => true,
        Some("native") => {
            anyhow::bail!(
                "[agents.providers.{id}] adapter = \"native\": {extends} has no native adapter"
            )
        }
        Some(other) => {
            anyhow::bail!("[agents.providers.{id}] unknown adapter {other:?} (acp or native)")
        }
    };
    let env = |inherited: &BTreeMap<String, String>| {
        let mut env = inherited.clone();
        env.extend(p.env.clone());
        env
    };
    let inherited = base.candidates.first().map(|l| l.env.clone());
    if native != base.is_native() {
        if extends == "codex" {
            out.plugin = Some(crate::builtin::codex(native));
            out.fallback = crate::builtin::codex(native).fallback_catalog().into();
        }
        let launches = match &out.native {
            Some(n) if native => vec![n.launch.clone()],
            _ => out.plugin.as_ref().map_or(vec![], |p| p.launches()),
        };
        out.candidates = launches.into_iter().map(Launch::from).collect();
    } else {
        out.candidates = base.candidates.clone();
    }
    let adapter = match &out.native {
        Some(n) if native => Adapter::Native(n.spawn),
        _ => Adapter::Acp,
    };
    if let Some(command) = &p.command {
        out.candidates = vec![Launch {
            command: command.clone(),
            env: inherited.clone().unwrap_or_default(),
            ..Launch::default()
        }];
    }
    for launch in &mut out.candidates {
        launch.adapter = adapter;
        launch.args.extend(p.args.clone());
        launch.env = env(&launch.env);
        if extends == "codex"
            && native
            && p.command.is_none()
            && let Some(path) = p.env.get("CODEX_PATH")
        {
            launch.command = path.clone();
        }
    }
    Ok(out)
}

pub(crate) fn build(
    configured_providers: &BTreeMap<String, ProviderConfig>,
    saved: &Saved,
    plugins: &[Arc<dyn ProviderPlugin>],
) -> anyhow::Result<BTreeMap<String, Provider>> {
    let mut list = BTreeMap::new();
    let mut registered: Vec<String> = vec![];
    let configured_providers = &crate::instances::merge(configured_providers, saved);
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
    let claude_native = native_by_default("claude");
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
        if !registered.iter().any(|id| id == plugin.id()) {
            registered.push(plugin.id().to_string());
        }
        list.insert(
            plugin.id().to_string(),
            Provider {
                name: plugin.name().to_string(),
                candidates: launches
                    .into_iter()
                    .map(|l| Launch {
                        adapter,
                        ..l.into()
                    })
                    .collect(),
                fallback: plugin.fallback_catalog().into(),
                plugin: Some(plugin),
                native,
                enabled_by_default,
                ..Provider::default()
            },
        );
    }
    for (id, p) in configured_providers {
        if p.extends.is_some() {
            continue;
        }
        let builtin = list.remove(id);
        if builtin.is_none() && saved.contains_key(id) && p.command.is_none() {
            continue;
        }
        if builtin.is_none() {
            registered.push(id.clone());
        }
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
    let mut accounts = BTreeMap::new();
    for (id, p) in configured_providers {
        if let Some(extends) = &p.extends {
            let account = derived(id, extends, p.clone(), &list).unwrap_or_else(|e| Provider {
                name: p.name.clone().unwrap_or_else(|| id.clone()),
                extends: Some(extends.clone()),
                enabled_by_default: true,
                order: p.order,
                error: Some(e.to_string()),
                ..Provider::default()
            });
            if list.contains_key(id) {
                tracing::warn!(provider = id, "account ignored: a provider has its id");
                continue;
            }
            accounts.insert(id.clone(), account);
        }
    }
    registered.extend(accounts.keys().cloned());
    list.extend(accounts);
    for (place, id) in listing_order(&registered, &list).into_iter().enumerate() {
        if let Some(provider) = list.get_mut(&id) {
            provider.place = place;
        }
    }
    Ok(list)
}

fn listing_order(registered: &[String], list: &BTreeMap<String, Provider>) -> Vec<String> {
    let order = |id: &String| list.get(id).and_then(|p| p.order);
    let extends = |id: &String| list.get(id).and_then(|p| p.extends.as_ref());
    let (mut listed, rest): (Vec<_>, Vec<_>) = registered
        .iter()
        .cloned()
        .partition(|id| order(id).is_some());
    listed.sort_by(|a, b| order(a).partial_cmp(&order(b)).unwrap_or(Ordering::Equal));
    for id in rest {
        let original =
            extends(&id).and_then(|base| Some((base, listed.iter().position(|l| l == base)?)));
        let Some((base, at)) = original else {
            listed.push(id);
            continue;
        };
        let after = listed[at + 1..]
            .iter()
            .take_while(|l| extends(l) == Some(base))
            .count();
        listed.insert(at + 1 + after, id);
    }
    listed
}

fn read_set(ctx: &Ctx, key: &str) -> anyhow::Result<BTreeSet<String>> {
    Ok(match ctx.db.kv_get_now(key)? {
        Some(value) => serde_json::from_str(&value)?,
        None => BTreeSet::new(),
    })
}

pub(crate) fn init_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS provider_cache (provider TEXT PRIMARY KEY, json TEXT NOT NULL);",
    )?;
    Ok(())
}

pub(crate) const DISABLED_KEY: &str = "agents.disabled_providers";
pub(crate) const ENABLED_KEY: &str = "agents.enabled_providers";

pub struct Providers {
    pub(crate) configured: BTreeMap<String, ProviderConfig>,
    pub(crate) plugins: Mutex<Vec<Arc<dyn ProviderPlugin>>>,
    pub(crate) saved: Mutex<Saved>,
    pub(crate) rebuilding: Mutex<()>,
    pub(crate) accounts: Arc<InstanceStorage>,
    pub(crate) hooks: crate::instances::HookSource,
    pub(crate) removals: tokio_util::task::TaskTracker,
    pub(crate) list: Mutex<Arc<BTreeMap<String, Provider>>>,
    pub(crate) cache: Mutex<HashMap<String, Catalog>>,
    pub(crate) disabled: Mutex<BTreeSet<String>>,
    pub(crate) enabled: Mutex<BTreeSet<String>>,
}

impl Providers {
    pub fn load(ctx: &Ctx) -> anyhow::Result<Self> {
        Self::load_with(ctx, crate::instances::system_hooks)
    }

    pub(crate) fn load_with(
        ctx: &Ctx,
        hooks: crate::instances::HookSource,
    ) -> anyhow::Result<Self> {
        let cfg: AgentsConfig = ctx.config.section("agents")?;
        let plugins = ctx.services.get::<ProviderPlugins>();
        let plugins = plugins.as_ref().map_or(vec![], |p| p.0.clone());
        let saved = crate::instances::load(ctx)?;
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
        let providers = Self {
            configured: cfg.providers,
            plugins: Mutex::new(plugins),
            saved: Mutex::new(saved),
            rebuilding: Mutex::new(()),
            accounts: InstanceStorage::new(&ctx.config.home),
            hooks,
            removals: Default::default(),
            list: Mutex::default(),
            cache: Mutex::new(cache),
            disabled: Mutex::new(read_set(ctx, DISABLED_KEY)?),
            enabled: Mutex::new(read_set(ctx, ENABLED_KEY)?),
        };
        providers.set_list(|_| ())?;
        Ok(providers)
    }

    pub fn set_plugins(&self, plugins: &[Arc<dyn ProviderPlugin>]) -> anyhow::Result<()> {
        self.set_list(|providers| *paseo_core::lock(&providers.plugins) = plugins.to_vec())
    }

    fn set_list(&self, change: impl FnOnce(&Self)) -> anyhow::Result<()> {
        let _rebuilding = paseo_core::lock(&self.rebuilding);
        change(self);
        let list = self.build_with(&paseo_core::lock(&self.saved))?;
        *paseo_core::lock(&self.list) = Arc::new(list);
        Ok(())
    }

    pub(crate) fn current(&self) -> Arc<BTreeMap<String, Provider>> {
        paseo_core::lock(&self.list).clone()
    }

    pub fn env(&self, id: &str) -> BTreeMap<String, String> {
        let list = self.current();
        let Some(p) = list.get(id) else {
            return BTreeMap::new();
        };
        let home = p.instance.as_ref().and_then(crate::instances::home);
        p.candidates
            .first()
            .map(|l| {
                let mut env = l.env.clone();
                env.extend(home);
                env
            })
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

    #[cfg(test)]
    pub fn resolve(&self, id: &str) -> ApiResult<Launch> {
        self.candidate(id)
    }

    pub async fn resolve_agent(&self, id: &str) -> ApiResult<Launch> {
        let launch = self.launch(id).await?;
        self.check(id, &launch).await?;
        Ok(launch)
    }

    pub(crate) async fn launch(&self, id: &str) -> ApiResult<Launch> {
        let list = self.current();
        let mut launch = self.candidate(id)?;
        if let Some(provider) = list.get(id) {
            crate::instances::apply(id, provider, &mut launch)
                .await
                .map_err(|error| ApiError::unavailable(error.to_string()))?;
        }
        Ok(launch)
    }

    pub async fn resolve_checked(&self, id: &str) -> ApiResult<Launch> {
        self.require_enabled(id)?;
        self.resolve_agent(id).await
    }

    pub(crate) async fn launches(&self) -> Vec<(String, Launch)> {
        let ids = self.ids().into_iter().filter(|id| self.enabled(id));
        let launches = ids.map(|id| async move { Some((self.launch(&id).await.ok()?, id)) });
        futures::future::join_all(launches)
            .await
            .into_iter()
            .flatten()
            .map(|(launch, id)| (id, launch))
            .collect()
    }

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

    pub fn side(&self, id: &str) -> Option<Arc<dyn paseo_plugin::SideConversations>> {
        self.plugin(id)?.side_conversations()
    }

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

    pub fn transcripts(
        &self,
        id: &str,
    ) -> Option<(Arc<dyn paseo_plugin::Transcripts>, std::path::PathBuf)> {
        self.transcripts_in(id, &self.env(id))
    }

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
        if self.base(id) == "claude" && provider.is_native() {
            return crate::builtin::claude_native_verified();
        }
        provider.plugin.as_ref()?.verified()
    }

    pub fn base(&self, id: &str) -> String {
        self.current()
            .get(id)
            .and_then(|p| p.extends.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    pub(crate) fn stores(&self) -> HashMap<String, String> {
        let mut first = HashMap::new();
        let mut ids = self.ids();
        ids.sort_by_cached_key(|id| (!self.enabled(id), id.clone()));
        ids.into_iter()
            .map(|id| {
                let dir = self.transcripts(&id).map(|(_, dir)| dir);
                let store = match dir {
                    Some(dir) => {
                        let dir = dir.canonicalize().unwrap_or(dir);
                        first
                            .entry((self.base(&id), dir))
                            .or_insert_with(|| id.clone())
                            .clone()
                    }
                    None => id.clone(),
                };
                (id, store)
            })
            .collect()
    }

    pub fn plugin(&self, id: &str) -> Option<Arc<dyn ProviderPlugin>> {
        self.current().get(id).and_then(|p| p.plugin.clone())
    }

    fn candidate(&self, id: &str) -> ApiResult<Launch> {
        let list = self.current();
        let p = list
            .get(id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown provider {id}")))?;
        if let Some(error) = &p.error {
            return Err(ApiError::unavailable(error.clone()));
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

    pub fn catalog(&self, id: &str) -> Catalog {
        paseo_core::lock(&self.cache)
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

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

    pub async fn list(&self) -> Vec<ProviderInfo> {
        let list = self.current();
        let mut listed: Vec<_> = list.iter().collect();
        listed.sort_by_key(|(_, p)| p.place);
        let statuses = futures::future::join_all(listed.into_iter().map(|(id, p)| async move {
            let installed = p.candidates.iter().find(|l| which(&l.command).is_some());
            let mut config_error = p.error.clone();
            let mut launch = installed.cloned();
            if let Some(launch) = launch.as_mut().filter(|_| self.enabled(id)) {
                let applied = crate::instances::apply(id, p, launch).await;
                config_error = applied.err().map(|error| error.to_string());
            }
            let launch = launch.as_ref().map(plugin_launch);
            let status = match &p.plugin {
                Some(plugin) => {
                    let s = plugin.status(launch.as_ref()).await;
                    (s.available, s.diagnostic)
                }
                None => (installed.is_some(), None),
            };
            (id, p, launch, status, config_error)
        }))
        .await;
        statuses
            .into_iter()
            .map(|(id, p, launch, (available, diagnostic), config_error)| {
                let mut cat = self.catalog(id);
                if cat.models.is_empty() {
                    cat.models = p.fallback.models.clone();
                }
                if cat.modes.is_empty() {
                    cat.modes = p.fallback.modes.clone();
                }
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
                    available: available && config_error.is_none(),
                    enabled: Some(self.enabled(id)),
                    diagnostic: config_error.clone().or(diagnostic),
                    models: cat.models,
                    modes: cat.modes,
                    default_mode,
                    extends: p.extends.clone(),
                    config_error,
                }
            })
            .collect()
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Fingerprint {
    launch: Launch,
    files: Vec<Option<FileStamp>>,
}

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
        let path = resolved.env.get("PATH").cloned().unwrap_or_default();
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

fn mode_permission(p: &Provider, id: &str) -> Option<ModePermission> {
    let plugin = p.plugin.as_ref()?;
    if plugin.auto_accept_mode().is_some_and(|a| a.mode.id == id) {
        return Some(ModePermission::UNATTENDED);
    }
    plugin.mode_permission(id)
}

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

pub(crate) fn plugin_launch(l: &Launch) -> ProviderLaunch {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PASEO_") && !l.unset_env.contains(k))
        .collect();
    env.extend(l.env.clone());
    ProviderLaunch {
        command: which(&l.command)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| l.command.clone()),
        args: l.args.clone(),
        unset_env: l.unset_env.clone(),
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
        let providers = load("")?;
        providers.set_plugins(&[Arc::new(Override)])?;
        assert_eq!(launch(&providers).command, "custom-claude");
        assert_eq!(launch(&providers).adapter, Adapter::Acp);
        providers.set_plugins(&[])?;
        assert!(matches!(launch(&providers).adapter, Adapter::Native(_)));
        for (body, command) in [
            ("command = \"x\"", "x"),
            ("adapter = \"acp\"", "claude-agent-acp"),
        ] {
            let providers = load(&format!("[agents.providers.claude]\n{body}\n"))?;
            assert_eq!(launch(&providers).command, command);
            assert_eq!(launch(&providers).adapter, Adapter::Acp);
        }
        Ok(())
    }

    #[test]
    fn a_home_that_still_configures_the_claude_worker_loads() -> anyhow::Result<()> {
        for key in [
            "claude_transport",
            "claude_runtime_safety",
            "claude_task_details",
            "claude_subagents",
        ] {
            for value in ["sdk-worker", "native", "typescript", "rust", "anything"] {
                let dir = tempfile::tempdir()?;
                std::fs::write(
                    dir.path().join("config.toml"),
                    format!("[agents]\nresume_on_startup = true\n{key} = \"{value}\"\n"),
                )?;
                let config = Config::load(dir.path())?;
                assert!(config.section::<AgentsConfig>("agents")?.resume_on_startup);
                let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
                let list = Providers::load(&ctx)?.current();
                let claude = &list["claude"].candidates[0];
                assert!(
                    matches!(claude.adapter, Adapter::Native(_)),
                    "{key}={value}"
                );
            }
        }
        Ok(())
    }

    const EXPECT: &str = "PASEO_TEST_RESOLVE_EXPECT";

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
            ..Default::default()
        }
    }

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
        let install = |v: &str| -> anyhow::Result<()> {
            let link = bin.join("claude");
            let _ = std::fs::remove_file(&link);
            Ok(std::os::unix::fs::symlink(versions.join(v), link)?)
        };
        let env =
            json!({"PATH": bin, "CLAUDE_CONFIG_DIR": config, "CLAUDE_CODE_EXECUTABLE": "claude"});
        for (adapter, command) in [("acp", "claude-agent-acp"), ("native", "claude")] {
            for v in ["1", "2"] {
                std::fs::write(versions.join(v), "cli")?;
            }
            let _ = std::fs::remove_file(config.join("settings.json"));
            install("1")?;
            let list = build(
                &BTreeMap::from([(
                    "claude".into(),
                    provider(json!({"adapter": adapter, "env": env})),
                )]),
                &Saved::new(),
                &[],
            )?;
            let claude = &list["claude"];
            assert_eq!(claude.candidates[0].command, command);
            let read = || Fingerprint::read(&claude.candidates[0], claude.plugin.as_deref());

            let first = read();
            assert!(
                read() == first,
                "{adapter}: unchanged files changed the fingerprint"
            );
            install("2")?;
            let upgraded = read();
            assert!(upgraded != first, "{adapter}: the upgraded CLI was missed");
            std::fs::write(versions.join("2"), "rewritten")?;
            let rewritten = read();
            assert!(
                rewritten != upgraded,
                "{adapter}: the rewritten CLI was missed"
            );
            std::fs::write(config.join("settings.json"), "{}")?;
            let settings = read();
            assert!(settings != rewritten, "{adapter}: the settings were missed");
        }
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
        let list = build(&BTreeMap::from([("codex".into(), cfg)]), &Saved::new(), &[])?;
        let p = &list["codex"];
        assert_eq!(p.candidates[0].command, "codex-acp");
        let read = || Fingerprint::read(&p.candidates[0], p.plugin.as_deref());
        let first = read();
        assert!(read() == first);
        std::fs::write(&codex, "2.0")?;
        assert!(read() != first);
        let mut launch = p.candidates[0].clone();
        let before = read();
        launch.env.insert("ACCOUNT".into(), "other".into());
        assert!(Fingerprint::read(&launch, p.plugin.as_deref()) != before);
        Ok(())
    }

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
    fn codex_defaults_to_app_server_without_reinterpreting_overrides() -> anyhow::Result<()> {
        use serde_json::json;
        let providers = build(&BTreeMap::new(), &Saved::new(), &[])?;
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
        let plugins = build(&BTreeMap::new(), &Saved::new(), &[Arc::new(Override)])?;
        assert_eq!(plugins["codex"].candidates[0].command, "custom-codex");
        assert_eq!(plugins["codex"].candidates[0].adapter, Adapter::Acp);

        let resolve = |config| -> anyhow::Result<Provider> {
            Ok(build(
                &BTreeMap::from([("codex".into(), provider(config))]),
                &Saved::new(),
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
                ..Provider::default()
            })
        };
        let p = configured("codex", provider(json!({"adapter": "native"})), builtin())?;
        assert_eq!(p.candidates.len(), 1);
        assert_eq!(p.candidates[0].command, "codex");
        assert_eq!(p.candidates[0].args, ["app-server"]);
        assert!(matches!(p.candidates[0].adapter, Adapter::Native(_)));
        assert_eq!(p.name, "Codex");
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
        assert!(configured("claude", provider(json!({"adapter": "native"})), None).is_err());
        assert!(configured("codex", provider(json!({"adapter": "grpc"})), builtin()).is_err());
        assert!(configured("mine", provider(json!({"name": "x"})), None).is_err());
        Ok(())
    }
}
