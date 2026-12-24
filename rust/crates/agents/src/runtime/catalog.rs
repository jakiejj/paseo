//! Runtime reads backed by provider catalogs and transcripts.

use super::*;
use crate::providers::{Fingerprint, ProviderInfo};
use crate::sessions::ProviderSession;
use crate::subagents;

/// How long after starting a probe that failed a read tries again. Longer than
/// [`PROBE_TIMEOUT`], so an adapter that hangs is not restarted back to back.
const PROBE_RETRY: Duration = Duration::from_secs(120);

type Probe<T> = Shared<BoxFuture<'static, Result<T, String>>>;

/// The last probe of a provider's host-wide catalog.
pub(super) struct HostProbe {
    probe: Probe<()>,
    /// What it reads the catalog from, taken before it started: an upgrade
    /// during the probe still counts as a change.
    fingerprint: Fingerprint,
    started: Instant,
    /// Reads wait for it: it is the first attempt at a catalog nobody has yet.
    awaited: bool,
    /// Set when a probe of a newer CLI takes its place.
    replaced: Arc<AtomicBool>,
}

#[derive(Debug, PartialEq)]
enum Due {
    No,
    Changed,
    Retry,
}

impl HostProbe {
    fn due(&self, current: &Fingerprint, now: Instant) -> Due {
        if self.fingerprint != *current {
            Due::Changed
        } else if matches!(self.probe.peek(), Some(Err(_)))
            && now.saturating_duration_since(self.started) >= PROBE_RETRY
        {
            Due::Retry
        } else {
            Due::No
        }
    }
}

/// The last probe of a provider's catalog in one folder.
pub(super) struct WorkspaceProbe {
    probe: Probe<Catalog>,
    /// The provider's CLI changed since it started.
    outdated: bool,
    /// Reads wait for it: the folder never had an answer.
    awaited: bool,
}

impl WorkspaceProbe {
    fn reusable(&self) -> bool {
        !self.outdated && !matches!(self.probe.peek(), Some(Err(_)))
    }

    fn awaits(&self) -> Option<Probe<Catalog>> {
        self.awaited.then(|| self.probe.clone())
    }
}

impl Agents {
    fn probing(&self) -> bool {
        let cfg: AgentsConfig = self.ctx.config.section("agents").unwrap_or_default();
        cfg.probe.unwrap_or(true) && !self.probe_stop.is_cancelled()
    }

    /// Learn the models and modes of every enabled, installed provider: start
    /// its adapter, open a session, read them, stop it. Once per provider per
    /// run, whatever is saved, again when its CLI changes, and later when it
    /// failed; off with `agents.probe = false`. Waits up to `wait` for the
    /// providers with no saved catalog; probes go on past it.
    pub(crate) async fn probe_catalogs(&self, wait: Duration) {
        let pending = self.start_catalog_probes().await;
        let _ = tokio::time::timeout(wait, futures::future::join_all(pending)).await;
    }

    /// Start the probes that are due; returns the ones a read waits for.
    async fn start_catalog_probes(&self) -> Vec<Probe<()>> {
        if !self.probing() {
            return vec![];
        }
        let _scan = self.catalog_scan.lock().await;
        let providers = self.providers.clone();
        let launches = providers.launches().await;
        // Reads files.
        let read = move || {
            let launches = launches.into_iter().map(|(id, launch)| {
                let plugin = providers.plugin(&id);
                let fingerprint = Fingerprint::read(&launch, plugin.as_deref());
                (id, launch, fingerprint)
            });
            launches.collect::<Vec<_>>()
        };
        let launches = match tokio::task::spawn_blocking(read).await {
            Ok(launches) => launches,
            Err(error) => {
                tracing::warn!("reading the installed providers: {error}");
                return vec![];
            }
        };
        let mut pending = vec![];
        let mut probes = paseo_core::lock(&self.probes);
        if self.probe_stop.is_cancelled() {
            return vec![];
        }
        for (id, launch, fingerprint) in launches {
            let due = probes
                .get(&id)
                .map_or(Due::Changed, |last| last.due(&fingerprint, Instant::now()));
            if due != Due::No {
                let awaited =
                    due == Due::Changed && self.providers.catalog(&id) == Catalog::default();
                let _ = self.start_catalog_probe(&mut probes, &id, launch, fingerprint, awaited);
            }
            pending.extend(
                probes
                    .get(&id)
                    .filter(|p| p.awaited)
                    .map(|p| p.probe.clone()),
            );
        }
        pending
    }

    /// Start a probe in place of the provider's last one. A running one of an
    /// older CLI goes on without effect, and the workspace catalogs of that CLI
    /// are out of date.
    fn start_catalog_probe(
        &self,
        probes: &mut HashMap<String, HostProbe>,
        id: &str,
        launch: Launch,
        fingerprint: Fingerprint,
        awaited: bool,
    ) -> Probe<()> {
        if let Some(last) = probes.get(id)
            && last.fingerprint != fingerprint
        {
            last.replaced.store(true, Ordering::SeqCst);
            for ((provider, _), probe) in paseo_core::lock(&self.workspace_probes).iter_mut() {
                probe.outdated |= provider == id;
            }
        }
        let replaced = Arc::new(AtomicBool::new(false));
        let (ctx, providers) = (self.ctx.clone(), self.providers.clone());
        let (stop, id, dropped) = (self.probe_stop.clone(), id.to_owned(), replaced.clone());
        let provider = id.clone();
        let task = self.probe_tasks.spawn(async move {
            // A provider its plugin reports unavailable (agy too old, say) is not started.
            let status = tokio::select! {
                status = providers.check(&id, &launch) => status,
                _ = stop.cancelled() => return Err("catalog probe cancelled".into()),
            };
            if let Err(error) = status {
                tracing::debug!("not probing provider {id}: {}", error.message);
                return Err(error.message);
            }
            let result = probe(ctx, providers, id.clone(), launch, stop, dropped).await;
            if let Err(error) = &result {
                tracing::warn!("probing provider {id}: {error}");
            }
            result
        });
        let probe = shared(task);
        probes.insert(
            provider,
            HostProbe {
                probe: probe.clone(),
                fingerprint,
                started: Instant::now(),
                awaited,
                replaced,
            },
        );
        probe
    }

    pub(crate) async fn refresh_catalog(&self, id: String) -> ApiResult<()> {
        let launch = self.providers.resolve_checked(&id).await?;
        let (mut probe, mut fingerprint) = {
            let _scan = self.catalog_scan.lock().await;
            let (plugin, read) = (self.providers.plugin(&id), launch.clone());
            let fingerprint =
                tokio::task::spawn_blocking(move || Fingerprint::read(&read, plugin.as_deref()))
                    .await
                    .map_err(internal)?;
            let mut probes = paseo_core::lock(&self.probes);
            if self.probe_stop.is_cancelled() {
                return Err(ApiError::unavailable("provider catalog is shutting down"));
            }
            let running = probes
                .get(&id)
                .filter(|last| last.fingerprint == fingerprint && last.probe.peek().is_none())
                .map(|last| last.probe.clone());
            let probe = running.unwrap_or_else(|| {
                let awaited = self.providers.catalog(&id) == Catalog::default();
                self.start_catalog_probe(&mut probes, &id, launch, fingerprint.clone(), awaited)
            });
            paseo_core::lock(&self.workspace_probes)
                .retain(|(provider, _), last| provider != &id || last.probe.peek().is_none());
            (probe, fingerprint)
        };
        loop {
            let result = probe.await;
            // The CLI changed meanwhile: the probe that counts is the newer one.
            let newer = paseo_core::lock(&self.probes)
                .get(&id)
                .filter(|last| last.fingerprint != fingerprint)
                .map(|last| (last.probe.clone(), last.fingerprint.clone()));
            match newer {
                Some(newer) => (probe, fingerprint) = newer,
                None => {
                    return result.map_err(|error| {
                        ApiError::unavailable(format!("refreshing {id}: {error}"))
                    });
                }
            }
        }
    }

    pub(crate) async fn provider_catalog(&self, probe: Option<Duration>) -> Vec<ProviderInfo> {
        if let Some(wait) = probe {
            self.probe_catalogs(wait).await;
        }
        self.providers.list().await
    }

    /// The catalog as an agent working in `cwd` sees it (TS `listModels({cwd})`):
    /// each provider's models from a session opened in that folder, which reads
    /// its project settings; the host-wide catalog's where no such probe has
    /// answered. `probe`: start the missing probes and wait for them that long.
    pub(crate) async fn workspace_catalog(
        &self,
        cwd: PathBuf,
        probe: Option<Duration>,
    ) -> Vec<ProviderInfo> {
        if let Some(wait) = probe {
            // First: it finds the workspace catalogs a changed CLI made out of date.
            let host = self.start_catalog_probes().await;
            let workspace = if self.probing() {
                self.start_workspace_probes(&cwd).await
            } else {
                vec![]
            };
            let pending = futures::future::join(
                futures::future::join_all(host),
                futures::future::join_all(workspace),
            );
            let _ = tokio::time::timeout(wait, pending).await;
        }
        let mut list = self.providers.list().await;
        let probes = paseo_core::lock(&self.workspace_probes);
        for info in &mut list {
            if let Some(Ok(cat)) = probes
                .get(&(info.id.clone(), cwd.clone()))
                .filter(|p| !p.outdated)
                .and_then(|p| p.probe.peek())
            {
                info.models = cat.models.clone();
            }
        }
        list
    }

    /// A probe in `cwd` for every enabled provider that can run, reusing one
    /// that answered or still runs. A failed or outdated probe is tried again.
    /// Returns the ones a read waits for.
    async fn start_workspace_probes(&self, cwd: &Path) -> Vec<Probe<Catalog>> {
        let mut pending = vec![];
        for id in self.providers.ids() {
            if !self.providers.enabled(&id) {
                continue;
            }
            let key = (id.clone(), cwd.to_path_buf());
            if let Some(p) = paseo_core::lock(&self.workspace_probes)
                .get(&key)
                .filter(|p| p.reusable())
            {
                pending.extend(p.awaits());
                continue;
            }
            let Ok(launch) = self.providers.resolve_checked(&id).await else {
                continue;
            };
            let mut probes = paseo_core::lock(&self.workspace_probes);
            if self.probe_stop.is_cancelled() {
                break;
            }
            let last = probes.get(&key);
            if let Some(p) = last.filter(|p| p.reusable()) {
                pending.extend(p.awaits());
                continue;
            }
            // A folder that had an answer shows the host catalog meanwhile.
            let awaited = last.is_none_or(|p| p.awaited && !matches!(p.probe.peek(), Some(Ok(_))));
            let (ctx, providers) = (self.ctx.clone(), self.providers.clone());
            let (stop, dir) = (self.probe_stop.clone(), cwd.to_path_buf());
            let task = self.probe_tasks.spawn(async move {
                let result = probe_workspace(ctx, providers, id.clone(), launch, stop, dir).await;
                if let Err(error) = &result {
                    tracing::warn!("probing provider {id} in a workspace: {error}");
                }
                result
            });
            let probe = WorkspaceProbe {
                probe: shared(task),
                outdated: false,
                awaited,
            };
            pending.extend(probe.awaits());
            probes.insert(key, probe);
        }
        pending
    }

    /// The host resolves the directory inside the workspace before this check.
    pub(crate) async fn verify_session(
        &self,
        cwd: &Path,
        provider: &str,
        session_id: &str,
    ) -> ApiResult<()> {
        if let Some((transcripts, dir)) = self.providers.transcripts(provider) {
            let (id, look) = (session_id.to_owned(), cwd.to_path_buf());
            let found = tokio::task::spawn_blocking(move || transcripts.ran_in(&dir, &look, &id))
                .await
                .map_err(internal)?;
            if !found {
                return Err(ApiError::bad_request(format!(
                    "no {provider} session {session_id} in {}",
                    cwd.display()
                )));
            }
        }
        Ok(())
    }

    pub(crate) async fn provider_sessions(
        &self,
        cwd: String,
        provider: Option<String>,
        limit: usize,
    ) -> ApiResult<Vec<ProviderSession>> {
        if let Some(id) = &provider
            && !self.providers.exists(id)
        {
            return Err(ApiError::bad_request(format!("unknown provider {id}")));
        }
        // Hidden: sessions an agent here already resumes.
        let providers = self.providers.clone();
        let stores = tokio::task::spawn_blocking(move || providers.stores())
            .await
            .map_err(internal)?;
        let store = |id: &str| stores.get(id).cloned().unwrap_or_else(|| id.to_owned());
        let adopted: std::collections::HashSet<(String, String)> = self
            .list(None, None)
            .await?
            .into_iter()
            .filter_map(|ag| Some((store(&ag.provider), ag.session_id?)))
            .collect();
        let scan = limit.saturating_add(adopted.len());
        let wanted = self
            .providers
            .ids()
            .into_iter()
            .filter(|id| match &provider {
                Some(p) => p == id,
                None => store(id) == *id,
            });
        let results = futures::future::join_all(wanted.map(|id| {
            let cwd = cwd.clone();
            async move {
                if self
                    .providers
                    .plugin(&id)
                    .is_some_and(|p| p.list_sessions_via_acp())
                {
                    return self.plugin_sessions(id, cwd, scan).await;
                }
                let Some((transcripts, dir)) = self.providers.transcripts(&id) else {
                    return Ok(vec![]);
                };
                tokio::task::spawn_blocking(move || {
                    transcripts
                        .list(&dir, Path::new(&cwd), scan)
                        .into_iter()
                        .map(|s| ProviderSession::new(&id, s))
                        .collect()
                })
                .await
                .map_err(internal)
            }
        }))
        .await;
        let mut found = Vec::new();
        for result in results {
            match result {
                Ok(rows) => found
                    .extend(rows.into_iter().filter(|s| {
                        !adopted.contains(&(store(&s.provider), s.session_id.clone()))
                    })),
                Err(error) if provider.is_some() => return Err(error),
                Err(error) => tracing::warn!("listing provider sessions: {error}"),
            }
        }
        found.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
        found.truncate(limit);
        Ok(found)
    }

    pub(crate) async fn subagent_roster(
        &self,
        agent: &Agent,
        archive: Option<subagents::SubagentArchiveParams>,
    ) -> ApiResult<(subagents::SubagentList, subagents::SubagentArchiveResult)> {
        // Serialize the roster read too. An older running snapshot must not
        // clear an archive made against a newer terminal snapshot.
        let id = agent.id.clone();
        let _guard = self
            .lock_operation(control::Operation::Subagents(id.clone()))
            .await;
        let mut list = self.subagents(agent).await?;
        if list.subagents.is_empty() {
            return Ok((list, subagents::SubagentArchiveResult::default()));
        }
        self.ctx
            .db
            .call(move |c| {
                if archive.is_some() {
                    list.subagents.sort_by_key(|child| child.created_at);
                }
                let result = list.apply_archives(c, &id, archive.as_ref())?;
                Ok((list, result))
            })
            .await
            .map_err(internal)
    }

    pub(crate) async fn subagents(&self, agent: &Agent) -> ApiResult<subagents::SubagentList> {
        // A live SDK session publishes the full roster. Its CLI sidecars can
        // lag, and their absence says nothing about running work.
        if let Some(rt) = self.cached(&agent.id)
            && let Some(worker) = rt.st.lock().await.live.as_ref().and_then(Live::worker)
        {
            return Ok(subagents::SubagentList {
                subagents: worker.subagents(),
                active: worker.busy()
                    || matches!(
                        agent.status,
                        AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
                    ),
            });
        }
        let subagents = match self.subagent_session(agent).await? {
            Some(s) => tokio::task::spawn_blocking(move || subagents::list(&s))
                .await
                .map_err(internal)?,
            None => vec![],
        };
        let busy = matches!(
            agent.status,
            AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
        );
        let active = busy
            || subagents
                .iter()
                .any(|s| s.status == subagents::SubagentStatus::Running);
        Ok(subagents::SubagentList { subagents, active })
    }

    /// The adapter runs and its session has subagents still running (TS
    /// `canStopRuntime`: a live background agent keeps the runtime). They
    /// live in the adapter's process, so stopping it ends them.
    pub(super) async fn subagents_running(&self, rt: &AgentRt) -> bool {
        if !rt.adapter_running() {
            return false;
        }
        // A workspace lookup failure or a failed reader is no evidence
        // that the adapter is safe to release. Retry on the next check.
        self.subagents(&rt.agent()).await.map_or(true, |list| {
            list.subagents
                .iter()
                .any(|s| s.status == subagents::SubagentStatus::Running)
        })
    }

    pub(crate) async fn subagent_timeline(
        &self,
        agent: &Agent,
        subagent: &str,
        page: subagents::Page,
    ) -> ApiResult<subagents::SubagentTimeline> {
        let not_found = || ApiError::not_found(format!("subagent {}", subagent));
        let s = self.subagent_session(agent).await?.ok_or_else(not_found)?;
        let agent_id = agent.id.clone();
        let sub = subagent.to_owned();
        let mut timeline =
            tokio::task::spawn_blocking(move || subagents::timeline(&s, &agent_id, &sub, page))
                .await
                .map_err(internal)?
                .ok_or_else(not_found)?;
        let (list, _) = self.subagent_roster(agent, None).await?;
        timeline.descriptor = list
            .subagents
            .into_iter()
            .find(|child| child.id == subagent);
        Ok(timeline)
    }

    /// The provider session an agent's subagents are read from, when its
    /// provider keeps transcripts and it has a session yet.
    async fn subagent_session(&self, agent: &Agent) -> ApiResult<Option<subagents::Session>> {
        let Some(session_id) = agent.session_id.clone() else {
            return Ok(None);
        };
        let rt = self.cached(&agent.id).filter(|rt| rt.adapter_running());
        let live = rt.is_some();
        let Some((transcripts, state_dir)) =
            self.providers.subagent_transcripts(&agent.provider, live)
        else {
            return Ok(None);
        };
        let cwd = self.ctx.workspace(&agent.workspace_id).await?.path;
        let ended_before = match rt {
            None => Some(i64::MAX),
            Some(rt) => rt.st.lock().await.live.as_ref().and_then(|l| l.runs_since),
        };
        Ok(Some(subagents::Session {
            transcripts,
            state_dir,
            cwd: cwd.into(),
            session_id,
            ended_before,
        }))
    }
}

// A listing starts a disposable ACP runtime, never a throwaway session. Share
// concurrent requests, but allow a later request to see newly saved sessions.
type ListingKey = (String, String, usize);
type Listing = Shared<BoxFuture<'static, ApiResult<Vec<ProviderSession>>>>;

#[derive(Default)]
pub(super) struct Listings {
    pub(super) pending: Mutex<HashMap<ListingKey, Listing>>,
    unsupported: Mutex<HashMap<String, Weak<dyn paseo_plugin::ProviderPlugin>>>,
}

impl Agents {
    async fn plugin_sessions(
        &self,
        id: String,
        cwd: String,
        limit: usize,
    ) -> ApiResult<Vec<ProviderSession>> {
        let key = (id.clone(), cwd.clone(), limit);
        let listings = self.listings.clone();
        let request = {
            let mut pending = paseo_core::lock(&listings.pending);
            pending
                .entry(key.clone())
                .or_insert_with(|| {
                    let (ctx, providers, stop, listings) = (
                        self.ctx.clone(),
                        self.providers.clone(),
                        self.probe_stop.clone(),
                        listings.clone(),
                    );
                    let task = tokio::spawn(async move {
                        let rows = listings
                            .fetch(&ctx, &providers, &stop, &id, &cwd, limit)
                            .await;
                        paseo_core::lock(&listings.pending).remove(&key);
                        rows
                    });
                    async move { task.await.map_err(internal)? }
                        .boxed()
                        .shared()
                })
                .clone()
        };
        request.await
    }
}

/// A probe's result for any number of readers. It is polled on its own, so
/// `peek` answers even when nobody waits.
fn shared<T: Clone + Send + Sync + 'static>(
    task: tokio::task::JoinHandle<Result<T, String>>,
) -> Probe<T> {
    let probe = async move { task.await.map_err(|error| error.to_string())? }
        .boxed()
        .shared();
    tokio::spawn(probe.clone());
    probe
}

impl Listings {
    async fn fetch(
        &self,
        ctx: &Ctx,
        providers: &Providers,
        stop: &CancellationToken,
        id: &str,
        cwd: &str,
        limit: usize,
    ) -> ApiResult<Vec<ProviderSession>> {
        let Some(plugin) = providers.plugin(id) else {
            return Ok(vec![]);
        };
        if paseo_core::lock(&self.unsupported)
            .get(id)
            .is_some_and(|p| p.ptr_eq(&Arc::downgrade(&plugin)))
        {
            return Ok(vec![]);
        }
        let launch = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(ApiError::unavailable("provider closed")),
            _ = ctx.cancel.cancelled() => return Err(ApiError::unavailable("provider closed")),
            result = tokio::time::timeout(PROBE_TIMEOUT,providers.resolve_checked(id)) => match result.map_err(|_|ApiError::unavailable("provider status timed out"))? {
                Ok(launch) => launch,
                Err(_) => return Ok(vec![]),
            }
        };
        let dir = tempfile::tempdir().map_err(internal)?;
        let conn = Conn::spawn(&launch, dir.path(), Arc::new(ProbeHandler)).map_err(internal)?;
        if let Some(pid) = conn.pid() {
            procs::record(ctx, pid, &format!("sessions:{id}")).await;
        }
        let scan = async {
            let started = tokio::time::Instant::now();
            let hello = conn
                .request("initialize", initialize_params())
                .await
                .map_err(provider_error)?;
            if !hello["agentCapabilities"]["sessionCapabilities"]["list"].is_object() {
                paseo_core::lock(&self.unsupported).insert(id.into(), Arc::downgrade(&plugin));
                return Ok(vec![]);
            }
            list_pages(&conn, id, cwd, limit, started).await
        };
        let result = tokio::select! {
            _ = stop.cancelled() => Err(ApiError::unavailable("provider closed")),
            _ = ctx.cancel.cancelled() => Err(ApiError::unavailable("provider closed")),
            result = tokio::time::timeout(PROBE_TIMEOUT,scan) => result.unwrap_or_else(|_| Err(ApiError::unavailable("session listing timed out"))),
        };
        conn.kill().await;
        if let Some(pid) = conn.pid() {
            procs::stop_group(pid, PROBE_GRACE).await;
            procs::forget(ctx, pid).await;
        }
        result
    }
}

async fn list_pages(
    conn: &Conn,
    id: &str,
    cwd: &str,
    limit: usize,
    started: tokio::time::Instant,
) -> ApiResult<Vec<ProviderSession>> {
    const SCAN_LIMIT: usize = 500;
    let mut params = json!({"cwd":cwd});
    let mut found = Vec::new();
    let mut scanned = 0;
    for _ in 0..SCAN_LIMIT {
        let request = conn.request("session/list", params.clone());
        // ACP does not order pages by recency. Spend up to two seconds
        // from the start on extra pages once the requested count is met.
        let page = if found.len() >= limit {
            let deadline = started + Duration::from_secs(2);
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let Ok(Ok(page)) = tokio::time::timeout_at(deadline, request).await else {
                break;
            };
            page
        } else {
            request.await.map_err(provider_error)?
        };
        let sessions = page["sessions"]
            .as_array()
            .ok_or_else(|| ApiError::internal("invalid session/list response"))?;
        for row in sessions.iter().take(SCAN_LIMIT - scanned) {
            scanned += 1;
            let (Some(sid), Some(path)) = (row["sessionId"].as_str(), row["cwd"].as_str()) else {
                continue;
            };
            if sid.is_empty() || path.is_empty() {
                continue;
            }
            found.push(ProviderSession {
                provider: id.into(),
                session_id: sid.into(),
                cwd: path.into(),
                title: row["title"].as_str().map(str::to_owned),
                first_prompt: None,
                last_prompt: None,
                last_activity_at: row["updatedAt"]
                    .as_str()
                    .and_then(subagents::parse_iso)
                    .unwrap_or_default(),
            });
        }
        let Some(next) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
            break;
        };
        if scanned == SCAN_LIMIT || params["cursor"] == next {
            break;
        }
        params["cursor"] = json!(next);
    }
    // Some adapters ignore cwd. Filter off the async thread because resolving
    // symlinks can touch a network filesystem.
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        let dir = paseo_provider::transcript::canonical(Path::new(&cwd));
        found.retain(|row| {
            row.cwd == cwd || paseo_provider::transcript::canonical(Path::new(&row.cwd)) == dir
        });
        found
    })
    .await
    .map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_probe_is_due_after_a_change_or_a_delay_after_failing() {
        let fingerprint = |command: &str| {
            let launch = Launch {
                command: command.into(),
                args: vec![],
                ..Default::default()
            };
            Fingerprint::read(&launch, None)
        };
        let started = Instant::now();
        let probe = |probe: Probe<()>| HostProbe {
            probe,
            fingerprint: fingerprint("one"),
            started,
            awaited: false,
            replaced: Default::default(),
        };
        let done = |result: Result<(), String>| {
            let shared = async move { result }.boxed().shared();
            let _ = shared.clone().now_or_never();
            shared
        };
        let running = probe(futures::future::pending().boxed().shared());
        let ready = probe(done(Ok(())));
        let failed = probe(done(Err("no".into())));
        let (soon, later) = (started + PROBE_RETRY / 2, started + PROBE_RETRY);
        for p in [&running, &ready, &failed] {
            assert_eq!(p.due(&fingerprint("one"), soon), Due::No);
            assert_eq!(p.due(&fingerprint("two"), soon), Due::Changed);
        }
        assert_eq!(running.due(&fingerprint("one"), later), Due::No);
        assert_eq!(ready.due(&fingerprint("one"), later), Due::No);
        assert_eq!(failed.due(&fingerprint("one"), later), Due::Retry);
    }
}
