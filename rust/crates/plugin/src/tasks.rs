//! Background tasks: what an agent's session left running outside its turn (a backgrounded
//! shell command, a monitor). A provider reports them with [`ProviderPlugin::background_tasks`];
//! the daemon lists the `background_tasks` capability for an agent whose session it watches.
//!
//! The daemon sees one shape for every provider. Everything provider-specific (where the tasks
//! come from, how one is stopped) stays inside the implementation.
//!
//! [`ProviderPlugin::background_tasks`]: crate::ProviderPlugin::background_tasks

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::ProviderLaunch;

/// One background task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// Stable for the task's life; what [`TaskWatch::stop`] takes.
    pub id: String,
    /// `shell` (a command), `monitor` (a command whose output events reach the agent), or
    /// `other`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_stop: Option<bool>,
    /// What the agent said the task is for.
    pub description: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    /// The OS process id, when the provider knows it.
    pub pid: Option<u32>,
    /// When it started, ms since the epoch; the daemon uses when it first saw the task when
    /// this is `None`.
    pub started_at: Option<i64>,
    /// A file the task's output goes to, when it has one.
    pub output_path: Option<String>,
}

/// Gets the whole live set on every change. Calls after the watch is dropped are ignored.
pub type TaskSink = Arc<dyn Fn(Vec<Task>) + Send + Sync>;

/// The agent's live adapter connection, for implementations that ask the adapter.
#[async_trait]
pub trait AdapterLink: Send + Sync {
    /// An ACP request to the adapter, usually an extension method (`_`-prefixed).
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value>;
    /// The extension notifications (`_`-prefixed methods) the adapter sends from now on, as
    /// `(method, params)`.
    fn notifications(&self) -> broadcast::Receiver<(String, Value)>;
}

/// The live session a watch follows.
#[derive(Clone)]
pub struct TaskSession {
    /// The provider's session id of the agent.
    pub session_id: String,
    pub cwd: PathBuf,
    /// The command the agent's adapter runs with (its environment complete).
    pub launch: ProviderLaunch,
    /// The adapter's `initialize` result.
    pub init: Value,
    pub adapter: Arc<dyn AdapterLink>,
}

/// One session's tasks, followed until dropped.
#[async_trait]
pub trait TaskWatch: Send + Sync {
    /// An ordered live ACP update for this session. Keep this synchronous and nonblocking.
    fn session_update(&self, _update: &Value) {}

    /// An ordered live adapter extension notification for this session. A provider may
    /// announce a wakeup before opening its turn, or while a turn is already running.
    fn session_notification(&self, _method: &str, _params: &Value, _turn_running: bool) {}

    /// Stop task `id`. `Ok(false)` when no such task runs.
    async fn stop(&self, id: &str) -> anyhow::Result<bool>;
}

/// Reports the background tasks of a provider's sessions.
#[async_trait]
pub trait BackgroundTasks: Send + Sync {
    /// Extra session/new and session/load metadata to request task events.
    fn session_meta(&self, _init: &Value) -> Option<Value> {
        None
    }

    /// Follow `session`'s tasks: report the live set to `sink` now and on every change, until
    /// the returned watch is dropped. `Ok(None)` when this session cannot report them (say, its
    /// adapter lacks the extension the implementation needs); the agent then has no
    /// `background_tasks` capability.
    async fn watch(
        &self,
        session: TaskSession,
        sink: TaskSink,
    ) -> anyhow::Result<Option<Box<dyn TaskWatch>>>;
}
