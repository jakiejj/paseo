use std::sync::{Arc, RwLock};

use async_trait::async_trait;

#[async_trait]
pub trait ScopeProvider: Send + Sync {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool;
}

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
