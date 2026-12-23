//! The background work of a session on the native Claude transport
//! (`paseo_claude::claude_native`). The transport sends runtime safety frames (the CLI's
//! messages reduced to opaque labels, with the real value of each new label) and
//! inventory snapshots (the subagents and whether the session is idle). The task
//! list and whether the runtime may stop come from replaying the frames
//! ([`safety`]).

use paseo_claude::safety;

use super::*;
use crate::subagents::{Subagent, SubagentStatus};

#[derive(Clone, Deserialize)]
struct Snapshot {
    subagents: Vec<Subagent>,
    /// Idle, ignoring background work: no turn, queued message, permission
    /// or running subagent.
    idle: bool,
}

pub(in crate::runtime) struct Worker {
    session_id: String,
    conn: Arc<Conn>,
    sink: TaskSink,
    inventory: Mutex<Inventory>,
}

struct Inventory {
    snapshot: Snapshot,
    decisions: safety::Decisions,
}

impl Inventory {
    fn new() -> Self {
        Self {
            snapshot: Snapshot {
                subagents: vec![],
                idle: false,
            },
            decisions: safety::Decisions::default(),
        }
    }

    /// The task list after a safety frame, when the frame changed it.
    fn frame(&mut self, update: &Value) -> Option<Vec<Task>> {
        self.decisions.apply(update).then(|| self.tasks())
    }

    fn tasks(&self) -> Vec<Task> {
        self.decisions
            .inventory()
            .iter()
            .map(|item| match self.decisions.detail(item) {
                Some(d) => Task {
                    id: d.id,
                    kind: item.kind.clone(),
                    description: d.description,
                    command: d.command,
                    started_at: d.started_at,
                    can_stop: Some(item.can_stop),
                    ..Task::default()
                },
                // Its real id is unknown, so it cannot be stopped from here. It still
                // holds the runtime.
                None => Task {
                    id: item.id.clone(),
                    kind: item.kind.clone(),
                    can_stop: Some(false),
                    ..Task::default()
                },
            })
            .collect()
    }

    fn busy(&self) -> bool {
        let d = &self.decisions;
        !self.snapshot.idle
            || self
                .snapshot
                .subagents
                .iter()
                .any(|s| s.status == SubagentStatus::Running)
            || !d.can_stop_runtime()
            || d.has_pending_wakeup()
            || !d.inventory().is_empty()
    }
}

impl Worker {
    pub(super) fn new(conn: Arc<Conn>, session_id: String, sink: TaskSink) -> Self {
        Self {
            conn,
            session_id,
            sink,
            inventory: Mutex::new(Inventory::new()),
        }
    }

    pub(in crate::runtime) fn replace(&self, update: &Value) -> serde_json::Result<()> {
        let snapshot: Snapshot = serde_json::from_value(update.clone())?;
        let tasks = {
            let mut inventory = paseo_core::lock(&self.inventory);
            inventory.snapshot = snapshot;
            inventory.tasks()
        };
        (self.sink)(tasks);
        Ok(())
    }

    pub(in crate::runtime) fn begin_turn(&self) {
        // Fail closed until this turn's Stop-hook inventory arrives.
        paseo_core::lock(&self.inventory).snapshot.idle = false;
    }

    pub(in crate::runtime) fn busy(&self) -> bool {
        paseo_core::lock(&self.inventory).busy()
    }

    pub(in crate::runtime) fn subagents(&self) -> Vec<Subagent> {
        paseo_core::lock(&self.inventory).snapshot.subagents.clone()
    }
}

#[async_trait]
impl TaskWatch for Worker {
    fn session_update(&self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("paseo_claude_runtime_safety") => {
                let tasks = paseo_core::lock(&self.inventory).frame(update);
                if let Some(tasks) = tasks {
                    (self.sink)(tasks);
                }
            }
            Some("paseo_background_tasks") => {
                if let Err(error) = self.replace(update) {
                    tracing::warn!(%error, "invalid Claude inventory, keeping runtime");
                    self.begin_turn();
                }
            }
            _ => {}
        }
    }

    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        {
            let tasks = paseo_core::lock(&self.inventory).tasks();
            let Some(task) = tasks.iter().find(|task| task.id == id) else {
                return Ok(false);
            };
            anyhow::ensure!(
                task.can_stop == Some(true),
                "only the agent can stop task {id}"
            );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(input: Value, labels: Value) -> Value {
        json!({
            "sessionUpdate": "paseo_claude_runtime_safety",
            "input": input,
            "at": 100,
            "labels": labels,
        })
    }

    fn idle(inventory: &mut Inventory) {
        inventory.snapshot =
            serde_json::from_value(json!({"subagents": [], "idle": true})).expect("a frame");
    }

    fn shell() -> Value {
        json!({"type": "tasks", "tasks": [{"task_id": "v1", "task_type": "local_bash"}]})
    }

    #[test]
    fn a_shell_holds_the_runtime_until_its_completion_is_delivered() {
        let mut inventory = Inventory::new();
        inventory.frame(&frame(json!({"type": "prompt_sent"}), json!({})));
        inventory.frame(&frame(
            json!({"type": "tools", "tools": [{"name": "Bash", "id": "v2",
                "input": {"command": "v3", "description": " v4 "}}]}),
            json!({"v2": "toolu_1", "v3": "sleep 9", "v4": "nap"}),
        ));
        inventory.frame(&frame(
            json!({"type": "started", "taskId": "v1", "toolId": "v2"}),
            json!({"v1": "bash-1"}),
        ));
        let tasks = inventory
            .frame(&frame(shell(), json!({})))
            .expect("the frame lists the task");
        let task = &tasks[0];
        assert_eq!(
            (task.id.as_str(), task.kind.as_str(), task.can_stop),
            ("bash-1", "shell", Some(true))
        );
        assert_eq!(
            (
                task.command.as_deref(),
                task.description.as_deref(),
                task.started_at
            ),
            (Some("sleep 9"), Some("nap"), Some(100))
        );
        idle(&mut inventory);
        assert!(inventory.busy());
        let empty = json!({"type": "tasks", "tasks": []});
        assert_eq!(inventory.frame(&frame(empty, json!({}))), Some(vec![]));
        assert!(inventory.busy(), "the completion is still undelivered");
        let delivered = json!({"type": "notification", "id": "v1"});
        assert_eq!(inventory.frame(&frame(delivered, json!({}))), None);
        assert!(!inventory.busy());
        // Another session state still holds the runtime.
        inventory.snapshot.idle = false;
        assert!(inventory.busy());
    }

    #[test]
    fn a_task_without_a_real_id_holds_the_runtime_and_cannot_stop() {
        let mut inventory = Inventory::new();
        let tasks = inventory
            .frame(&frame(shell(), json!({})))
            .expect("a changed inventory");
        idle(&mut inventory);
        assert_eq!(
            (tasks[0].id.as_str(), tasks[0].can_stop),
            ("v1", Some(false))
        );
        assert!(inventory.busy());
    }

    #[test]
    fn a_lost_frame_holds_the_runtime_until_the_transport_resets() {
        let mut inventory = Inventory::new();
        idle(&mut inventory);
        assert!(!inventory.busy());
        inventory.frame(&json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": 1}));
        assert!(inventory.busy());
        inventory.frame(&frame(json!({"type": "reset"}), json!({})));
        assert!(!inventory.busy());
    }
}
