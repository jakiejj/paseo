use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::ProviderLaunch;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_stop: Option<bool>,
    pub description: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub pid: Option<u32>,
    pub started_at: Option<i64>,
    pub output_path: Option<String>,
}

pub type TaskSink = Arc<dyn Fn(Vec<Task>) + Send + Sync>;

#[async_trait]
pub trait AdapterLink: Send + Sync {
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value>;
    fn notifications(&self) -> broadcast::Receiver<(String, Value)>;
}

#[derive(Clone)]
pub struct TaskSession {
    pub session_id: String,
    pub cwd: PathBuf,
    pub launch: ProviderLaunch,
    pub init: Value,
    pub adapter: Arc<dyn AdapterLink>,
}

#[async_trait]
pub trait TaskWatch: Send + Sync {
    fn session_update(&self, _update: &Value) {}

    fn session_notification(&self, _method: &str, _params: &Value, _turn_running: bool) {}

    async fn stop(&self, id: &str) -> anyhow::Result<bool>;
}

#[async_trait]
pub trait BackgroundTasks: Send + Sync {
    fn session_meta(&self, _init: &Value) -> Option<Value> {
        None
    }

    async fn watch(
        &self,
        session: TaskSession,
        sink: TaskSink,
    ) -> anyhow::Result<Option<Box<dyn TaskWatch>>>;
}
