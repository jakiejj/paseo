//! Background tasks: what an agent's session left running outside its turn. Each provider's own
//! source runs behind [`paseo_plugin::BackgroundTasks`] (see [`crate::background`]). The runtime
//! follows a live session through it and lists the `background_tasks` capability when the watch
//! started. Nothing here knows where a provider's tasks come from.

pub(crate) mod worker;
use super::*;
use paseo_plugin::{AdapterLink, Task, TaskSession, TaskSink, TaskWatch};

/// One background task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundTask {
    /// The task id `agent.task.stop` takes.
    pub id: String,
    /// `shell` (a command), `monitor` (a command whose output events reach the agent), or
    /// `other`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_stop: Option<bool>,
    /// What the agent said the task is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The OS process id, when the provider reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// When the task started, ms since the epoch (when the daemon first saw it, if the provider
    /// does not say).
    #[serde(default)]
    pub started_at: i64,
    /// A file the task's output goes to, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

/// `agent.tasks`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundTasks {
    pub tasks: Vec<BackgroundTask>,
    /// Claude sessions run by the SDK worker only: which side decided this session's runtime
    /// safety, and how the Rust and TypeScript decisions compared. Absent for other sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_safety: Option<RuntimeSafetyComparison>,
    /// Claude sessions run by the SDK worker only: how the Rust shadow of this session's
    /// permission decisions compared with the worker's. Absent for other sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<PermissionComparison>,
    /// Claude sessions run by the SDK worker only: how the Rust shadow of the worker's turn and
    /// session recovery decisions compared with TypeScript's, which stay in charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryComparison>,
}

/// Counts of the Rust shadow's permission decisions checked against the TypeScript worker's,
/// which stays authoritative, since the session started. An ask frame compares `bypass`
/// (approved without a prompt), `retained` (a command the session granted covers it), the
/// Paseo `request` and the ACP `prompt`; an answer frame compares the worker's `response`
/// and the SDK `outcome`. A frame can disagree on more than one kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionComparison {
    /// Frames replayed and compared.
    pub compared: u64,
    pub matched: u64,
    pub mismatched: u64,
    pub bypass_mismatches: u64,
    pub retention_mismatches: u64,
    pub request_mismatches: u64,
    pub prompt_mismatches: u64,
    pub response_mismatches: u64,
    pub outcome_mismatches: u64,
    /// Frames that could not be parsed, or answered a request the shadow never saw.
    pub invalid: u64,
}

/// Counts of the Rust shadow's recovery decisions checked against the TypeScript worker's,
/// since the session opened, in total and by kind: `open`, `launch`, `child`, `turn`,
/// `prompt` and `exit`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryComparison {
    pub compared: u64,
    pub matched: u64,
    pub mismatched: u64,
    /// Frames that could not be parsed, so were not compared.
    pub invalid: u64,
    #[serde(default)]
    pub by_kind: std::collections::BTreeMap<String, RecoveryKindCounts>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryKindCounts {
    pub compared: u64,
    pub mismatched: u64,
}

/// Counts of the Rust runtime safety decisions (background inventory, pending wakeup, can stop
/// the runtime) checked against the TypeScript worker's, since the session started. A frame
/// can disagree on more than one kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeSafetyComparison {
    /// The side whose decisions the runtime follows (`[agents] claude_runtime_safety`).
    #[serde(default)]
    pub authority: crate::providers::RuntimeSafetyAuthority,
    /// Frames replayed and compared.
    pub compared: u64,
    pub matched: u64,
    pub mismatched: u64,
    pub can_stop_mismatches: u64,
    pub pending_wakeup_mismatches: u64,
    pub inventory_mismatches: u64,
    /// Frames that could not be parsed, so were not compared.
    pub invalid: u64,
    /// Each listed task's real id, description, command and start time, resolved by Rust from
    /// the frames' labels, against the worker's inventory. Compared on each inventory.
    #[serde(default)]
    pub task_details: DecisionComparison,
    /// Whether the session is idle (no prompt, turn, queued message, open permission or running
    /// subagent), derived by Rust, against the worker's `idle`. Compared on each safety probe.
    #[serde(default)]
    pub idle: DecisionComparison,
    /// Subagent decisions replayed by Rust against the worker's.
    #[serde(default)]
    pub subagents: SubagentComparison,
}

/// Counts of one Rust decision checked against the TypeScript worker's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionComparison {
    /// The side whose decision the runtime follows.
    #[serde(default)]
    pub authority: crate::providers::RuntimeSafetyAuthority,
    pub compared: u64,
    pub matched: u64,
    pub mismatched: u64,
    /// Not compared: Rust lacked an input (an unresolved label, an unparseable frame).
    pub invalid: u64,
}

/// Counts of the Rust subagent decisions checked against the TypeScript worker's, one per frame:
/// child status (declaration and status changes), child history entries, and where a finished
/// task's completion is delivered (the parent or the subagent that started it). A frame can disagree on more than one kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentComparison {
    pub compared: u64,
    pub matched: u64,
    pub mismatched: u64,
    pub status_mismatches: u64,
    pub history_mismatches: u64,
    pub delivery_mismatches: u64,
    /// Frames that could not be parsed, so were not compared.
    pub invalid: u64,
}

/// A live session's watch. Dropping it stops reporting and clears the agent's task list.
pub(crate) struct TaskGuard {
    pub(crate) watch: Arc<dyn TaskWatch>,
    pub(super) worker: Option<Arc<worker::Worker>>,
    alive: Arc<AtomicBool>,
    tx: watch::Sender<Vec<BackgroundTask>>,
    /// Which of the agent's watches this is, and the agent's newest: a replaced session's
    /// guard that drops late must not clear its successor's list.
    generation: u64,
    newest: Arc<AtomicU64>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if self.newest.load(Ordering::SeqCst) != self.generation {
            return;
        }
        self.tx.send_if_modified(|cur| {
            if cur.is_empty() {
                return false;
            }
            cur.clear();
            true
        });
    }
}

/// The adapter connection as a provider's watch sees it.
struct Adapter {
    conn: Arc<Conn>,
    notes: broadcast::Sender<(String, Value)>,
}

#[async_trait]
impl AdapterLink for Adapter {
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.conn
            .request(method, params)
            .await
            .map_err(anyhow::Error::new)
    }

    fn notifications(&self) -> broadcast::Receiver<(String, Value)> {
        self.notes.subscribe()
    }
}

impl Live {
    pub(super) fn worker(&self) -> Option<&worker::Worker> {
        self.tasks.as_ref()?.worker.as_deref()
    }
}

impl AgentRt {
    /// Start following the background tasks of the session just opened. `None` when the
    /// provider reports none for it (the agent then lacks the capability).
    pub(super) async fn start_tasks(
        &self,
        conn: &Arc<Conn>,
        session_id: &str,
        agent: &Agent,
        ws: &Workspace,
        init: &Value,
    ) -> Option<Arc<TaskGuard>> {
        let alive = Arc::new(AtomicBool::new(true));
        let sink = self.task_sink(&agent.id, alive.clone());
        let generation = self.tasks_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let guard = |watch, worker| {
            Arc::new(TaskGuard {
                watch,
                worker,
                alive,
                tx: self.tasks_tx.clone(),
                generation,
                newest: self.tasks_generation.clone(),
            })
        };
        if conn.sdk_worker {
            let cfg: crate::providers::AgentsConfig =
                self.ctx.config.section("agents").unwrap_or_default();
            // The native transport decides both in Rust and has no TypeScript side to follow.
            let native = init["_meta"]["paseo"]["claudeNative"] == 1;
            let owner = |configured| {
                if native {
                    crate::providers::RuntimeSafetyAuthority::Rust
                } else {
                    configured
                }
            };
            let worker = Arc::new(worker::Worker::new(
                conn.clone(),
                &agent.id,
                session_id.into(),
                sink,
                owner(cfg.claude_runtime_safety),
                owner(cfg.claude_task_details),
            ));
            return Some(guard(worker.clone(), Some(worker)));
        }
        let provider = self.providers.tasks(&agent.provider)?;
        let launch = match self.providers.resolve_agent(&agent.provider).await {
            Ok(l) => crate::providers::plugin_launch(&l),
            Err(e) => {
                tracing::warn!(agent = %agent.id, "background tasks: no launch: {e}");
                return None;
            }
        };
        let session = TaskSession {
            session_id: session_id.to_string(),
            cwd: PathBuf::from(&ws.path),
            launch,
            init: init.clone(),
            adapter: Arc::new(Adapter {
                conn: conn.clone(),
                notes: self.adapter_notes.clone(),
            }),
        };
        match provider.watch(session, sink).await {
            Ok(Some(watch)) => Some(guard(watch.into(), None)),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(agent = %agent.id, "background tasks unavailable: {e}");
                None
            }
        }
    }

    /// The sink a watch reports to: converts the provider's tasks, fills in `started_at` for
    /// the ones that do not say, and publishes changes (`agent.tasks`).
    fn task_sink(&self, agent_id: &str, alive: Arc<AtomicBool>) -> TaskSink {
        let tx = self.tasks_tx.clone();
        let ctx = self.ctx.clone();
        let agent_id = agent_id.to_string();
        let seen: Mutex<HashMap<String, i64>> = Mutex::new(HashMap::new());
        Arc::new(move |tasks: Vec<Task>| {
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            let now = now_ms();
            let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            let mut first_seen = HashMap::new();
            let list: Vec<BackgroundTask> = tasks
                .into_iter()
                .map(|t| {
                    let started_at = t
                        .started_at
                        .unwrap_or_else(|| *seen.get(&t.id).unwrap_or(&now));
                    first_seen.insert(t.id.clone(), started_at);
                    BackgroundTask {
                        id: t.id,
                        kind: t.kind,
                        can_stop: t.can_stop,
                        description: t.description,
                        command: t.command,
                        cwd: t.cwd,
                        pid: t.pid,
                        started_at,
                        output_path: t.output_path,
                    }
                })
                .collect();
            *seen = first_seen;
            drop(seen);
            let changed = tx.send_if_modified(|cur| {
                if *cur == list {
                    return false;
                }
                *cur = list.clone();
                true
            });
            if changed {
                ctx.events
                    .emit("agent.tasks", json!({"agent_id": agent_id, "tasks": list}));
            }
        })
    }

    /// Watch the background tasks (the `agent.tasks` topic).
    pub fn tasks_watch(&self) -> watch::Receiver<Vec<BackgroundTask>> {
        self.tasks_tx.subscribe()
    }

    /// The agent's live task watch; errors when the agent lacks the capability.
    async fn task_watch(&self) -> ApiResult<Option<Arc<TaskGuard>>> {
        let st = self.st.lock().await;
        if !st
            .agent
            .capabilities
            .iter()
            .any(|c| c == "background_tasks")
        {
            return Err(ApiError::unsupported(format!(
                "provider {} does not report background tasks",
                st.agent.provider
            )));
        }
        Ok(st.live.as_ref().and_then(|l| l.tasks.clone()))
    }

    /// The agent's background tasks (`agent.tasks`); empty without a live session.
    pub async fn tasks(&self) -> ApiResult<BackgroundTasks> {
        let guard = self.task_watch().await?;
        let worker = guard.as_ref().and_then(|g| g.worker.as_ref());
        Ok(BackgroundTasks {
            tasks: self.tasks_tx.borrow().clone(),
            runtime_safety: worker.map(|w| w.runtime_safety()),
            permissions: worker.map(|w| w.permissions()),
            recovery: worker.map(|w| w.recovery()),
        })
    }

    /// Stop background task `task`, or every one when `None` (`agent.task.stop`).
    pub async fn stop_task(&self, task: Option<&str>) -> ApiResult<()> {
        let guard = self.task_watch().await?;
        let Some(guard) = guard else {
            return match task {
                Some(t) => Err(ApiError::not_found(format!("no background task {t}"))),
                None => Ok(()),
            };
        };
        guard.stop(task).await
    }
}

impl TaskGuard {
    async fn stop(&self, task: Option<&str>) -> ApiResult<()> {
        let ids: Vec<String> = match task {
            Some(id) => vec![id.to_owned()],
            None => self.tx.borrow().iter().map(|t| t.id.clone()).collect(),
        };
        for id in ids {
            if self.newest.load(Ordering::SeqCst) != self.generation {
                return Err(ApiError::conflict("the agent session changed"));
            }
            // A previous stop can refresh the list and change the next task's policy.
            if self
                .tx
                .borrow()
                .iter()
                .any(|t| t.id == id && t.can_stop == Some(false))
            {
                if task.is_some() {
                    return Err(ApiError::unsupported(format!(
                        "only the agent can stop task {id}"
                    )));
                }
                continue;
            }
            if !self.watch.stop(&id).await.map_err(internal)? && task.is_some() {
                return Err(ApiError::not_found(format!("no background task {id}")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    #[async_trait]
    impl TaskWatch for Nothing {
        async fn stop(&self, _id: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    fn task() -> BackgroundTask {
        BackgroundTask {
            id: "bg1".into(),
            kind: "shell".into(),
            can_stop: None,
            description: None,
            command: Some("sleep 1".into()),
            cwd: None,
            pid: None,
            started_at: 1,
            output_path: None,
        }
    }

    fn guard(
        tx: &watch::Sender<Vec<BackgroundTask>>,
        generation: u64,
        newest: &Arc<AtomicU64>,
    ) -> (TaskGuard, Arc<AtomicBool>) {
        let alive = Arc::new(AtomicBool::new(true));
        let g = TaskGuard {
            watch: Arc::new(Nothing),
            worker: None,
            alive: alive.clone(),
            tx: tx.clone(),
            generation,
            newest: newest.clone(),
        };
        (g, alive)
    }

    #[tokio::test]
    async fn task_veto_blocks_one_stop_and_preserves_stoppable_siblings() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Stops(std::sync::Mutex<Vec<String>>);
        #[async_trait]
        impl TaskWatch for Stops {
            async fn stop(&self, id: &str) -> anyhow::Result<bool> {
                paseo_core::lock(&self.0).push(id.to_owned());
                Ok(true)
            }
        }
        let (tx, _rx) = watch::channel(vec![
            BackgroundTask {
                can_stop: Some(false),
                ..task()
            },
            BackgroundTask {
                id: "shell".into(),
                can_stop: Some(true),
                ..task()
            },
        ]);
        let (mut g, _) = guard(&tx, 1, &Arc::new(AtomicU64::new(1)));
        let stops = Arc::new(Stops::default());
        g.watch = stops.clone();
        assert!(g.stop(Some("bg1")).await.is_err());
        g.stop(None).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        g.newest.store(2, Ordering::SeqCst);
        assert!(g.stop(Some("shell")).await.is_err());
        assert_eq!(*paseo_core::lock(&stops.0), ["shell"]);
        Ok(())
    }

    #[test]
    fn dropping_the_watch_clears_the_list() {
        let (tx, rx) = watch::channel(vec![task()]);
        let newest = Arc::new(AtomicU64::new(1));
        let (g, alive) = guard(&tx, 1, &newest);
        assert_eq!(rx.borrow().len(), 1);
        drop(g);
        assert!(rx.borrow().is_empty());
        assert!(!alive.load(Ordering::SeqCst));
    }

    #[test]
    fn a_replaced_watch_dropping_late_keeps_its_successors_list() {
        let (tx, rx) = watch::channel(vec![]);
        let newest = Arc::new(AtomicU64::new(2));
        let (old, old_alive) = guard(&tx, 1, &newest);
        let (_new, _) = guard(&tx, 2, &newest);
        tx.send_replace(vec![task()]);
        drop(old);
        assert_eq!(rx.borrow().len(), 1);
        assert!(!old_alive.load(Ordering::SeqCst));
    }
}
