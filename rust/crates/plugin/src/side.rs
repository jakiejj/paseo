use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::ProviderLaunch;

pub type OnText = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct SideOpen {
    pub session_id: String,
    pub cwd: PathBuf,
    pub launch: ProviderLaunch,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub mcp_servers: Vec<Value>,
}

#[async_trait]
pub trait SideConversation: Send + Sync {
    async fn send(&self, text: &str, on_text: OnText) -> anyhow::Result<String>;
    async fn close(&self);
}

#[async_trait]
pub trait SideConversations: Send + Sync {
    async fn open(&self, open: SideOpen) -> anyhow::Result<Arc<dyn SideConversation>>;
}
