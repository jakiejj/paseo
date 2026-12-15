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
        let wanted: Vec<_> = self
            .providers
            .ids()
            .into_iter()
            .filter(|id| provider.as_ref().is_none_or(|p| p == id))
            .filter_map(|id| {
                let (transcripts, dir) = self.providers.transcripts(&id)?;
                Some((id, transcripts, dir))
            })
            .collect();
        // Hidden: sessions an agent here already resumes.
        let adopted: std::collections::HashSet<(String, String)> = self
            .list(None, None)
            .await?
            .into_iter()
            .filter_map(|ag| Some((ag.provider, ag.session_id?)))
            .collect();
        let mut found = tokio::task::spawn_blocking(move || {
            let mut all = vec![];
            for (id, transcripts, dir) in wanted {
                all.extend(
                    transcripts
                        .list(
                            &dir,
                            std::path::Path::new(&cwd),
                            limit.saturating_add(adopted.len()),
                        )
                        .into_iter()
                        .map(|s| ProviderSession::new(&id, s))
                        .filter(|s| !adopted.contains(&(s.provider.clone(), s.session_id.clone()))),
                );
            }
            all
        })
        .await
        .map_err(internal)?;
        found.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
        found.truncate(limit);
        Ok(found)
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
        tokio::task::spawn_blocking(move || subagents::timeline(&s, &agent_id, &sub, page))
            .await
            .map_err(internal)?
            .ok_or_else(not_found)
    }

    /// The provider session an agent's subagents are read from, when its
    /// provider keeps transcripts and it has a session yet.
    async fn subagent_session(&self, agent: &Agent) -> ApiResult<Option<subagents::Session>> {
        let Some(session_id) = agent.session_id.clone() else {
            return Ok(None);
        };
        let Some((transcripts, state_dir)) = self.providers.transcripts(&agent.provider) else {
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
