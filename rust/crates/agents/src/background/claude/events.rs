//! The AIR async task stream is ordered. Consume it directly on the ACP update path so
//! a slow listener cannot miss a terminal event or publish a spawn after its turn ends.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use paseo_plugin::{Task, TaskSession, TaskSink, TaskWatch, async_trait};
use serde_json::{Value, json};

use crate::acp;

pub(super) struct Events {
    session: TaskSession,
    sink: TaskSink,
    state: Mutex<State>,
}

impl Events {
    pub(super) fn new(session: TaskSession, sink: TaskSink) -> Self {
        sink(Vec::new());
        Self {
            session,
            sink,
            state: Mutex::default(),
        }
    }
}

#[async_trait]
impl TaskWatch for Events {
    fn session_update(&self, update: &Value) {
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some(
                "tool_call"
                    | "tool_call_update"
                    | acp::ASYNC_TASK_SPAWNED
                    | acp::ASYNC_TASK_STATE
                    | "async_task_progress"
            )
        ) {
            return;
        }
        let mut state = self.state.lock().expect("Claude task state");
        if state.apply(update) {
            (self.sink)(state.tasks.clone());
        }
    }

    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        {
            let state = self.state.lock().expect("Claude task state");
            let Some(task) = state.tasks.iter().find(|t| t.id == id) else {
                return Ok(false);
            };
            if task.kind != "shell" || !state.stoppable.contains(id) {
                anyhow::bail!("only the agent can stop task {id}");
            }
        }
        self.session
            .adapter
            .request(
                "_session/async_task/stop",
                json!({
                    "sessionId": self.session.session_id, "asyncTaskId": id
                }),
            )
            .await?;
        // The adapter emits a terminal event, even when the stop wins the race with
        // task_notification. Never remove a task on the strength of a request alone.
        Ok(true)
    }
}

#[derive(Default)]
struct State {
    tasks: Vec<Task>,
    stoppable: HashSet<String>,
    commands: HashMap<String, String>,
    order: VecDeque<String>,
}

impl State {
    fn apply(&mut self, update: &Value) -> bool {
        let call = update["toolCallId"].as_str();
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        // The call can be backgrounded later, without run_in_background in its input.
        if matches!(kind, "tool_call" | "tool_call_update")
            && let Some(call) = call
            && let Some(command) = update["rawInput"]["command"].as_str()
        {
            if self.commands.insert(call.into(), command.into()).is_none() {
                self.order.push_back(call.into());
            }
            if self.order.len() > super::MAX_CALLS
                && let Some(old) = self.order.pop_front()
            {
                self.commands.remove(&old);
            }
            return false;
        }
        let Some(id) = update["asyncTaskId"].as_str() else {
            return false;
        };
        if kind == acp::ASYNC_TASK_STATE && acp::async_task_ended(&update["state"]) {
            self.stoppable.remove(id);
            let n = self.tasks.len();
            self.tasks.retain(|task| task.id != id);
            return self.tasks.len() != n;
        }
        if kind == acp::ASYNC_TASK_SPAWNED {
            let task_kind = match update["taskType"].as_str() {
                Some(acp::ASYNC_TASK_TURN | "local_agent") | None => return false,
                Some("shell") => "shell",
                // 0.113.0 calls both MCP and Monitor "monitor". Only Monitor
                // sets the adapter's monitor flag, which suppresses canStop.
                Some("monitor") if update["canStop"] != true => "monitor",
                // TS tracks workflows as subagents. Until RS has workflow cards
                // they belong in the live task count, including during a refresh.
                _ => "other",
            };
            if !self.tasks.iter().any(|t| t.id == id) {
                self.tasks.push(Task {
                    id: id.into(),
                    kind: task_kind.into(),
                    ..Task::default()
                });
            }
            if update["canStop"] == true {
                self.stoppable.insert(id.into());
            }
        }
        let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) else {
            return false;
        };
        if let Some(description) = update["description"]
            .as_str()
            .or_else(|| update["name"].as_str())
        {
            task.description = Some(description.into());
        }
        if let Some(path) = update["outputFilePath"].as_str() {
            task.output_path = Some(path.into());
        }
        if let Some(command) = call.and_then(|id| self.commands.get(id)) {
            task.command = Some(command.clone());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same scenario as the transcript reducer. In claude-agent-acp 0.113.0,
    /// a background MCP call arrives as a stoppable monitor.
    #[test]
    fn claude_provider_parity_events() {
        let cases = include_str!("../../../tests/fixtures/claude-background.jsonl");
        let updates = [
            json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"bash1","taskType":"shell","description":"Wait","canStop":true}),
            json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"mcp1","taskType":"monitor","description":"example/read","canStop":true}),
            json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"bash1","state":"completed"}),
            json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"mcp1","state":"completed"}),
        ];
        assert_eq!(cases.lines().count(), updates.len());
        let mut state = State::default();
        for (line, update) in cases.lines().zip(updates) {
            let case: Value = serde_json::from_str(line).expect("recorded tasks");
            state.apply(&update);
            let actual: Vec<_> = state
                .tasks
                .iter()
                .map(|task| json!({"id":task.id,"kind":task.kind,"description":task.description}))
                .collect();
            assert_eq!(json!(actual), case["expected"], "{update}");
        }
    }

    // claude-agent-acp 0.113.0. The path comes later, and the Bash call itself
    // completes before the task finishes.
    #[test]
    fn shell_lives_from_spawn_to_terminal_state() {
        let mut state = State::default();
        let mut send = |u| {
            state.apply(&u);
            state.tasks.clone()
        };
        send(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"bash","rawInput":{"command":"sleep 6"}}),
        );
        let tasks = send(
            json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"b","taskType":"shell","toolCallId":"bash","description":"Wait","canStop":true}),
        );
        assert_eq!(tasks[0].command.as_deref(), Some("sleep 6"));
        send(
            json!({"sessionUpdate":"async_task_progress","asyncTaskId":"b","outputFilePath":"/tmp/b.output"}),
        );
        let tasks = send(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"bash","status":"completed"}),
        );
        assert_eq!(tasks[0].output_path.as_deref(), Some("/tmp/b.output"));
        assert_eq!(
            send(
                json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"turn","taskType":"turn"})
            ),
            tasks
        );
        assert!(send(json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"b","state":"completed"})).is_empty());
        assert!(
            send(
                json!({"sessionUpdate":"async_task_progress","asyncTaskId":"b","toolCallId":"bash"})
            )
            .is_empty()
        );
    }
}
