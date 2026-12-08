//! Parent chains across the cluster: who descends from whom. Agents record
//! their parent host-qualified (`<host>/<agent id>`), so a chain can leave this
//! host and come back (A on H1 starts B on H2, which starts C on H1). The local
//! part is read from SQLite; each remote hop is one `agent.get` on the parent's
//! host.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, ScopeProvider};
use serde_json::json;

use crate::runtime::Agents;

/// Longest chain followed, in case of a corrupt cycle.
const MAX_DEPTH: usize = 64;
/// Budget for one remote hop: an unreachable host ends the chain there.
const REMOTE_HOP: Duration = Duration::from_secs(2);

/// A snapshot of this host's agents' parents, plus the remote parents looked
/// up so far. Build one per check; remote lookups are remembered for its life.
pub struct Lineage {
    ctx: Ctx,
    /// Agent id on this host -> its parent ref.
    local: HashMap<String, Option<String>>,
    /// Agent ids on this host, by workspace.
    by_workspace: HashMap<String, Vec<String>>,
    /// Remote agent ref -> its parent ref (`None` when it has none or the
    /// host could not say).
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

    /// True when `ancestor` (host-qualified) is a parent, grandparent, ... of
    /// agent `id` on this host, following the chain through other hosts.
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

    /// True when a workspace on this host holds a descendant of `ancestor`.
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
                let call = self.ctx.call(
                    &Caller::Internal,
                    Some(host),
                    "agent.get",
                    json!({ "id": id }),
                );
                match tokio::time::timeout(REMOTE_HOP, call).await {
                    Ok(Ok(a)) => a["parent"].as_str().map(String::from),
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

/// Scope rule, agents' half (see `paseo_core::Caller`): an agent owns a
/// workspace on this host that holds one of its descendants, wherever the
/// chain between them runs.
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
