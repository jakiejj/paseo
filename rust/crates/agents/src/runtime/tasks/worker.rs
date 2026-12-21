//! The Claude SDK worker sends two streams: runtime safety frames (SDK
//! messages reduced to opaque labels, each with TypeScript's decision) and
//! inventory snapshots (real task fields, subagents and whether the session
//! is idle). With `[agents] claude_runtime_safety = "rust"` the runtime
//! follows Rust's decision from the frames and takes each task's real fields
//! from the snapshot by its label. With `typescript` it follows the snapshot.
//! It also sends permission frames, each decision with its input, which Rust
//! only compares ([`permissions`]); TypeScript decides permissions.

mod permissions;
mod safety;

use super::*;
use crate::providers::RuntimeSafetyAuthority;
use crate::subagents::{Subagent, SubagentStatus};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    tasks: Vec<WorkerTask>,
    subagents: Vec<Subagent>,
    /// TypeScript's decision: idle and no background work.
    can_stop_runtime: bool,
    /// Idle, ignoring background work: no turn, queued message, permission
    /// or running subagent.
    // COMPAT(claude-worker-idle): workers before Rust owned runtime safety
    // omit it and the snapshot decides; remove after 2027-03-01.
    #[serde(default)]
    idle: Option<bool>,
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
    /// The task's label in runtime safety frames.
    #[serde(default)]
    safety_id: Option<String>,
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
    inventory: Mutex<Inventory>,
    permissions: Mutex<permissions::Shadow>,
}

/// Both sides' state and the rule for which one decides.
struct Inventory {
    authority: RuntimeSafetyAuthority,
    snapshot: Snapshot,
    decisions: safety::Decisions,
}

impl Inventory {
    fn new(authority: RuntimeSafetyAuthority) -> Self {
        Self {
            authority,
            snapshot: Snapshot {
                tasks: vec![],
                subagents: vec![],
                can_stop_runtime: false,
                idle: Some(false),
            },
            decisions: safety::Decisions::new(authority),
        }
    }

    fn rust_decides(&self) -> bool {
        self.authority == RuntimeSafetyAuthority::Rust && self.snapshot.idle.is_some()
    }

    /// The task list after a safety frame, when Rust's inventory changed and
    /// the last snapshot already has every task's fields. Otherwise the
    /// snapshot the worker sends next carries the change.
    fn frame(&mut self, update: &Value) -> Option<Vec<Task>> {
        let changed = self.decisions.compare(update);
        let ready = self
            .decisions
            .inventory()
            .iter()
            .all(|item| self.real(item).is_some());
        (changed && ready && self.rust_decides()).then(|| self.tasks())
    }

    fn real(&self, item: &safety::Item) -> Option<&WorkerTask> {
        self.snapshot
            .tasks
            .iter()
            .find(|task| task.safety_id.as_ref() == Some(&item.id))
    }

    fn tasks(&self) -> Vec<Task> {
        if !self.rust_decides() {
            return self
                .snapshot
                .tasks
                .iter()
                .cloned()
                .map(Task::from)
                .collect();
        }
        self.decisions
            .inventory()
            .iter()
            .map(|item| match self.real(item) {
                Some(real) => Task {
                    kind: item.kind.clone(),
                    can_stop: Some(item.can_stop),
                    ..Task::from(real.clone())
                },
                // TypeScript does not list it, so its fields are unknown and
                // it cannot be stopped from here. It still holds the runtime.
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
        let snapshot = &self.snapshot;
        let running = snapshot
            .subagents
            .iter()
            .any(|s| s.status == SubagentStatus::Running);
        if !self.rust_decides() {
            return !snapshot.can_stop_runtime || !snapshot.tasks.is_empty() || running;
        }
        let d = &self.decisions;
        snapshot.idle != Some(true)
            || running
            || !d.can_stop_runtime()
            || d.has_pending_wakeup()
            || !d.inventory().is_empty()
    }
}

impl Worker {
    pub(super) fn new(
        conn: Arc<Conn>,
        agent_id: &str,
        session_id: String,
        sink: TaskSink,
        authority: RuntimeSafetyAuthority,
    ) -> Self {
        Self {
            conn,
            agent_id: agent_id.into(),
            session_id,
            sink,
            inventory: Mutex::new(Inventory::new(authority)),
            permissions: Mutex::default(),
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
        // Fail closed until the worker sends this turn's Stop-hook inventory.
        let snapshot = &mut paseo_core::lock(&self.inventory).snapshot;
        snapshot.can_stop_runtime = false;
        if let Some(idle) = &mut snapshot.idle {
            *idle = false;
        }
    }

    pub(in crate::runtime) fn busy(&self) -> bool {
        paseo_core::lock(&self.inventory).busy()
    }

    pub(in crate::runtime) fn subagents(&self) -> Vec<Subagent> {
        paseo_core::lock(&self.inventory).snapshot.subagents.clone()
    }

    pub(super) fn runtime_safety(&self) -> RuntimeSafetyComparison {
        paseo_core::lock(&self.inventory).decisions.counts()
    }

    pub(super) fn permissions(&self) -> PermissionComparison {
        paseo_core::lock(&self.permissions).counts()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let c = paseo_core::lock(&self.inventory).decisions.counts();
        tracing::info!(
            agent = %self.agent_id,
            session = %self.session_id,
            authority = ?c.authority,
            compared = c.compared,
            matched = c.matched,
            mismatched = c.mismatched,
            can_stop_mismatches = c.can_stop_mismatches,
            pending_wakeup_mismatches = c.pending_wakeup_mismatches,
            inventory_mismatches = c.inventory_mismatches,
            invalid = c.invalid,
            "Claude runtime safety summary"
        );
        let p = paseo_core::lock(&self.permissions).counts();
        tracing::info!(
            agent = %self.agent_id,
            session = %self.session_id,
            compared = p.compared,
            matched = p.matched,
            mismatched = p.mismatched,
            bypass_mismatches = p.bypass_mismatches,
            retention_mismatches = p.retention_mismatches,
            request_mismatches = p.request_mismatches,
            prompt_mismatches = p.prompt_mismatches,
            response_mismatches = p.response_mismatches,
            outcome_mismatches = p.outcome_mismatches,
            invalid = p.invalid,
            "Claude permission summary"
        );
    }
}

#[async_trait]
impl TaskWatch for Worker {
    fn session_update(&self, update: &Value) {
        if update["sessionUpdate"] == "paseo_claude_permission" {
            paseo_core::lock(&self.permissions).compare(update);
            return;
        }
        if update["sessionUpdate"] == "paseo_claude_runtime_safety" {
            let tasks = paseo_core::lock(&self.inventory).frame(update);
            if let Some(tasks) = tasks {
                (self.sink)(tasks);
            }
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

    // TypeScript's side of each frame: always "stoppable, nothing listed".
    fn frame(input: Value) -> Value {
        json!({
            "sessionUpdate": "paseo_claude_runtime_safety",
            "input": input,
            "expected": {"canStopRuntime": true, "hasPendingWakeup": false, "inventory": []},
        })
    }

    fn snapshot(tasks: Value, can_stop: bool, idle: Option<bool>) -> Snapshot {
        let mut update = json!({"tasks": tasks, "subagents": [], "canStopRuntime": can_stop});
        if let Some(idle) = idle {
            update["idle"] = json!(idle);
        }
        serde_json::from_value(update).unwrap()
    }

    fn shell() -> Value {
        json!([{"id": "bash-1", "safetyId": "v1", "kind": "other", "command": "sleep 9",
                "canStop": false, "startedAt": 5}])
    }

    fn started(authority: RuntimeSafetyAuthority) -> Inventory {
        let mut inventory = Inventory::new(authority);
        inventory.frame(&frame(json!({"type": "prompt_sent"})));
        inventory.frame(&frame(json!({"type": "tasks", "tasks": [
            {"task_id": "v1", "task_type": "local_bash"}
        ]})));
        inventory
    }

    #[test]
    fn runtime_follows_rust_when_typescript_disagrees() {
        let mut inventory = started(RuntimeSafetyAuthority::Rust);
        // TypeScript lists the task's fields but calls the runtime stoppable.
        inventory.snapshot = snapshot(shell(), true, Some(true));
        assert!(inventory.busy());
        let tasks = inventory.tasks();
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        // Rust decides kind and stopping; the real fields come from the snapshot.
        assert_eq!(
            (task.id.as_str(), task.kind.as_str(), task.can_stop),
            ("bash-1", "shell", Some(true))
        );
        assert_eq!(
            (task.command.as_deref(), task.started_at),
            (Some("sleep 9"), Some(5))
        );
        // Rust sees the task end; TypeScript still holds it.
        inventory.frame(&frame(json!({"type": "tasks", "tasks": []})));
        assert!(inventory.busy(), "the completion is still undelivered");
        let removed = inventory.frame(&frame(json!({"type": "notification", "id": "v1"})));
        assert_eq!(removed, None, "the empty roster already published");
        inventory.snapshot = snapshot(shell(), false, Some(true));
        assert!(!inventory.busy());
        assert!(inventory.tasks().is_empty());
        // Another session state still holds the runtime.
        inventory.snapshot.idle = Some(false);
        assert!(inventory.busy());
        let count = inventory.decisions.counts();
        assert_eq!(count.authority, RuntimeSafetyAuthority::Rust);
        assert!(count.mismatched > 0);
    }

    #[test]
    fn typescript_decides_when_configured() {
        let mut inventory = started(RuntimeSafetyAuthority::Typescript);
        inventory.snapshot = snapshot(json!([]), true, Some(true));
        assert!(!inventory.busy());
        assert!(inventory.tasks().is_empty());
        inventory.snapshot = snapshot(shell(), false, Some(true));
        assert!(inventory.busy());
        assert_eq!(inventory.tasks()[0].kind, "other");
        assert_eq!(
            inventory.decisions.counts().authority,
            RuntimeSafetyAuthority::Typescript
        );
    }

    // COMPAT(claude-worker-idle): an older worker's snapshot has no `idle`.
    #[test]
    fn snapshot_without_idle_decides() {
        let mut inventory = started(RuntimeSafetyAuthority::Rust);
        inventory.snapshot = snapshot(json!([]), true, None);
        assert!(!inventory.busy());
    }

    #[test]
    fn a_task_typescript_does_not_list_holds_the_runtime_and_cannot_stop() {
        let mut inventory = started(RuntimeSafetyAuthority::Rust);
        inventory.snapshot = snapshot(json!([]), true, Some(true));
        let tasks = inventory.tasks();
        assert_eq!(
            (tasks[0].id.as_str(), tasks[0].can_stop),
            ("v1", Some(false))
        );
        assert!(inventory.busy());
    }

    #[test]
    fn a_frame_lists_removals_at_once_and_additions_with_the_snapshot() {
        let mut inventory = Inventory::new(RuntimeSafetyAuthority::Rust);
        inventory.snapshot = snapshot(json!([]), true, Some(true));
        let tasks =
            json!({"type": "tasks", "tasks": [{"task_id": "v1", "task_type": "local_bash"}]});
        assert_eq!(inventory.frame(&frame(tasks)), None);
        inventory.snapshot = snapshot(shell(), false, Some(true));
        let empty = inventory.frame(&frame(json!({"type": "tasks", "tasks": []})));
        assert_eq!(empty, Some(vec![]));
    }

    #[test]
    fn a_lost_frame_holds_the_runtime_until_the_worker_resets() {
        let mut inventory = Inventory::new(RuntimeSafetyAuthority::Rust);
        inventory.snapshot = snapshot(json!([]), true, Some(true));
        assert!(!inventory.busy());
        inventory.frame(&json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": 1}));
        assert!(inventory.busy());
        inventory.frame(&frame(json!({"type": "reset"})));
        assert!(!inventory.busy());
    }
}
