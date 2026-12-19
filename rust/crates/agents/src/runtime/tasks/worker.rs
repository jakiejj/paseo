//! A worker snapshot replaces the complete live inventory. Only the worker
//! knows whether an empty list still has notifications or timers pending.

mod safety;

use super::*;
use crate::subagents::{Subagent, SubagentStatus};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    tasks: Vec<WorkerTask>,
    subagents: Vec<Subagent>,
    can_stop_runtime: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerTask {
    id: String,
    kind: String,
    description: Option<String>,
    command: Option<String>,
    started_at: Option<i64>,
    cwd: Option<String>,
    pid: Option<u32>,
    output_path: Option<String>,
    can_stop: bool,
}

impl From<WorkerTask> for Task {
    fn from(t: WorkerTask) -> Task {
        Task {
            id: t.id,
            kind: t.kind,
            description: t.description,
            command: t.command,
            started_at: t.started_at,
            cwd: t.cwd,
            pid: t.pid,
            output_path: t.output_path,
            can_stop: Some(t.can_stop),
        }
    }
}

pub(in crate::runtime) struct Worker {
    agent_id: String,
    session_id: String,
    conn: Arc<Conn>,
    sink: TaskSink,
    state: Mutex<Snapshot>,
    shadow: Mutex<safety::Shadow>,
}

impl Worker {
    pub(super) fn new(conn: Arc<Conn>, agent_id: &str, session_id: String, sink: TaskSink) -> Self {
        Self {
            conn,
            agent_id: agent_id.into(),
            session_id,
            sink,
            shadow: Mutex::default(),
            state: Mutex::new(Snapshot {
                tasks: vec![],
                subagents: vec![],
                can_stop_runtime: false,
            }),
        }
    }

    pub(in crate::runtime) fn replace(&self, update: &Value) -> serde_json::Result<()> {
        let snapshot: Snapshot = serde_json::from_value(update.clone())?;
        let tasks = snapshot.tasks.iter().cloned().map(Task::from).collect();
        *paseo_core::lock(&self.state) = snapshot;
        (self.sink)(tasks);
        Ok(())
    }

    pub(in crate::runtime) fn begin_turn(&self) {
        // Fail closed until the worker sends this turn's Stop-hook inventory.
        paseo_core::lock(&self.state).can_stop_runtime = false;
    }

    pub(in crate::runtime) fn busy(&self) -> bool {
        let state = paseo_core::lock(&self.state);
        !state.can_stop_runtime
            || !state.tasks.is_empty()
            || state
                .subagents
                .iter()
                .any(|s| s.status == SubagentStatus::Running)
    }

    pub(in crate::runtime) fn subagents(&self) -> Vec<Subagent> {
        paseo_core::lock(&self.state).subagents.clone()
    }

    pub(super) fn runtime_safety(&self) -> RuntimeSafetyComparison {
        paseo_core::lock(&self.shadow).counts()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let c = paseo_core::lock(&self.shadow).counts();
        tracing::info!(
            agent = %self.agent_id,
            session = %self.session_id,
            compared = c.compared,
            matched = c.matched,
            mismatched = c.mismatched,
            can_stop_mismatches = c.can_stop_mismatches,
            pending_wakeup_mismatches = c.pending_wakeup_mismatches,
            inventory_mismatches = c.inventory_mismatches,
            invalid = c.invalid,
            "Claude runtime safety shadow summary"
        );
    }
}

#[async_trait]
impl TaskWatch for Worker {
    fn session_update(&self, update: &Value) {
        if update["sessionUpdate"] == "paseo_claude_runtime_safety" {
            paseo_core::lock(&self.shadow).compare(update);
            return;
        }
        if update["sessionUpdate"] != "paseo_background_tasks" {
            return;
        }
        if let Err(error) = self.replace(update) {
            tracing::warn!(%error, "invalid worker inventory, keeping runtime");
            self.begin_turn();
        }
    }

    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        {
            let state = paseo_core::lock(&self.state);
            let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
                return Ok(false);
            };
            anyhow::ensure!(task.can_stop, "only the agent can stop task {id}");
        }
        self.conn
            .request(
                "_session/async_task/stop",
                json!({
                    "sessionId":self.session_id,"asyncTaskId":id,
                }),
            )
            .await?;
        Ok(true)
    }
}
