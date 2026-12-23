//! The Claude SDK worker sends runtime safety frames (SDK messages reduced
//! to opaque labels, each with TypeScript's decision, and the real value of
//! each new label) and inventory snapshots (real task fields, subagents and
//! whether the session is idle). With `[agents] claude_runtime_safety =
//! "rust"` the runtime follows Rust's decision from the frames. With
//! `[agents] claude_task_details = "rust"` each task's real fields are
//! resolved from the frames too, and compared with the snapshot's; with
//! `typescript` they come from the snapshot by the task's label. With
//! `claude_runtime_safety = "typescript"` the runtime follows the snapshot.
//!
//! The worker asks for child decisions before routing. Permissions, recovery
//! and idleness remain comparisons only.

mod children;
mod idle;
mod permissions;
mod recovery;
pub(crate) mod safety;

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
    /// The worker's safety probe sent it, so `idle` describes the session
    /// rather than a hold until the next probe.
    #[serde(default)]
    probed: bool,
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
    recovery: Mutex<recovery::Recovery>,
}

/// Both sides' state and the rule for which one decides.
struct Inventory {
    authority: RuntimeSafetyAuthority,
    snapshot: Snapshot,
    decisions: safety::Decisions,
    details: DecisionComparison,
    activity: idle::Activity,
    children: children::Children,
}

/// Start times from the two sides' clocks differ by the time between the
/// frame and the snapshot.
const START_TOLERANCE_MS: i64 = 2_000;

impl Inventory {
    fn new(authority: RuntimeSafetyAuthority, details: RuntimeSafetyAuthority) -> Self {
        Self {
            authority,
            snapshot: Snapshot {
                tasks: vec![],
                subagents: vec![],
                can_stop_runtime: false,
                idle: Some(false),
                probed: false,
            },
            decisions: safety::Decisions::new(authority),
            details: DecisionComparison {
                authority: details,
                ..Default::default()
            },
            activity: idle::Activity::new(),
            children: children::Children::default(),
        }
    }

    fn rust_details(&self) -> bool {
        self.details.authority == RuntimeSafetyAuthority::Rust
    }

    /// Compares each task's real fields, as Rust resolved them, with the
    /// snapshot's, and Rust's idle with a probed snapshot's.
    fn compare_snapshot(&mut self) {
        if self.snapshot.probed
            && let Some(idle) = self.snapshot.idle
        {
            let running = self.children.running();
            self.activity.compare(idle, running);
        }
        let mut compared = false;
        let mut agreed = true;
        for item in self.decisions.inventory() {
            let Some(real) = self.real(item) else {
                continue;
            };
            compared = true;
            let Some(d) = self.decisions.detail(item) else {
                self.details.invalid += 1;
                continue;
            };
            let started = match (d.started_at, real.started_at) {
                (Some(rust), Some(ts)) => (rust - ts).abs() <= START_TOLERANCE_MS,
                _ => true,
            };
            if d.id != real.id
                || d.description != real.description
                || d.command != real.command
                || !started
            {
                agreed = false;
                // Ids only: descriptions and commands stay out of the log.
                tracing::warn!(
                    rust_id = %d.id,
                    typescript_id = %real.id,
                    description_differs = d.description != real.description,
                    command_differs = d.command != real.command,
                    rust_started_at = ?d.started_at,
                    typescript_started_at = ?real.started_at,
                    "Claude task details: Rust and TypeScript disagree"
                );
            }
        }
        if compared {
            self.details.compared += 1;
            if agreed {
                self.details.matched += 1;
            } else {
                self.details.mismatched += 1;
            }
        }
    }

    fn counts(&self) -> RuntimeSafetyComparison {
        RuntimeSafetyComparison {
            task_details: self.details.clone(),
            idle: self.activity.counts(),
            subagents: self.children.counts(),
            ..self.decisions.counts()
        }
    }

    fn rust_decides(&self) -> bool {
        self.authority == RuntimeSafetyAuthority::Rust && self.snapshot.idle.is_some()
    }

    /// The task list after a safety frame, when Rust's inventory changed and
    /// the last snapshot already has every task's fields. Otherwise the
    /// snapshot the worker sends next carries the change.
    fn frame(&mut self, update: &Value) -> Option<Vec<Task>> {
        if update["input"]["type"] == "reset" {
            self.activity.process_restarted();
        }
        let changed = self.decisions.compare(update);
        let ready = self.decisions.inventory().iter().all(|item| {
            self.real(item).is_some()
                || (self.rust_details() && self.decisions.detail(item).is_some())
        });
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
            .map(|item| match (self.resolved(item), self.real(item)) {
                (Some(d), real) => Task {
                    id: d.id,
                    kind: item.kind.clone(),
                    description: d.description,
                    command: d.command,
                    started_at: d.started_at.or(real.and_then(|r| r.started_at)),
                    can_stop: Some(item.can_stop),
                    ..Task::default()
                },
                (None, Some(real)) => Task {
                    kind: item.kind.clone(),
                    can_stop: Some(item.can_stop),
                    ..Task::from(real.clone())
                },
                // TypeScript does not list it, so its fields are unknown and
                // it cannot be stopped from here. It still holds the runtime.
                (None, None) => Task {
                    id: item.id.clone(),
                    kind: item.kind.clone(),
                    can_stop: Some(false),
                    ..Task::default()
                },
            })
            .collect()
    }

    /// Rust's own fields for the item, when it supplies them.
    fn resolved(&self, item: &safety::Item) -> Option<safety::Detail> {
        self.rust_details()
            .then(|| self.decisions.detail(item))
            .flatten()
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
        details: RuntimeSafetyAuthority,
    ) -> Self {
        Self {
            conn,
            agent_id: agent_id.into(),
            session_id,
            sink,
            inventory: Mutex::new(Inventory::new(authority, details)),
            permissions: Mutex::default(),
            recovery: Mutex::default(),
        }
    }

    pub(in crate::runtime) fn child_decision(&self, input: &Value) -> Option<Value> {
        paseo_core::lock(&self.inventory).children.preview(input)
    }

    /// The recovery frames the worker recorded while the session opened.
    pub(in crate::runtime) fn opened(&self, frames: &Value) {
        let mut recovery = paseo_core::lock(&self.recovery);
        // COMPAT(claude-worker-recovery): workers before the recovery shadow send none;
        // remove after 2027-03-01.
        for frame in frames.as_array().into_iter().flatten() {
            recovery.compare(frame);
        }
    }

    pub(in crate::runtime) fn replace(&self, update: &Value) -> serde_json::Result<()> {
        let snapshot: Snapshot = serde_json::from_value(update.clone())?;
        let tasks = {
            let mut inventory = paseo_core::lock(&self.inventory);
            inventory.snapshot = snapshot;
            inventory.compare_snapshot();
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
        paseo_core::lock(&self.inventory).counts()
    }

    pub(super) fn permissions(&self) -> PermissionComparison {
        paseo_core::lock(&self.permissions).counts()
    }

    pub(super) fn recovery(&self) -> RecoveryComparison {
        paseo_core::lock(&self.recovery).counts()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let inventory = paseo_core::lock(&self.inventory);
        let c = inventory.counts();
        let (d, i, s) = (&c.task_details, &c.idle, &c.subagents);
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
            task_details_authority = ?d.authority,
            task_details_compared = d.compared,
            task_details_matched = d.matched,
            task_details_mismatched = d.mismatched,
            task_details_invalid = d.invalid,
            idle_compared = i.compared,
            idle_matched = i.matched,
            idle_mismatched = i.mismatched,
            idle_invalid = i.invalid,
            subagents_routed_rust = inventory.children.routed,
            subagents_fallbacks = inventory.children.fallbacks,
            subagents_compared = s.compared,
            subagents_matched = s.matched,
            subagents_mismatched = s.mismatched,
            subagents_status_mismatches = s.status_mismatches,
            subagents_history_mismatches = s.history_mismatches,
            subagents_delivery_mismatches = s.delivery_mismatches,
            subagents_invalid = s.invalid,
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
        let r = paseo_core::lock(&self.recovery).counts();
        let mismatches: Vec<String> = r
            .by_kind
            .iter()
            .map(|(kind, k)| format!("{kind}={}/{}", k.mismatched, k.compared))
            .collect();
        tracing::info!(
            agent = %self.agent_id,
            session = %self.session_id,
            compared = r.compared,
            matched = r.matched,
            mismatched = r.mismatched,
            invalid = r.invalid,
            by_kind = %mismatches.join(" "),
            "Claude recovery summary"
        );
    }
}

#[async_trait]
impl TaskWatch for Worker {
    fn session_update(&self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("paseo_claude_permission") => {
                return paseo_core::lock(&self.permissions).compare(update);
            }
            Some("paseo_claude_runtime_safety") => {
                let tasks = paseo_core::lock(&self.inventory).frame(update);
                if let Some(tasks) = tasks {
                    (self.sink)(tasks);
                }
                return;
            }
            Some("paseo_claude_activity") => {
                return paseo_core::lock(&self.inventory).activity.apply(update);
            }
            Some("paseo_claude_subagents") => {
                return paseo_core::lock(&self.inventory).children.compare(update);
            }
            Some("paseo_claude_recovery") => {
                return paseo_core::lock(&self.recovery).compare(update);
            }
            _ => {}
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
        let mut inventory = Inventory::new(authority, RuntimeSafetyAuthority::Typescript);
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
        let mut inventory = Inventory::new(
            RuntimeSafetyAuthority::Rust,
            RuntimeSafetyAuthority::Typescript,
        );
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
        let mut inventory = Inventory::new(
            RuntimeSafetyAuthority::Rust,
            RuntimeSafetyAuthority::Typescript,
        );
        inventory.snapshot = snapshot(json!([]), true, Some(true));
        assert!(!inventory.busy());
        inventory.frame(&json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": 1}));
        assert!(inventory.busy());
        inventory.frame(&frame(json!({"type": "reset"})));
        assert!(!inventory.busy());
    }

    fn labelled(input: Value, at: i64, labels: Value) -> Value {
        let mut update = frame(input);
        update["at"] = json!(at);
        update["labels"] = labels;
        update
    }

    #[test]
    fn rust_resolves_task_details_and_counts_them_against_the_worker() {
        let mut inventory =
            Inventory::new(RuntimeSafetyAuthority::Rust, RuntimeSafetyAuthority::Rust);
        inventory.frame(&frame(json!({"type": "prompt_sent"})));
        inventory.frame(&labelled(
            json!({"type": "tools", "tools": [{"name": "Bash", "id": "v2",
                "input": {"command": "v3", "description": " v4 "}}]}),
            90,
            json!({"v2": "toolu_1", "v3": "sleep 9", "v4": "nap"}),
        ));
        inventory.frame(&labelled(
            json!({"type": "started", "taskId": "v1", "toolId": "v2"}),
            95,
            json!({"v1": "bash-1"}),
        ));
        // No snapshot lists it yet; Rust's labels already name it.
        let tasks = inventory
            .frame(&labelled(
                json!({"type": "tasks", "tasks": [{"task_id": "v1", "task_type": "local_bash"}]}),
                100,
                json!({}),
            ))
            .expect("Rust lists the task without waiting for the snapshot");
        let task = &tasks[0];
        assert_eq!(
            (
                task.id.as_str(),
                task.command.as_deref(),
                task.description.as_deref(),
                task.started_at,
                task.can_stop
            ),
            (
                "bash-1",
                Some("sleep 9"),
                Some("nap"),
                Some(100),
                Some(true)
            )
        );
        let real = json!([{"id": "bash-1", "safetyId": "v1", "kind": "shell", "command": "sleep 9",
            "description": "nap", "canStop": true, "startedAt": 101}]);
        inventory.snapshot = snapshot(real, false, Some(true));
        inventory.compare_snapshot();
        let other = json!([{"id": "bash-1", "safetyId": "v1", "kind": "shell", "command": "sleep 1",
            "description": "nap", "canStop": true, "startedAt": 101}]);
        inventory.snapshot = snapshot(other, false, Some(true));
        inventory.compare_snapshot();
        // TypeScript's fields are not used while Rust supplies them.
        assert_eq!(inventory.tasks()[0].command.as_deref(), Some("sleep 9"));
        let c = inventory.counts().task_details;
        assert_eq!(
            (c.authority, c.compared, c.matched, c.mismatched),
            (RuntimeSafetyAuthority::Rust, 2, 1, 1)
        );
    }

    #[test]
    fn idle_is_compared_on_probes_with_rust_subagents() {
        let mut inventory =
            Inventory::new(RuntimeSafetyAuthority::Rust, RuntimeSafetyAuthority::Rust);
        let probe = |inventory: &mut Inventory, idle: bool, probed: bool| {
            inventory.snapshot = snapshot(json!([]), idle, Some(idle));
            inventory.snapshot.probed = probed;
            inventory.compare_snapshot();
        };
        probe(&mut inventory, true, true);
        // A hold is not a probe.
        probe(&mut inventory, false, false);
        inventory
            .children
            .compare(&json!({"inputs": [{"type": "message", "kind": "system",
            "system": {"subtype": "task_started", "taskId": "t1", "toolId": "c1",
            "taskType": "local_agent", "skipTranscript": false}}],
            "expected": [{"kind": "declared", "id": "c1", "toolCallId": "c1"}]}));
        // The running child keeps the session busy for Rust; TypeScript agrees.
        probe(&mut inventory, false, true);
        inventory
            .activity
            .apply(&json!({"input": {"type": "prompt", "active": true}}));
        probe(&mut inventory, true, true);
        let c = inventory.counts();
        assert_eq!(
            (c.idle.compared, c.idle.matched, c.idle.mismatched),
            (3, 2, 1)
        );
        assert_eq!((c.subagents.compared, c.subagents.matched), (1, 1));
        assert_eq!(c.idle.authority, RuntimeSafetyAuthority::Typescript);
    }
}
