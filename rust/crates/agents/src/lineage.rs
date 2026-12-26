use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use paseo_core::{ApiError, ApiResult, Ctx, ScopeProvider};

use crate::runtime::{Agents, Route};

const MAX_DEPTH: usize = 64;
const REMOTE_HOP: Duration = Duration::from_secs(2);

pub struct Lineage {
    ctx: Ctx,
    local: HashMap<String, Option<String>>,
    by_workspace: HashMap<String, Vec<String>>,
    remote: HashMap<String, Option<String>>,
}

impl Lineage {
    pub async fn load(ctx: &Ctx) -> ApiResult<Self> {
        let agents = ctx
            .services
            .get::<Agents>()
            .ok_or_else(|| ApiError::internal("paseo-agents: init was not called"))?;
        let rows = agents.lineage().await?;
        let mut local = HashMap::new();
        let mut by_workspace: HashMap<String, Vec<String>> = HashMap::new();
        for (id, ws, parent) in rows {
            by_workspace.entry(ws).or_default().push(id.clone());
            local.insert(id, parent);
        }
        Ok(Self {
            ctx: ctx.clone(),
            local,
            by_workspace,
            remote: HashMap::new(),
        })
    }

    pub async fn is_descendant(&mut self, ancestor: &str, id: &str) -> bool {
        let prefix = format!("{}/", self.ctx.host_id);
        let mut cur = self.local.get(id).cloned().flatten();
        for _ in 0..MAX_DEPTH {
            let Some(p) = cur else { return false };
            if p == ancestor {
                return true;
            }
            cur = match p.strip_prefix(&prefix) {
                Some(pid) => self.local.get(pid).cloned().flatten(),
                None => self.remote_parent(&p).await,
            };
        }
        false
    }

    pub async fn holds_descendant(&mut self, ancestor: &str, workspace_id: &str) -> bool {
        let ids = self
            .by_workspace
            .get(workspace_id)
            .cloned()
            .unwrap_or_default();
        for id in ids {
            if self.is_descendant(ancestor, &id).await {
                return true;
            }
        }
        false
    }

    async fn remote_parent(&mut self, agent: &str) -> Option<String> {
        if let Some(p) = self.remote.get(agent) {
            return p.clone();
        }
        let parent = match agent.split_once('/') {
            Some((host, id)) => {
                let call = Route::Parent {
                    host: host.into(),
                    id: id.into(),
                }
                .run(&self.ctx);
                match tokio::time::timeout(REMOTE_HOP, call).await {
                    Ok(Ok(a)) => a.as_str().map(String::from),
                    Ok(Err(e)) => {
                        tracing::debug!("lineage: {agent} on its host: {}", e.message);
                        None
                    }
                    Err(_) => {
                        tracing::debug!("lineage: {agent}: its host did not answer");
                        None
                    }
                }
            }
            None => None,
        };
        self.remote.insert(agent.to_string(), parent.clone());
        parent
    }
}

pub struct AgentScope {
    pub ctx: Ctx,
}

#[async_trait]
impl ScopeProvider for AgentScope {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        match Lineage::load(&self.ctx).await {
            Ok(mut l) => l.holds_descendant(agent, workspace_id).await,
            Err(e) => {
                tracing::warn!("agent scope: {e}");
                false
            }
        }
    }
}
