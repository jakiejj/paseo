//! The usage engine: discovers accounts across scopes, fetches reports, caches them and streams
//! each one on the `usage.report` topic. A port of
//! `packages/server/src/server/plugins/usage-sources/index.ts`.
//!
//! - A report is one account of one source: id `<source id>:<account key>`. An account found in
//!   several scopes is one report whose logins keep discovery order (global first).
//! - Fetches are cached for 5 minutes per (report id, login inputs). An error report is retried
//!   after 30 s, doubling per consecutive error up to the TTL. `force` skips the cache but joins a
//!   fetch already running.
//! - All logins of a report are fetched at once with a 20 s deadline each; the first available
//!   report in login order wins. When every login fails, `login_errors` lists them all.
//! - A report that is not available carries `last_successful`, the last available one.
//! - A [`Refresh::Manual`] source is fetched only with `force`. Until then its report is
//!   `not_fetched`; after that the last result stands, with no TTL or error retry, and its cache
//!   belongs to the report id, not the login inputs.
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
    ConfiguredProviders, ProviderEnvironment, ProviderEnvironments, select_provider_usage_env,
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
    pub ttl: Duration,
    pub error_retry: Duration,
    pub login_deadline: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(300),
            error_retry: Duration::from_secs(30),
            login_deadline: Duration::from_secs(20),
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
}

/// Reports in discovery order.
type Reports = Vec<(String, Known)>;

fn merge_into(into: &mut Reports, reports: &Reports) {
    for (id, r) in reports {
        match into.iter_mut().find(|(i, _)| i == id) {
            Some((_, known)) => {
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

struct Cached {
    at: Instant,
    entry: ReportEntry,
    /// Kept past the TTL: only a forced fetch replaces it.
    manual: bool,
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
    Configured { key: String, harness: String },
    Agent(String),
}

type Pending = Shared<BoxFuture<'static, ReportEntry>>;

#[derive(Default)]
struct State {
    cache: HashMap<String, Cached>,
    failures: HashMap<String, u32>,
    successful: HashMap<String, LastSuccessful>,
    pending: HashMap<String, (u64, Pending)>,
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
        let mut cached: Vec<ReportEntry> = st.cache.values().map(|c| c.entry.clone()).collect();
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
            },
            ..self.global_scope()
        }
    }

    /// The configured-provider scopes `meta`'s source discovers, as `(state key, harness, scope)`.
    /// A scope goes only to a source that owns the provider or lists it in `providers`, and its
    /// `env` holds only the base locator keys and the source's `locator_env_keys`. The owner also
    /// gets the provider's launch with its whole environment (TypeScript's `resolveHostScopes`).
    fn configured_scopes(
        &self,
        meta: &UsageSourceMeta,
        provider_envs: &[ProviderEnvironment],
    ) -> Vec<(String, String, UsageScope)> {
        let mut out: Vec<(String, String, UsageScope)> = Vec::new();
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
                },
            };
            let key = format!(
                "{}\n{}",
                meta.id,
                canonical(&serde_json::to_value(&scope).unwrap_or(Value::Null))
            );
            if !out.iter().any(|(k, _, _)| *k == key) {
                out.push((key, pe.label.clone(), scope));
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
            let scope = self.session_scope(&provider, model.clone());
            let found = futures::future::join_all(
                sources
                    .iter()
                    .map(|s| self.discover(s.clone(), scope.clone(), None, None)),
            )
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
            let hints = ProviderHints::new(ctx);
            return Ok(self.fetch_all(all, opts.force, Some(&hints), sink).await);
        }
        self.list_all(ctx, opts.force, sink).await
    }

    /// The reports of each profile target's session scope, in target order. Nothing is remembered:
    /// a profile is not an agent, so its logins stay out of `known` and the agent scopes.
    pub async fn reports_for_targets(
        self: &Arc<Self>,
        targets: &[ProfileTarget],
    ) -> Vec<Vec<ReportEntry>> {
        let sources = self.sources.usage_sources().await;
        let mut out = Vec::with_capacity(targets.len());
        for target in targets {
            let scope = self.session_scope(&target.provider, target.model.clone());
            let found = futures::future::join_all(
                sources
                    .iter()
                    .map(|s| self.discover(s.clone(), scope.clone(), None, None)),
            )
            .await;
            let all: Reports = found.into_iter().flatten().collect();
            out.push(self.fetch_all(all, false, None, None).await);
        }
        out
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
        let mut scopes: Vec<(Option<String>, UsageScope)> = vec![(None, self.global_scope())];
        {
            let mut st = lock(&self.state);
            for (agent, session) in agents.iter().zip(sessions) {
                match session {
                    Ok((provider, model)) => {
                        scopes.push((
                            Some(agent.clone()),
                            self.session_scope(&provider, model.clone()),
                        ));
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
        let provider_envs = self.providers.provider_environments(ctx, &self.env).await;
        let hints = ProviderHints::new(ctx);
        let mut active_configured = HashSet::new();
        let per_source =
            sources.iter().map(|source| {
                // Global first, then the configured providers this source handles, then agents.
                let meta = source.meta();
                let mut slots: Vec<(Slot, UsageScope)> = vec![(Slot::Global, self.global_scope())];
                for (key, harness, scope) in self.configured_scopes(&meta, &provider_envs) {
                    active_configured.insert(key.clone());
                    slots.push((Slot::Configured { key, harness }, scope));
                }
                slots.extend(scopes[1..].iter().filter_map(|(agent, scope)| {
                    Some((Slot::Agent(agent.clone()?), scope.clone()))
                }));
                let hints = &hints;
                async move {
                    let id = meta.id;
                    let found = {
                        let st = lock(&self.state);
                        slots
                            .iter()
                            .map(|(slot, scope)| {
                                let (previous, harness) = match slot {
                                    Slot::Global => (st.global.get(&id).cloned(), None),
                                    Slot::Configured { key, harness } => {
                                        (st.configured.get(key).cloned(), Some(harness.clone()))
                                    }
                                    Slot::Agent(_) => (None, None),
                                };
                                self.discover(source.clone(), scope.clone(), previous, harness)
                            })
                            .collect::<Vec<_>>()
                    };
                    let found = futures::future::join_all(found).await;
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
        let active: HashSet<String> = known.iter().map(|(id, k)| identity(id, k)).collect();
        st.successful.retain(|k, _| active.contains(k));
        st.failures.retain(|k, _| active.contains(k));
        st.cache.retain(|k, _| active.contains(k));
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
        hints: Option<&ProviderHints<'_>>,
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
            if !force
                && let Some(c) = st.cache.get(&key)
                && c.at.elapsed() < self.fresh_for(&st, &key, &c.entry)
            {
                return c.entry.clone();
            }
            match st.pending.get(&key) {
                Some((_, p)) => p.clone(),
                None if !force && known.meta.refresh == Refresh::Manual => {
                    let mut entry = base_entry(&id, known, iso_now());
                    entry.report = UsageReport::NotFetched;
                    st.cache.insert(
                        key,
                        Cached {
                            at: Instant::now(),
                            entry: entry.clone(),
                            manual: true,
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

    fn fresh_for(&self, st: &State, key: &str, entry: &ReportEntry) -> Duration {
        if entry.refresh == Refresh::Manual {
            return Duration::MAX;
        }
        if !matches!(entry.report, UsageReport::Error { .. }) {
            return self.timing.ttl;
        }
        let failures = st.failures.get(key).copied().unwrap_or(1).max(1);
        let backoff = self
            .timing
            .error_retry
            .saturating_mul(2u32.saturating_pow((failures - 1).min(16)));
        backoff.min(self.timing.ttl)
    }

    async fn run_fetch(&self, id: String, known: Known, key: String, token: u64) -> ReportEntry {
        let mut entry = base_entry(&id, &known, iso_now());
        let (report, login_errors) = self.fetch_with_fallback(&known).await;
        entry.report = report;
        entry.login_errors = login_errors;
        let mut st = lock(&self.state);
        self.store(&mut st, key.clone(), &mut entry);
        if st.pending.get(&key).is_some_and(|(t, _)| *t == token) {
            st.pending.remove(&key);
        }
        entry
    }

    /// Stamp `successful_at`/`last_successful`, count errors and cache the entry.
    fn store(&self, st: &mut State, key: String, entry: &mut ReportEntry) {
        let now = iso_now();
        match &entry.report {
            UsageReport::Available(_) => {
                entry.successful_at = Some(now.clone());
                st.successful.insert(
                    key.clone(),
                    LastSuccessful {
                        fetched_at: now,
                        report: entry.report.clone(),
                    },
                );
            }
            _ => entry.last_successful = st.successful.get(&key).cloned(),
        }
        let manual = entry.refresh == Refresh::Manual;
        if matches!(entry.report, UsageReport::Error { .. }) && !manual {
            *st.failures.entry(key.clone()).or_default() += 1;
        } else {
            st.failures.remove(&key);
        }
        let ttl = self.timing.ttl;
        st.cache.retain(|_, c| c.manual || c.at.elapsed() < ttl);
        st.cache.insert(
            key,
            Cached {
                at: Instant::now(),
                entry: entry.clone(),
                manual,
            },
        );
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
        let mut entry = base_entry(&id, &known, iso_now());
        entry.report = report;
        self.store(&mut st, key, &mut entry);
        drop(st);
        self.emit(&entry);
        Some(entry)
    }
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
        refresh: known.meta.refresh,
        report: UsageReport::Error {
            error: "not fetched".into(),
        },
        last_successful: None,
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

#[derive(Deserialize)]
struct ProviderAvailability {
    id: String,
    #[serde(default)]
    available: bool,
}

/// Which providers are installed, asked once per listing. `None` when unknown (no agents crate,
/// or the call failed): then every report stays enabled.
struct ProviderHints<'a> {
    ctx: &'a Ctx,
    cell: tokio::sync::OnceCell<Option<HashMap<String, bool>>>,
}

impl<'a> ProviderHints<'a> {
    fn new(ctx: &'a Ctx) -> Self {
        Self {
            ctx,
            cell: tokio::sync::OnceCell::new(),
        }
    }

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
        let available = self
            .cell
            .get_or_init(|| async {
                let list: ApiResult<Vec<ProviderAvailability>> = self
                    .ctx
                    .call_internal("provider.list", json!({ "probe": false }))
                    .await;
                match list {
                    Ok(l) => Some(l.into_iter().map(|p| (p.id, p.available)).collect()),
                    Err(e) => {
                        tracing::debug!("usage provider hint unavailable: {}", e.message);
                        None
                    }
                }
            })
            .await
            .as_ref()?;
        // A provider the daemon does not know is not a reason to hide the report.
        let active = hinted
            .iter()
            .any(|p| available.get(p.as_str()).copied().unwrap_or(true));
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
    if let UsageReport::Error { error } = &entry.report {
        out.insert("error".into(), json!(error));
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
            out.insert("balances".into(), without_key(json!(a.balances), "tone"));
        }
        if !a.details.is_empty() {
            out.insert("details".into(), without_key(json!(a.details), "tone"));
        }
    }
    Value::Object(out)
}

fn compact_windows(windows: &[UsageWindow]) -> Value {
    let mut value = json!(windows);
    for window in value.as_array_mut().into_iter().flatten() {
        for key in ["shortLabel", "summary", "durationSeconds", "tone"] {
            window.as_object_mut().map(|o| o.remove(key));
        }
    }
    value
}

fn without_key(mut value: Value, key: &str) -> Value {
    for item in value.as_array_mut().into_iter().flatten() {
        item.as_object_mut().map(|o| o.remove(key));
    }
    value
}

/// The engine as the profile usage resolver the agents service reads.
pub struct EngineProfileUsage(pub Arc<UsageEngine>);

#[async_trait::async_trait]
impl ProfileUsage for EngineProfileUsage {
    async fn profile_usage(&self, targets: &[ProfileTarget]) -> Vec<Vec<ProfileUsageReport>> {
        self.0
            .reports_for_targets(targets)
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
            refresh: Refresh::Automatic,
            report: UsageReport::Error {
                error: "rate limited".into(),
            },
            last_successful: None,
            login_errors: vec![],
        };
        let c = compact_report(&entry);
        assert_eq!(c["status"], "error");
        assert_eq!(c["error"], "rate limited");
        assert_eq!(c["account"], "work");
        assert_eq!(c["successfulAt"], "2026-12-06T00:00:01.000Z");
        assert!(c.get("windows").is_none(), "no reading, no windows");
    }
}
