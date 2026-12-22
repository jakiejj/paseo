//! Runtime reads backed by provider catalogs and transcripts.

use super::*;
use crate::providers::ProviderInfo;
use crate::sessions::ProviderSession;
use crate::subagents;

impl Agents {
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
            let cfg: AgentsConfig = self.ctx.config.section("agents").unwrap_or_default();
            let pending = if cfg.probe.unwrap_or(true) {
                self.start_workspace_probes(&cwd).await
            } else {
                vec![]
            };
            let workspace = tokio::time::timeout(wait, futures::future::join_all(pending));
            let _ = futures::future::join(self.probe_catalogs(wait), workspace).await;
        }
        let mut list = self.providers.list().await;
        let probes = paseo_core::lock(&self.workspace_probes);
        for info in &mut list {
            if let Some(Ok(cat)) = probes
                .get(&(info.id.clone(), cwd.clone()))
                .and_then(|p| p.peek())
            {
                info.models = cat.models.clone();
            }
        }
        list
    }

    /// A probe in `cwd` for every enabled provider that can run, reusing one
    /// that answered or still runs. A failed probe is tried again.
    async fn start_workspace_probes(&self, cwd: &Path) -> Vec<WorkspaceProbe> {
        let mut pending = vec![];
        for id in self.providers.ids() {
            if !self.providers.enabled(&id) {
                continue;
            }
            let key = (id.clone(), cwd.to_path_buf());
            let reusable = |p: &WorkspaceProbe| !matches!(p.peek(), Some(Err(_)));
            if let Some(p) = paseo_core::lock(&self.workspace_probes)
                .get(&key)
                .filter(|p| reusable(p))
            {
                pending.push(p.clone());
                continue;
            }
            let Ok(launch) = self.providers.resolve_checked(&id).await else {
                continue;
            };
            let mut probes = paseo_core::lock(&self.workspace_probes);
            if self.probe_stop.is_cancelled() {
                break;
            }
            if let Some(p) = probes.get(&key).filter(|p| reusable(p)) {
                pending.push(p.clone());
                continue;
            }
            let (ctx, providers) = (self.ctx.clone(), self.providers.clone());
            let (stop, dir) = (self.probe_stop.clone(), cwd.to_path_buf());
            let task = tokio::spawn(async move {
                let result = probe_workspace(ctx, providers, id.clone(), launch, stop, dir).await;
                if let Err(error) = &result {
                    tracing::warn!("probing provider {id} in a workspace: {error}");
                }
                result
            });
            let probe = async move { task.await.map_err(|error| error.to_string())? }
                .boxed()
                .shared();
            tokio::spawn(probe.clone());
            probes.insert(key, probe.clone());
            pending.push(probe);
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
        let adopted: std::collections::HashSet<(String, String)> = self
            .list(None, None)
            .await?
            .into_iter()
            .filter_map(|ag| Some((ag.provider, ag.session_id?)))
            .collect();
        let scan = limit.saturating_add(adopted.len());
        let wanted = self
            .providers
            .ids()
            .into_iter()
            .filter(|id| provider.as_ref().is_none_or(|p| p == id));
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
                        !adopted.contains(&(s.provider.clone(), s.session_id.clone()))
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
        let live = self
            .cached(&agent.id)
            .is_some_and(|rt| rt.adapter_running());
        let Some((transcripts, state_dir)) =
            self.providers.subagent_transcripts(&agent.provider, live)
        else {
            return Ok(None);
        };
        let cwd = self.ctx.workspace(&agent.workspace_id).await?.path;
        Ok(Some(subagents::Session {
            transcripts,
            state_dir,
            cwd: cwd.into(),
            session_id,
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
        let dir = crate::sessions::canonical(Path::new(&cwd));
        found
            .retain(|row| row.cwd == cwd || crate::sessions::canonical(Path::new(&row.cwd)) == dir);
        found
    })
    .await
    .map_err(internal)
}
