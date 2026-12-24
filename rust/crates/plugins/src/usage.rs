//! The usage engine: discovers accounts across scopes, fetches reports, caches them and streams
//! each one on the `usage.report` topic. A port of
//! `packages/server/src/server/plugins/usage-sources/index.ts`.
//!
//! - A report is one account of one source: id `<source id>:<account key>`. An account found in
//!   several scopes is one report whose logins keep discovery order (global first).
//! - Fetches are cached per (report id, login inputs) for the source's `cache_ttl_ms`, else 5
//!   minutes. An error report is retried after 30 s, doubling per consecutive error up to the TTL,
//!   and not before its `retry_at`. `force` skips the cache but joins a fetch already running.
//! - When every login of an automatic source fails with a future `retry_at` (a vendor rate limit)
//!   and the report has an earlier available reading, the report stays available with that reading
//!   and `refresh_deferred` for up to 30 minutes from the first such failure. After that it becomes
//!   the error without another fetch.
//! - All logins of a report are fetched at once with a 20 s deadline each; the first available
//!   report in login order wins. When every login fails, `login_errors` lists them all.
//! - A report that is not available carries `last_successful`, the last available one.
//! - A [`Refresh::Manual`] source is fetched only with `force`. Until then its report is
//!   `not_fetched`; after that the last result stands, with no TTL or error retry, and its cache
//!   belongs to the report id, not the login inputs.
//! - A report lists the providers that run on its account. The list is kept beside the cached
//!   reports, not inside them, so renaming a provider changes it without another fetch.
//! - Sources run in parallel and each streams its reports as soon as they are fetched, so a slow
//!   source never delays another.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, lock};
use paseo_plugin::UsageSource;
use paseo_plugin::usage::{
    Launch, ProfileTarget, ProfileUsage, ProfileUsageReport, Refresh, ScopeKind, UsageAccount,
    UsageReport, UsageScope, UsageSourceMeta, UsageWindow,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;

use crate::provider_env::{
    ConfiguredProviders, HostProvider, ProviderEnvironment, ProviderEnvironments,
    ProviderInstanceRef, ProviderSnapshot, UsageProviders, select_provider_usage_env,
};

/// Where the engine gets its sources: the plugin registry in the daemon, a fixed list in tests.
#[async_trait::async_trait]
pub trait SourceSet: Send + Sync {
    async fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>>;
}

/// A fixed list of sources.
pub struct StaticSources(pub Vec<Arc<dyn UsageSource>>);

#[async_trait::async_trait]
impl SourceSet for StaticSources {
    async fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        self.0.clone()
    }
}

/// One report as clients see it (`usage.list` results and `usage.report` deltas).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ReportEntry {
    /// `<source id>:<account key>`.
    pub id: String,
    pub source_id: String,
    pub source_label: String,
    /// SVG markup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub account: AccountLabel,
    /// ISO-8601, when the fetch started.
    pub fetched_at: String,
    /// ISO-8601, when an available report arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successful_at: Option<String>,
    /// `false` when none of the providers this report belongs to is installed: hide it by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_enabled: Option<bool>,
    /// The providers running on this account; empty when no provider owns its logins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_instances: Vec<ProviderInstanceRef>,
    /// `manual` when the source fetches only on the user's Refresh; absent means `automatic`.
    #[serde(default, skip_serializing_if = "Refresh::is_automatic")]
    #[schemars(with = "Option<String>")]
    pub refresh: Refresh,
    /// `{status:"available", ...}`, `{status:"unavailable", problem}`, `{status:"error", error}`
    /// or, for a manual source not refreshed yet, `{status:"not_fetched"}`.
    #[schemars(with = "Value")]
    pub report: UsageReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful: Option<LastSuccessful>,
    /// Present while a vendor rate limit defers the refresh and `report` is still the last
    /// available reading (`successful_at` is when that reading arrived).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_deferred: Option<RefreshDeferred>,
    /// Every login's failure when none succeeded, in login order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_errors: Vec<LoginError>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct AccountLabel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct LastSuccessful {
    pub fetched_at: String,
    #[schemars(with = "Value")]
    pub report: UsageReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RefreshDeferred {
    /// The vendor's error, e.g. "Rate limited by Claude.".
    pub reason: String,
    /// ISO-8601, when the next fetch is allowed.
    pub retry_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct LoginError {
    pub harness: String,
    #[schemars(with = "Value")]
    pub report: UsageReport,
}

#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    pub force: bool,
    pub ids: Option<Vec<String>>,
    pub agent_id: Option<String>,
    /// Gets each report as soon as it is ready. Dropped when `list` returns.
    pub reports: Option<mpsc::UnboundedSender<ReportEntry>>,
}

#[derive(Debug, Clone)]
pub struct Timing {
    /// For sources without their own `cache_ttl_ms`.
    pub ttl: Duration,
    pub error_retry: Duration,
    pub login_deadline: Duration,
    /// How long a vendor backoff with an earlier reading stays calm before it shows as an error.
    pub transient_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(300),
            error_retry: Duration::from_secs(30),
            login_deadline: Duration::from_secs(20),
            transient_grace: Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Clone)]
struct Login {
    scope: UsageScope,
    input: Value,
    harness: String,
    provider: Option<String>,
}

#[derive(Clone)]
struct Known {
    source: Arc<dyn UsageSource>,
    meta: UsageSourceMeta,
    label: Option<String>,
    logins: Vec<Login>,
    /// The providers running on this account, as the last host listing saw them.
    provider_instances: Vec<ProviderInstanceRef>,
}

/// Reports in discovery order.
type Reports = Vec<(String, Known)>;

fn merge_into(into: &mut Reports, reports: &Reports) {
    for (id, r) in reports {
        match into.iter_mut().find(|(i, _)| i == id) {
            Some((_, known)) => {
                for instance in &r.provider_instances {
                    if !known.provider_instances.iter().any(|i| i.id == instance.id) {
                        known.provider_instances.push(instance.clone());
                    }
                }
                for login in &r.logins {
                    let canon = canonical(&login.input);
                    if !known.logins.iter().any(|l| canonical(&l.input) == canon) {
                        known.logins.push(login.clone());
                    }
                }
            }
            None => into.push((id.clone(), r.clone())),
        }
    }
}

/// Names the providers behind one scope's reports: a configured scope's logins run its provider,
/// the host's own logins run the unconfigured providers whose store holds them. Replaces what an
/// earlier listing left on a reused report, so a rename takes effect.
fn name_providers(
    reports: &mut Reports,
    configured: Option<&ProviderInstanceRef>,
    host_providers: &[HostProvider],
) {
    for (_, known) in reports {
        known.provider_instances = match configured {
            Some(instance) => vec![instance.clone()],
            None => host_providers
                .iter()
                .filter(|host| {
                    known.logins.iter().any(|login| {
                        let owner = login.provider.as_ref().or(known.meta.provider.as_ref());
                        owner == Some(&host.provider)
                    })
                })
                .map(|host| host.instance.clone())
                .collect(),
        };
    }
}

struct Cached {
    /// When a list fetches again; `None` for a manual source, which only a forced fetch replaces.
    stale_at: Option<Instant>,
    entry: ReportEntry,
}

impl Cached {
    fn fresh(&self) -> bool {
        self.stale_at.is_none_or(|at| Instant::now() < at)
    }
}

/// A vendor backoff: every login failed with a future `retry_at`.
struct Backoff {
    /// The first failure of this run of backoffs.
    started: Instant,
    retry: Instant,
    /// The failure itself, shown once the grace runs out.
    report: UsageReport,
    login_errors: Vec<LoginError>,
}

struct Session {
    provider: String,
    model: Option<String>,
    /// Per source id.
    reports: HashMap<String, Reports>,
}

/// Which scope a host listing discovered in, and where its result is kept.
enum Slot {
    Global,
    Configured {
        key: String,
        instance: ProviderInstanceRef,
    },
    Agent(String),
}

type Pending = Shared<BoxFuture<'static, ReportEntry>>;

#[derive(Default)]
struct State {
    cache: HashMap<String, Cached>,
    failures: HashMap<String, u32>,
    successful: HashMap<String, LastSuccessful>,
    pending: HashMap<String, (u64, Pending)>,
    backoff: HashMap<String, Backoff>,
    /// Promotes a deferred report when its grace runs out, with no list or fetch needed.
    grace_timers: HashMap<String, tokio::task::AbortHandle>,
    /// Last global discovery per source id, kept when a discovery fails.
    global: HashMap<String, Reports>,
    /// Last discovery per configured-provider scope (`<source id>\n<scope key>`), kept when that
    /// scope's discovery fails. Dropped once the provider's configuration changes or goes.
    configured: HashMap<String, Reports>,
    /// Agents listed with `agent_id`; a full list rediscovers their session scopes.
    by_agent: BTreeMap<String, Session>,
    /// Every report from the last discoveries, for `ids` and `observe`.
    known: BTreeMap<String, Known>,
}

impl State {
    /// `entry` naming the providers now running on its account. Cached entries carry no names.
    fn attribute(&self, mut entry: ReportEntry) -> ReportEntry {
        entry.provider_instances = self
            .known
            .get(&entry.id)
            .map(|known| known.provider_instances.clone())
            .unwrap_or_default();
        entry
    }
}

pub struct UsageEngine {
    sources: Arc<dyn SourceSet>,
    providers: Arc<dyn ProviderEnvironments>,
    home: PathBuf,
    env: BTreeMap<String, String>,
    timing: Timing,
    state: Mutex<State>,
    tx: broadcast::Sender<(u64, ReportEntry)>,
    seq: AtomicU64,
    next_pending: AtomicU64,
}

impl UsageEngine {
    /// `home` and `env` make the global scope: the daemon's home directory and environment.
    /// Configured providers come from the daemon's config ([`ConfiguredProviders`]).
    pub fn new(
        sources: Arc<dyn SourceSet>,
        home: PathBuf,
        env: BTreeMap<String, String>,
        timing: Timing,
    ) -> Arc<Self> {
        Self::with_providers(sources, Arc::new(ConfiguredProviders), home, env, timing)
    }

    /// [`UsageEngine::new`] with the configured providers from `providers`.
    pub fn with_providers(
        sources: Arc<dyn SourceSet>,
        providers: Arc<dyn ProviderEnvironments>,
        home: PathBuf,
        env: BTreeMap<String, String>,
        timing: Timing,
    ) -> Arc<Self> {
        Arc::new(Self {
            sources,
            providers,
            home,
            env,
            timing,
            state: Mutex::new(State::default()),
            tx: broadcast::channel(256).0,
            seq: AtomicU64::new(0),
            next_pending: AtomicU64::new(1),
        })
    }

    /// The `usage.report` stream: `(seq, entry)` for every report `list` or `observe` produced.
    pub fn subscribe(
        &self,
    ) -> (
        u64,
        Vec<ReportEntry>,
        broadcast::Receiver<(u64, ReportEntry)>,
    ) {
        let rx = self.tx.subscribe();
        let st = lock(&self.state);
        let mut cached: Vec<ReportEntry> = st
            .cache
            .values()
            .map(|c| st.attribute(c.entry.clone()))
            .collect();
        cached.sort_by(|a, b| a.id.cmp(&b.id));
        cached.dedup_by(|a, b| a.id == b.id);
        (self.seq.load(Ordering::SeqCst), cached, rx)
    }

    fn emit(&self, entry: &ReportEntry) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send((seq, entry.clone()));
    }

    fn global_scope(&self) -> UsageScope {
        UsageScope {
            home: self.home.clone(),
            env: self.env.clone(),
            launch: None,
            kind: ScopeKind::Global,
        }
    }

    fn session_scope(&self, provider: &str, model: Option<String>) -> UsageScope {
        UsageScope {
            kind: ScopeKind::Session {
                provider: provider.into(),
                model,
                offline: false,
            },
            ..self.global_scope()
        }
    }

    /// Where `meta`'s source looks up a session on `provider`: that provider's own login when it
    /// has one, else the host's. `None` when the session is on a login the source cannot see.
    fn session_scope_for(
        &self,
        meta: &UsageSourceMeta,
        provider: &str,
        model: Option<String>,
        providers: &UsageProviders,
    ) -> Option<UsageScope> {
        if providers.unresolved.contains(provider) {
            return None;
        }
        let host = providers.host_providers.iter();
        if let Some(host) = host.clone().find(|p| p.instance.id == provider) {
            return Some(self.session_scope(&host.provider, model));
        }
        let mut environments = providers.environments.iter();
        let Some(account) = environments.find(|p| p.id == provider) else {
            return Some(self.session_scope(provider, model));
        };
        let owner = meta.provider.as_ref() == Some(&account.provider);
        if !owner && !meta.providers.contains(&account.provider) {
            return Some(self.session_scope(&account.provider, model));
        }
        let found = self
            .configured_scopes(meta, std::slice::from_ref(account))
            .pop();
        let Some((_, _, mut scope)) = found else {
            // Its settings do not move the login this source reads. An account's are its own.
            return (account.id == account.provider).then(|| self.session_scope(provider, model));
        };
        if let ScopeKind::Session { model: of, .. } = &mut scope.kind {
            *of = model;
        }
        Some(scope)
    }

    /// The configured-provider scopes `meta`'s source discovers, as `(state key, provider, scope)`.
    /// A scope goes only to a source that owns the provider or lists it in `providers`, and its
    /// `env` holds only the base locator keys and the source's `locator_env_keys`. The owner also
    /// gets the provider's launch with its whole environment (TypeScript's `resolveHostScopes`).
    fn configured_scopes(
        &self,
        meta: &UsageSourceMeta,
        provider_envs: &[ProviderEnvironment],
    ) -> Vec<(String, ProviderInstanceRef, UsageScope)> {
        let mut out: Vec<(String, ProviderInstanceRef, UsageScope)> = Vec::new();
        for pe in provider_envs {
            let owner = meta.provider.as_deref() == Some(pe.provider.as_str());
            if !owner && !meta.providers.contains(&pe.provider) {
                continue;
            }
            let env = select_provider_usage_env(
                &pe.env,
                pe.configured_env_keys.as_deref(),
                &meta.locator_env_keys,
            );
            let launch = match &pe.launch {
                Some((command, args)) if owner => Some(Launch {
                    command: command.clone(),
                    args: args.clone(),
                    env: pe.env.clone(),
                }),
                _ => None,
            };
            if env.is_none() && launch.is_none() {
                continue;
            }
            let scope = UsageScope {
                home: self.home.clone(),
                env: env.unwrap_or_default(),
                launch,
                kind: ScopeKind::Session {
                    provider: pe.provider.clone(),
                    model: None,
                    offline: false,
                },
            };
            // Two accounts with the same settings are still two providers.
            let key = format!(
                "{}\n{}\n{}",
                meta.id,
                pe.id,
                canonical(&serde_json::to_value(&scope).unwrap_or(Value::Null))
            );
            if !out.iter().any(|(k, _, _)| *k == key) {
                let instance = ProviderInstanceRef {
                    id: pe.id.clone(),
                    label: pe.label.clone(),
                };
                out.push((key, instance, scope));
            }
        }
        out
    }

    /// Discover and fetch. Every report goes to `opts.reports` and the `usage.report` topic as
    /// soon as it is ready; the returned list holds them all in source, then discovery, order.
    pub async fn list(
        self: &Arc<Self>,
        ctx: &Ctx,
        opts: ListOptions,
    ) -> ApiResult<Vec<ReportEntry>> {
        let sink = opts.reports.as_ref();
        if opts.agent_id.is_some() && opts.ids.is_some() {
            return Err(ApiError::bad_request("agent_id and ids cannot be combined"));
        }
        if let Some(agent_id) = &opts.agent_id {
            let (provider, model) = agent_session(ctx, agent_id).await?;
            let sources = self.sources.usage_sources().await;
            let hints = ProviderSnapshot::new(ctx);
            let providers = self.providers.usage_providers(&hints, &self.env).await;
            let found = self
                .discover_session(&sources, &provider, &model, &providers)
                .await;
            let reports: HashMap<String, Reports> =
                sources.iter().map(|s| s.meta().id).zip(found).collect();
            let all: Reports = sources
                .iter()
                .flat_map(|s| reports.get(&s.meta().id).cloned().unwrap_or_default())
                .collect();
            {
                let mut st = lock(&self.state);
                st.by_agent.insert(
                    agent_id.clone(),
                    Session {
                        provider,
                        model,
                        reports,
                    },
                );
                for (id, k) in &all {
                    st.known.entry(id.clone()).or_insert_with(|| k.clone());
                }
            }
            return Ok(self.fetch_all(all, opts.force, None, sink).await);
        }
        if let Some(ids) = &opts.ids {
            let mut seen = HashSet::new();
            let all: Reports = {
                let st = lock(&self.state);
                ids.iter()
                    .filter(|id| seen.insert(id.as_str()))
                    .filter_map(|id| st.known.get(id).map(|k| (id.clone(), k.clone())))
                    .collect()
            };
            let hints = ProviderSnapshot::new(ctx);
            return Ok(self.fetch_all(all, opts.force, Some(&hints), sink).await);
        }
        self.list_all(ctx, opts.force, sink).await
    }

    /// The reports of each profile target's session scope, in target order. Nothing is remembered:
    /// a profile is not an agent, so its logins stay out of `known` and the agent scopes.
    pub async fn reports_for_targets(
        self: &Arc<Self>,
        ctx: &Ctx,
        targets: &[ProfileTarget],
    ) -> Vec<Vec<ReportEntry>> {
        let sources = self.sources.usage_sources().await;
        let hints = ProviderSnapshot::new(ctx);
        let providers = self.providers.usage_providers(&hints, &self.env).await;
        let mut out = Vec::with_capacity(targets.len());
        for target in targets {
            let found = self
                .discover_session(&sources, &target.provider, &target.model, &providers)
                .await;
            let all: Reports = found.into_iter().flatten().collect();
            out.push(self.fetch_all(all, false, None, None).await);
        }
        out
    }

    /// What each source finds for a session, in source order.
    async fn discover_session(
        &self,
        sources: &[Arc<dyn UsageSource>],
        provider: &str,
        model: &Option<String>,
        providers: &UsageProviders,
    ) -> Vec<Reports> {
        futures::future::join_all(sources.iter().map(|source| async move {
            let scope = self.session_scope_for(&source.meta(), provider, model.clone(), providers);
            match scope {
                Some(scope) => self.discover(source.clone(), scope, None, None).await,
                None => Reports::new(),
            }
        }))
        .await
    }

    async fn list_all(
        self: &Arc<Self>,
        ctx: &Ctx,
        force: bool,
        sink: Option<&mpsc::UnboundedSender<ReportEntry>>,
    ) -> ApiResult<Vec<ReportEntry>> {
        let sources = self.sources.usage_sources().await;
        // Agents listed before: drop the ones that are gone, refresh provider and model.
        let agents: Vec<String> = lock(&self.state).by_agent.keys().cloned().collect();
        let sessions =
            futures::future::join_all(agents.iter().map(|a| agent_session(ctx, a))).await;
        let mut running: Vec<(String, String, Option<String>)> = Vec::new();
        {
            let mut st = lock(&self.state);
            for (agent, session) in agents.iter().zip(sessions) {
                match session {
                    Ok((provider, model)) => {
                        running.push((agent.clone(), provider.clone(), model.clone()));
                        if let Some(s) = st.by_agent.get_mut(agent)
                            && (s.provider != provider || s.model != model)
                        {
                            *s = Session {
                                provider,
                                model,
                                reports: HashMap::new(),
                            };
                        }
                    }
                    Err(_) => {
                        st.by_agent.remove(agent);
                    }
                }
            }
        }
        let hints = ProviderSnapshot::new(ctx);
        let providers = self.providers.usage_providers(&hints, &self.env).await;
        let mut active_configured = HashSet::new();
        let per_source = sources.iter().map(|source| {
            // Global first, then the configured providers this source handles, then agents.
            let meta = source.meta();
            let mut slots: Vec<(Slot, UsageScope)> = vec![(Slot::Global, self.global_scope())];
            for (key, instance, scope) in self.configured_scopes(&meta, &providers.environments) {
                active_configured.insert(key.clone());
                slots.push((Slot::Configured { key, instance }, scope));
            }
            slots.extend(running.iter().filter_map(|(agent, provider, model)| {
                let scope = self.session_scope_for(&meta, provider, model.clone(), &providers)?;
                Some((Slot::Agent(agent.clone()), scope))
            }));
            let hints = &hints;
            let host_providers = &providers.host_providers;
            async move {
                let id = meta.id;
                let found = {
                    let st = lock(&self.state);
                    slots
                        .iter()
                        .map(|(slot, scope)| {
                            let (previous, harness) = match slot {
                                Slot::Global => (st.global.get(&id).cloned(), None),
                                Slot::Configured { key, instance } => (
                                    st.configured.get(key).cloned(),
                                    Some(instance.label.clone()),
                                ),
                                Slot::Agent(_) => (None, None),
                            };
                            self.discover(source.clone(), scope.clone(), previous, harness)
                        })
                        .collect::<Vec<_>>()
                };
                let mut found = futures::future::join_all(found).await;
                for ((slot, _), reports) in slots.iter().zip(&mut found) {
                    match slot {
                        Slot::Global => name_providers(reports, None, host_providers),
                        Slot::Configured { instance, .. } => {
                            name_providers(reports, Some(instance), host_providers);
                        }
                        Slot::Agent(_) => {}
                    }
                }
                let mut merged = Reports::new();
                {
                    let mut st = lock(&self.state);
                    for ((slot, _), reports) in slots.iter().zip(&found) {
                        merge_into(&mut merged, reports);
                        match slot {
                            Slot::Global => {
                                st.global.insert(id.clone(), reports.clone());
                            }
                            Slot::Configured { key, .. } => {
                                st.configured.insert(key.clone(), reports.clone());
                            }
                            Slot::Agent(a) => {
                                if let Some(s) = st.by_agent.get_mut(a) {
                                    s.reports.insert(id.clone(), reports.clone());
                                }
                            }
                        }
                    }
                    // The fetches below read their names from here.
                    st.known.extend(merged.iter().cloned());
                }
                let entries = self
                    .fetch_all(merged.clone(), force, Some(hints), sink)
                    .await;
                (merged, entries)
            }
        });
        let results = futures::future::join_all(per_source).await;
        let mut out = Vec::new();
        let mut known = BTreeMap::new();
        for (merged, entries) in results {
            for (id, k) in merged {
                known.entry(id).or_insert(k);
            }
            out.extend(entries);
        }
        let mut st = lock(&self.state);
        let live: HashSet<String> = sources.iter().map(|s| s.meta().id).collect();
        st.global.retain(|id, _| live.contains(id));
        st.configured
            .retain(|key, _| active_configured.contains(key));
        let mut active: HashSet<String> = known.iter().map(|(id, k)| identity(id, k)).collect();
        for session in st.by_agent.values() {
            for reports in session.reports.values() {
                active.extend(reports.iter().map(|(id, k)| identity(id, k)));
            }
        }
        st.successful.retain(|k, _| active.contains(k));
        st.failures.retain(|k, _| active.contains(k));
        st.cache.retain(|k, _| active.contains(k));
        st.backoff.retain(|k, _| active.contains(k));
        st.grace_timers.retain(|k, timer| {
            let keep = active.contains(k);
            if !keep {
                timer.abort();
            }
            keep
        });
        st.known = known;
        Ok(out)
    }

    /// One source in one scope. On failure the previous accounts stand (global and
    /// configured-provider scopes). `harness`, when given, names every login found.
    async fn discover(
        &self,
        source: Arc<dyn UsageSource>,
        scope: UsageScope,
        previous: Option<Reports>,
        harness: Option<String>,
    ) -> Reports {
        let meta = source.meta();

        let res = source.discover(&scope).await.and_then(|accounts| {
            if let Some(bad) = accounts.iter().find(|a| !valid_key(&a.key)) {
                anyhow::bail!("account key {:?} is not [A-Za-z0-9._-]{{1,128}}", bad.key);
            }
            Ok(accounts)
        });
        match res {
            Ok(accounts) => {
                let mut reports = Reports::new();
                for UsageAccount {
                    key,
                    label,
                    harness: account_harness,
                    provider,
                    input,
                } in accounts
                {
                    let login = Login {
                        scope: scope.clone(),
                        input,
                        harness: harness
                            .clone()
                            .or(account_harness)
                            .unwrap_or_else(|| meta.label.clone()),
                        provider,
                    };
                    let id = format!("{}:{key}", meta.id);
                    let known = Known {
                        source: source.clone(),
                        meta: meta.clone(),
                        label,
                        logins: vec![login],
                        provider_instances: Vec::new(),
                    };
                    merge_into(&mut reports, &vec![(id, known)]);
                }
                reports
            }
            Err(e) => {
                tracing::warn!(source = %meta.id, "usage discovery failed: {e:#}");
                previous.unwrap_or_default()
            }
        }
    }

    async fn fetch_all(
        self: &Arc<Self>,
        reports: Reports,
        force: bool,
        hints: Option<&ProviderSnapshot<'_>>,
        sink: Option<&mpsc::UnboundedSender<ReportEntry>>,
    ) -> Vec<ReportEntry> {
        futures::future::join_all(reports.into_iter().map(|(id, known)| async move {
            let default_enabled = match hints {
                Some(h) => h.default_enabled(&known).await,
                None => None,
            };
            let mut entry = self.fetch_id(id, &known, force).await;
            // Polls belong to the ordered login inputs. Names belong to this discovery,
            // including when another request started the fetch before a rename.
            entry.source_label = known.meta.label;
            entry.icon = known.meta.icon;
            entry.account.label = known.label;
            for (error, login) in entry.login_errors.iter_mut().zip(known.logins) {
                error.harness = login.harness;
            }
            entry.default_enabled = default_enabled;
            let entry = lock(&self.state).attribute(entry);
            self.emit(&entry);
            if let Some(tx) = sink {
                let _ = tx.send(entry.clone());
            }
            entry
        }))
        .await
    }

    async fn fetch_id(self: &Arc<Self>, id: String, known: &Known, force: bool) -> ReportEntry {
        let key = identity(&id, known);
        let pending = {
            let mut st = lock(&self.state);
            if !force {
                self.promote_if_grace_elapsed(&mut st, &key);
                if let Some(c) = st.cache.get(&key)
                    && c.fresh()
                {
                    return c.entry.clone();
                }
            }
            match st.pending.get(&key) {
                Some((_, p)) => p.clone(),
                None if !force && known.meta.refresh == Refresh::Manual => {
                    let mut entry = base_entry(&id, known, iso_now());
                    entry.report = UsageReport::NotFetched;
                    st.cache.insert(
                        key,
                        Cached {
                            stale_at: None,
                            entry: entry.clone(),
                        },
                    );
                    return entry;
                }
                None => {
                    let token = self.next_pending.fetch_add(1, Ordering::Relaxed);
                    let fallback = base_entry(&id, known, iso_now());
                    let me = self.clone();
                    let k = key.clone();
                    let known = known.clone();
                    let task = tokio::spawn(async move { me.run_fetch(id, known, k, token).await });
                    let p = async move {
                        task.await.unwrap_or_else(|e| ReportEntry {
                            report: UsageReport::Error {
                                error: format!("usage fetch failed: {e}"),
                                retry_at: None,
                            },
                            ..fallback
                        })
                    }
                    .boxed()
                    .shared();
                    st.pending.insert(key, (token, p.clone()));
                    p
                }
            }
        };
        pending.await
    }

    fn ttl(&self, meta: &UsageSourceMeta) -> Duration {
        meta.cache_ttl_ms
            .filter(|ms| *ms > 0)
            .map_or(self.timing.ttl, Duration::from_millis)
    }

    /// When a cached entry goes stale: the source's TTL, or for an error a backoff from 30 s
    /// doubling per consecutive error, and not before its `retry_at`. With several failed logins,
    /// the first one that may succeed decides. A deferred report is looked at again at its
    /// `retry_at` or when its grace runs out, whichever is first. A manual source's entry never
    /// goes stale.
    fn stale_at(
        &self,
        st: &State,
        key: &str,
        entry: &ReportEntry,
        ttl: Duration,
    ) -> Option<Instant> {
        if entry.refresh == Refresh::Manual {
            return None;
        }
        let now = Instant::now();
        if let (UsageReport::Available(_), Some(deferred)) =
            (&entry.report, &entry.refresh_deferred)
        {
            let retry = instant_at(&deferred.retry_at);
            let grace_end = st
                .backoff
                .get(key)
                .map(|b| b.started + self.timing.transient_grace);
            return Some(match (retry, grace_end) {
                (Some(retry), Some(end)) => retry.min(end),
                (Some(at), None) | (None, Some(at)) => at,
                (None, None) => now + ttl,
            });
        }
        if !matches!(entry.report, UsageReport::Error { .. }) {
            return Some(now + ttl);
        }
        let failures = st.failures.get(key).copied().unwrap_or(1).max(1);
        let backoff = self
            .timing
            .error_retry
            .saturating_mul(2u32.saturating_pow((failures - 1).min(16)))
            .min(ttl);
        let reports: Vec<&UsageReport> = if entry.login_errors.is_empty() {
            vec![&entry.report]
        } else {
            entry.login_errors.iter().map(|l| &l.report).collect()
        };
        reports
            .into_iter()
            .map(|report| match report {
                UsageReport::Error {
                    retry_at: Some(retry_at),
                    ..
                } => match instant_at(retry_at) {
                    Some(retry) => retry.max(now + backoff),
                    None => now + backoff,
                },
                UsageReport::Error { .. } => now + backoff,
                _ => now + ttl,
            })
            .min()
    }

    async fn run_fetch(
        self: Arc<Self>,
        id: String,
        known: Known,
        key: String,
        token: u64,
    ) -> ReportEntry {
        let mut entry = base_entry(&id, &known, iso_now());
        let (report, login_errors) = self.fetch_with_fallback(&known).await;
        let scheduled = match known.meta.refresh {
            Refresh::Automatic => scheduled_backoff(&report, &login_errors),
            Refresh::Manual => None,
        };
        let mut st = lock(&self.state);
        let prior = st.successful.get(&key).cloned();
        let started = st
            .backoff
            .get(&key)
            .map_or_else(Instant::now, |b| b.started);
        let failed = matches!(report, UsageReport::Error { .. });
        match (&scheduled, prior) {
            // A vendor backoff with an earlier reading, within the grace: keep showing the reading.
            (Some((reason, retry_at)), Some(prior))
                if started.elapsed() < self.timing.transient_grace =>
            {
                entry.successful_at = Some(prior.fetched_at);
                entry.report = prior.report;
                entry.refresh_deferred = Some(RefreshDeferred {
                    reason: reason.clone(),
                    retry_at: retry_at.clone(),
                });
            }
            (_, prior) => {
                entry.report = report.clone();
                entry.login_errors = login_errors.clone();
                if matches!(entry.report, UsageReport::Available(_)) {
                    let now = iso_now();
                    entry.successful_at = Some(now.clone());
                    st.successful.insert(
                        key.clone(),
                        LastSuccessful {
                            fetched_at: now,
                            report: entry.report.clone(),
                        },
                    );
                } else {
                    entry.last_successful = prior;
                }
            }
        }
        match scheduled.and_then(|(_, retry_at)| instant_at(&retry_at)) {
            Some(retry) => {
                st.backoff.insert(
                    key.clone(),
                    Backoff {
                        started,
                        retry,
                        report,
                        login_errors,
                    },
                );
            }
            None => {
                st.backoff.remove(&key);
            }
        }
        if failed && entry.refresh != Refresh::Manual {
            *st.failures.entry(key.clone()).or_default() += 1;
        } else {
            st.failures.remove(&key);
        }
        self.write_cache(&mut st, key.clone(), &entry, self.ttl(&known.meta));
        if st.pending.get(&key).is_some_and(|(t, _)| *t == token) {
            st.pending.remove(&key);
        }
        self.sync_grace_timer(&mut st, &key, &entry);
        entry
    }

    /// Cache the entry until it goes stale; drop other entries that went stale, except those a
    /// backoff still needs.
    fn write_cache(&self, st: &mut State, key: String, entry: &ReportEntry, ttl: Duration) {
        let stale_at = self.stale_at(st, &key, entry, ttl);
        let backoff = &st.backoff;
        st.cache.retain(|k, c| c.fresh() || backoff.contains_key(k));
        st.cache.insert(
            key,
            Cached {
                stale_at,
                entry: entry.clone(),
            },
        );
    }

    /// Once a deferred report's grace runs out, show the backoff's error in its place, with no
    /// fetch: the vendor still asks to wait until `retry_at`.
    fn promote_if_grace_elapsed(&self, st: &mut State, key: &str) -> Option<ReportEntry> {
        if st.pending.contains_key(key) {
            return None;
        }
        let backoff = st.backoff.get(key)?;
        if Instant::now() < backoff.started + self.timing.transient_grace {
            return None;
        }
        let cached = st.cache.get(key)?;
        if cached.entry.refresh_deferred.is_none()
            || !matches!(cached.entry.report, UsageReport::Available(_))
        {
            return None;
        }
        let mut entry = cached.entry.clone();
        entry.refresh_deferred = None;
        entry.successful_at = None;
        entry.fetched_at = iso_now();
        entry.report = backoff.report.clone();
        entry.login_errors = backoff.login_errors.clone();
        entry.last_successful = st.successful.get(key).cloned();
        let stale_at = Some(backoff.retry);
        if let Some(timer) = st.grace_timers.remove(key) {
            timer.abort();
        }
        st.cache.insert(
            key.into(),
            Cached {
                stale_at,
                entry: entry.clone(),
            },
        );
        Some(entry)
    }

    /// While a report is deferred, a timer promotes it when the grace runs out and streams the
    /// error, so clients that do not poll see it too.
    fn sync_grace_timer(self: &Arc<Self>, st: &mut State, key: &str, entry: &ReportEntry) {
        if let Some(timer) = st.grace_timers.remove(key) {
            timer.abort();
        }
        if entry.refresh_deferred.is_none() {
            return;
        }
        let Some(backoff) = st.backoff.get(key) else {
            return;
        };
        let at = backoff.started + self.timing.transient_grace;
        let engine = Arc::downgrade(self);
        let k = key.to_string();
        let task = tokio::spawn(async move {
            tokio::time::sleep_until(at).await;
            let Some(engine) = engine.upgrade() else {
                return;
            };
            let promoted = {
                let mut st = lock(&engine.state);
                st.grace_timers.remove(&k);
                let promoted = engine.promote_if_grace_elapsed(&mut st, &k);
                // Another login set of the same account that is healthy speaks for it.
                promoted
                    .filter(|entry| !healthy_elsewhere(&st, &entry.id, &k))
                    .map(|entry| st.attribute(entry))
            };
            if let Some(entry) = promoted {
                engine.emit(&entry);
            }
        });
        st.grace_timers.insert(key.to_string(), task.abort_handle());
    }

    async fn fetch_with_fallback(&self, known: &Known) -> (UsageReport, Vec<LoginError>) {
        let deadline = self.timing.login_deadline;
        let mut attempts: Vec<_> = known
            .logins
            .iter()
            .map(|login| {
                let (source, scope, input) = (
                    known.source.clone(),
                    login.scope.clone(),
                    login.input.clone(),
                );
                tokio::spawn(async move {
                    tokio::time::timeout(deadline, source.fetch(&scope, &input))
                        .await
                        .unwrap_or_else(|_| UsageReport::Error {
                            error: "Usage fetch timed out".into(),
                            retry_at: None,
                        })
                })
            })
            .collect();
        let mut errors = Vec::new();
        for (i, login) in known.logins.iter().enumerate() {
            let report = match (&mut attempts[i]).await {
                Ok(r) => r,
                Err(e) => UsageReport::Error {
                    error: format!("usage fetch failed: {e}"),
                    retry_at: None,
                },
            };
            if matches!(report, UsageReport::Available(_)) {
                for a in &attempts[i + 1..] {
                    a.abort();
                }
                return (report, Vec::new());
            }
            errors.push(LoginError {
                harness: login.harness.clone(),
                report,
            });
        }
        match errors.last() {
            Some(last) => (last.report.clone(), errors),
            None => (
                UsageReport::Error {
                    error: "no login to fetch".into(),
                    retry_at: None,
                },
                Vec::new(),
            ),
        }
    }

    /// Record a report that arrived some other way (an agent's own rate-limit event) for a known
    /// account, cache it like a fetch and stream it. Returns the entry, or `None` when no listing
    /// has found that account yet.
    pub fn observe(
        &self,
        source_id: &str,
        account_key: &str,
        report: UsageReport,
    ) -> Option<ReportEntry> {
        let id = format!("{source_id}:{account_key}");
        let mut st = lock(&self.state);
        let known = st.known.get(&id)?.clone();
        let key = identity(&id, &known);
        let now = iso_now();
        if let UsageReport::Available(update) = &report {
            let keys: Vec<_> = st
                .cache
                .iter()
                .filter(|(_, c)| c.entry.id == id)
                .map(|(k, _)| k.clone())
                .collect();
            let mut result = None;
            for k in keys {
                self.promote_if_grace_elapsed(&mut st, &k);
                let Some(mut last) = st.successful.get(&k).cloned() else {
                    continue;
                };
                let UsageReport::Available(prior) = &mut last.report else {
                    continue;
                };
                merge_observation(prior, update);
                last.fetched_at = now.clone();
                let cached = st.cache.get_mut(&k)?;
                let entry = &mut cached.entry;
                entry.fetched_at = now.clone();
                if matches!(entry.report, UsageReport::Available(_)) {
                    entry.report = last.report.clone();
                    entry.successful_at = Some(now.clone());
                } else {
                    entry.last_successful = Some(last.clone());
                }
                let entry = entry.clone();
                let entry = st.attribute(entry);
                st.successful.insert(k.clone(), last);
                if !matches!(entry.report, UsageReport::Error { .. })
                    || !healthy_elsewhere(&st, &id, &k)
                {
                    self.emit(&entry);
                }
                if k == key {
                    result = Some(entry);
                }
            }
            if result.is_some() || st.backoff.contains_key(&key) {
                return result;
            }
        }
        let mut entry = base_entry(&id, &known, now.clone());
        entry.report = report;
        st.backoff.remove(&key);
        if let Some(timer) = st.grace_timers.remove(&key) {
            timer.abort();
        }
        if matches!(entry.report, UsageReport::Error { .. }) && entry.refresh != Refresh::Manual {
            *st.failures.entry(key.clone()).or_default() += 1;
        } else {
            st.failures.remove(&key);
        }
        if matches!(entry.report, UsageReport::Available(_)) {
            entry.successful_at = Some(now.clone());
            st.successful.insert(
                key.clone(),
                LastSuccessful {
                    fetched_at: now,
                    report: entry.report.clone(),
                },
            );
        } else {
            entry.last_successful = st.successful.get(&key).cloned();
        }
        self.write_cache(&mut st, key, &entry, self.ttl(&known.meta));
        let entry = st.attribute(entry);
        drop(st);
        self.emit(&entry);
        Some(entry)
    }
}

fn merge_observation(
    prior: &mut paseo_plugin::usage::AvailableReport,
    update: &paseo_plugin::usage::AvailableReport,
) {
    use paseo_plugin::usage::Tone;
    for window in &mut prior.windows {
        let Some(next) = update.windows.iter().find(|w| w.id == window.id) else {
            continue;
        };
        let Some(used) = next.used_pct else { continue };
        window.used_pct = Some(used);
        window.remaining_pct = Some(next.remaining_pct.unwrap_or((100.0 - used).max(0.0)));
        if next.resets_at.is_some() {
            window.resets_at.clone_from(&next.resets_at);
        }
        window.tone = next.tone.or(Some(if used > 90.0 {
            Tone::Danger
        } else if used >= 70.0 {
            Tone::Warning
        } else {
            Tone::Ok
        }));
        window.runs_out_at = None;
        window.shortfall_pct = None;
    }
    for balance in &update.balances {
        if let Some(existing) = prior.balances.iter_mut().find(|b| b.id == balance.id) {
            existing.clone_from(balance);
        } else {
            prior.balances.push(balance.clone());
        }
    }
    if update.plan_label.is_some() {
        prior.plan_label.clone_from(&update.plan_label);
    }
    prior.observed_at = None;
}

/// The earliest `retry_at` when every login failed with one still ahead (a vendor backoff), with
/// its error. Mixed failures, such as one rate-limited login and one server error, are not a
/// backoff.
fn scheduled_backoff(
    report: &UsageReport,
    login_errors: &[LoginError],
) -> Option<(String, String)> {
    if !matches!(report, UsageReport::Error { .. }) {
        return None;
    }
    let reports: Vec<&UsageReport> = if login_errors.is_empty() {
        vec![report]
    } else {
        login_errors.iter().map(|l| &l.report).collect()
    };
    let now = paseo_core::ids::now_ms();
    let mut earliest: Option<(i64, &String, &String)> = None;
    for report in reports {
        let UsageReport::Error {
            error,
            retry_at: Some(retry_at),
        } = report
        else {
            return None;
        };
        let at = ms_from_iso(retry_at).filter(|at| *at > now)?;
        if earliest.is_none_or(|(e, _, _)| at < e) {
            earliest = Some((at, error, retry_at));
        }
    }
    earliest.map(|(_, error, retry_at)| (error.clone(), retry_at.clone()))
}

/// Whether another cached login set of the same report is available and not deferred.
fn healthy_elsewhere(st: &State, id: &str, except: &str) -> bool {
    st.cache.iter().any(|(k, c)| {
        k != except
            && c.entry.id == id
            && matches!(c.entry.report, UsageReport::Available(_))
            && c.entry.refresh_deferred.is_none()
    })
}

/// The engine's instant for an ISO time: now plus how far ahead it is on the wall clock.
fn instant_at(iso: &str) -> Option<Instant> {
    let ahead = ms_from_iso(iso)? - paseo_core::ids::now_ms();
    let now = Instant::now();
    Some(match u64::try_from(ahead) {
        Ok(ms) => now + Duration::from_millis(ms),
        Err(_) => now,
    })
}

/// Unix milliseconds from `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`.
pub fn ms_from_iso(iso: &str) -> Option<i64> {
    iso.parse::<jiff::Timestamp>()
        .ok()
        .map(|at| at.as_millisecond())
}

fn base_entry(id: &str, known: &Known, fetched_at: String) -> ReportEntry {
    ReportEntry {
        id: id.into(),
        source_id: known.meta.id.clone(),
        source_label: known.meta.label.clone(),
        icon: known.meta.icon.clone(),
        account: AccountLabel {
            label: known.label.clone(),
        },
        fetched_at,
        successful_at: None,
        default_enabled: None,
        provider_instances: Vec::new(),
        refresh: known.meta.refresh,
        report: UsageReport::Error {
            error: "not fetched".into(),
            retry_at: None,
        },
        last_successful: None,
        refresh_deferred: None,
        login_errors: Vec::new(),
    }
}

/// Cache identity: the report id and its ordered login inputs. A manual result belongs to the
/// report: agents that join or leave the account change its logins without making it stale.
fn identity(id: &str, known: &Known) -> String {
    if known.meta.refresh == Refresh::Manual {
        return id.into();
    }
    let inputs: Vec<String> = known.logins.iter().map(|l| canonical(&l.input)).collect();
    format!("{id}\n{}", inputs.join("\n"))
}

/// JSON with object keys sorted, whatever map order serde_json keeps.
fn canonical(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let s: BTreeMap<&String, Value> = m.iter().map(|(k, v)| (k, sorted(v))).collect();
                json!(s)
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(v).to_string()
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// An agent's provider and model, through the agent interface.
async fn agent_session(ctx: &Ctx, agent_id: &str) -> ApiResult<(String, Option<String>)> {
    use paseo_core::agent_api::AgentApi;
    let a = ctx.agent_get(&Caller::Internal, agent_id).await?;
    Ok((a.provider, a.model))
}

impl ProviderSnapshot<'_> {
    async fn default_enabled(&self, known: &Known) -> Option<bool> {
        let mut hinted: Vec<&String> = known
            .logins
            .iter()
            .filter_map(|l| l.provider.as_ref())
            .collect();
        if hinted.is_empty() {
            hinted = known.meta.providers.iter().collect();
        }
        if hinted.is_empty() {
            return None;
        }
        let available = self.listed().await?;
        // A provider the daemon does not know is not a reason to hide the report.
        let active = hinted.iter().any(|hint| {
            let mut known = available
                .values()
                .filter(|p| p.base() == hint.as_str())
                .peekable();
            known.peek().is_none() || known.any(|p| p.available)
        });
        (!active).then_some(false)
    }
}

fn iso_now() -> String {
    iso_from_ms(paseo_core::ids::now_ms())
}

/// `2026-12-03T10:15:30.123Z` from unix milliseconds.
pub fn iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trips() {
        for ms in [0, 951_782_400_123, 1_796_292_930_000, -1] {
            assert_eq!(ms_from_iso(&iso_from_ms(ms)), Some(ms));
        }
        assert_eq!(ms_from_iso("2026-12-03T10:15:30Z"), Some(1_796_292_930_000));
        assert_eq!(
            ms_from_iso("2026-12-03T11:15:30.5+01:00"),
            Some(1_796_292_930_500)
        );
        assert_eq!(ms_from_iso("2026-12-03"), None);
        assert_eq!(ms_from_iso("2026-12-03T10:15:30"), None);
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso_from_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_from_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(iso_from_ms(1_796_292_930_000), "2026-12-03T10:15:30.000Z");
    }

    #[test]
    fn canonical_sorts_keys() {
        assert_eq!(
            canonical(&json!({"b": 1, "a": {"d": 2, "c": [ {"y":1,"x":2} ]}})),
            r#"{"a":{"c":[{"x":2,"y":1}],"d":2},"b":1}"#
        );
        assert!(valid_key("a.B_c-1"));
        assert!(!valid_key("a b"));
        assert!(!valid_key(""));
    }
}

/// The compact view of one report that profile listings carry (TypeScript's
/// `projectCompactUsageReport`): the available reading, or the last successful one, with the
/// window and balance fields clients do not show left out.
pub fn compact_report(entry: &ReportEntry) -> Value {
    let available = match &entry.report {
        UsageReport::Available(a) => Some(a),
        _ => entry
            .last_successful
            .as_ref()
            .and_then(|l| match &l.report {
                UsageReport::Available(a) => Some(a),
                _ => None,
            }),
    };
    let mut out = serde_json::Map::new();
    out.insert("sourceId".into(), json!(entry.source_id));
    out.insert("sourceLabel".into(), json!(entry.source_label));
    if let Some(label) = &entry.account.label {
        out.insert("account".into(), json!(label));
    }
    let status = match &entry.report {
        UsageReport::Available(_) => "available",
        UsageReport::Unavailable { .. } => "unavailable",
        UsageReport::Error { .. } => "error",
        UsageReport::NotFetched => "not_fetched",
    };
    out.insert("status".into(), json!(status));
    if let UsageReport::Error { error, retry_at } = &entry.report {
        out.insert("error".into(), json!(error));
        if let Some(at) = retry_at {
            out.insert("retryAt".into(), json!(at));
        }
    }
    if let UsageReport::Unavailable { problem } = &entry.report {
        out.insert("problem".into(), json!(problem));
    }
    out.insert("fetchedAt".into(), json!(entry.fetched_at));
    if let Some(at) = &entry.successful_at {
        out.insert("successfulAt".into(), json!(at));
    }
    if let Some(last) = &entry.last_successful {
        out.insert("lastSuccessfulAt".into(), json!(last.fetched_at));
    }
    if let Some(a) = available {
        if let Some(plan) = &a.plan_label {
            out.insert("planLabel".into(), json!(plan));
        }
        if let Some(at) = &a.observed_at {
            out.insert("observedAt".into(), json!(at));
        }
        if !a.windows.is_empty() {
            out.insert("windows".into(), compact_windows(&a.windows));
        }
        if !a.balances.is_empty() {
            out.insert(
                "balances".into(),
                without_keys(json!(a.balances), &["short_label", "tone"]),
            );
        }
        if !a.details.is_empty() {
            out.insert("details".into(), without_keys(json!(a.details), &["tone"]));
        }
    }
    Value::Object(out)
}

/// Report fields serialize in snake_case, so the keys dropped here are snake_case too.
fn compact_windows(windows: &[UsageWindow]) -> Value {
    without_keys(
        json!(windows),
        &["short_label", "summary", "duration_seconds", "tone"],
    )
}

fn without_keys(mut value: Value, keys: &[&str]) -> Value {
    for item in value.as_array_mut().into_iter().flatten() {
        if let Some(object) = item.as_object_mut() {
            for key in keys {
                object.remove(*key);
            }
        }
    }
    value
}

/// The engine as the profile usage resolver the agents service reads.
pub struct EngineProfileUsage(pub Arc<UsageEngine>, pub Ctx);

#[async_trait::async_trait]
impl ProfileUsage for EngineProfileUsage {
    async fn profile_usage(&self, targets: &[ProfileTarget]) -> Vec<Vec<ProfileUsageReport>> {
        self.0
            .reports_for_targets(&self.1, targets)
            .await
            .iter()
            .map(|reports| {
                reports
                    .iter()
                    .map(|entry| ProfileUsageReport {
                        id: entry.id.clone(),
                        compact: compact_report(entry),
                    })
                    .collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use paseo_plugin::usage::{AvailableReport, BalanceUnit, Tone, UsageBalance};

    #[test]
    fn compact_report_keeps_the_fields_clients_show() {
        let entry = ReportEntry {
            id: "claude-usage:work".into(),
            source_id: "claude-usage".into(),
            source_label: "Claude".into(),
            icon: None,
            account: AccountLabel {
                label: Some("work".into()),
            },
            fetched_at: "2026-12-06T00:00:00.000Z".into(),
            successful_at: Some("2026-12-06T00:00:01.000Z".into()),
            default_enabled: None,
            provider_instances: vec![],
            refresh: Refresh::Automatic,
            report: UsageReport::Error {
                error: "rate limited".into(),
                retry_at: None,
            },
            last_successful: None,
            refresh_deferred: None,
            login_errors: vec![],
        };
        let c = compact_report(&entry);
        assert_eq!(c["status"], "error");
        assert_eq!(c["error"], "rate limited");
        assert_eq!(c["account"], "work");
        assert_eq!(c["successfulAt"], "2026-12-06T00:00:01.000Z");
        assert!(c.get("windows").is_none(), "no reading, no windows");
    }

    #[test]
    fn compact_report_drops_short_labels_and_tones() {
        let entry = ReportEntry {
            id: "codex-usage:work".into(),
            source_id: "codex-usage".into(),
            source_label: "Codex".into(),
            icon: None,
            account: AccountLabel { label: None },
            fetched_at: "2026-12-06T00:00:00.000Z".into(),
            successful_at: Some("2026-12-06T00:00:00.000Z".into()),
            default_enabled: None,
            provider_instances: vec![],
            refresh: Refresh::Automatic,
            report: UsageReport::Available(AvailableReport {
                windows: vec![UsageWindow {
                    id: "weekly".into(),
                    label: "Weekly".into(),
                    short_label: Some("wk".into()),
                    summary: true,
                    used_pct: Some(11.0),
                    duration_seconds: Some(604_800),
                    tone: Some(Tone::Ok),
                    ..UsageWindow::default()
                }],
                balances: vec![UsageBalance {
                    id: "credits".into(),
                    label: "Credits".into(),
                    short_label: Some("cr".into()),
                    used: None,
                    remaining: Some(420.0),
                    limit: None,
                    unit: BalanceUnit::Credits,
                    resets_at: None,
                    tone: Some(Tone::Ok),
                }],
                ..AvailableReport::default()
            }),
            last_successful: None,
            refresh_deferred: None,
            login_errors: vec![],
        };
        let c = compact_report(&entry);
        assert_eq!(
            c["windows"],
            json!([{ "id": "weekly", "label": "Weekly", "used_pct": 11.0 }])
        );
        assert_eq!(
            c["balances"],
            json!([{ "id": "credits", "label": "Credits", "remaining": 420.0, "unit": "credits" }])
        );
    }
}
