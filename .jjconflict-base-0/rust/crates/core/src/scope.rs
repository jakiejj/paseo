//! Agent scope beyond the agent's own workspace (D6, D11). The rule itself is
//! documented on [`crate::Caller`]; this module is the hook feature crates use
//! to widen it.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;

/// Answers "does this agent own this workspace on this host?". Installed with
/// `ctx.scopes.add(..)` at init: `paseo-workspaces` answers for workspaces an
/// agent created, `paseo-agents` for workspaces holding one of its descendants.
#[async_trait]
pub trait ScopeProvider: Send + Sync {
    /// `agent` is host-qualified (`<host>/<agent id>`, see
    /// [`crate::Caller::agent_ref`]); `workspace_id` is a workspace on this host.
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool;
}

/// Every installed [`ScopeProvider`]. Any one saying yes is enough.
#[derive(Default)]
pub struct Scopes {
    providers: RwLock<Vec<Arc<dyn ScopeProvider>>>,
}

impl Scopes {
    pub fn add(&self, p: Arc<dyn ScopeProvider>) {
        if let Ok(mut v) = self.providers.write() {
            v.push(p);
        }
    }

    pub async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        let providers = self.providers.read().map(|v| v.clone()).unwrap_or_default();
        for p in providers {
            if p.owns(agent, workspace_id).await {
                return true;
            }
        }
        false
    }
}
