//! The AIR async task stream is ordered. Consume it directly on the ACP update path so
//! a slow listener cannot miss a terminal event or publish a spawn after its turn ends.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use paseo_plugin::{Task, TaskSession, TaskSink, TaskWatch, async_trait};
use serde_json::{Value, json};

use paseo_provider::acp;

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

    fn session_notification(&self, method: &str, params: &Value, turn_running: bool) {
        if method == "_claude/sdkMessage" {
            let mut state = self.state.lock().expect("Claude task state");
            if state.lifecycle(&params["message"], turn_running) {
                (self.sink)(state.tasks.clone());
            }
        }
    }

    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        {
            let state = self.state.lock().expect("Claude task state");
            let Some(task) = state.tasks.iter().find(|t| t.id == id) else {
                return Ok(false);
            };
            if task.can_stop != Some(true) {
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
    calls: HashMap<String, Call>,
    wakeup: Option<String>,
    firing: bool,
    order: VecDeque<String>,
}

enum Call {
    Shell(String),
    Wakeup { stop: bool },
}

impl State {
    // ScheduleWakeup owns one replaceable loop per live session. A cron fire
    // (schedule_wakeup) or a user turn does not consume that loop.
    fn lifecycle(&mut self, message: &Value, turn_running: bool) -> bool {
        if self.wakeup.is_none()
            || message["type"] != "command_lifecycle"
            || message["state"] != "started"
            || message["wakeup_source"] != "loop_wakeup"
        {
            return false;
        }
        // A fire can precede AIR opening the autonomous turn. Keep the
        // holder busy across the handoff, whichever event arrives first.
        self.firing = true;
        turn_running && self.clear_wakeup()
    }

    fn clear_wakeup(&mut self) -> bool {
        self.firing = false;
        let Some(id) = self.wakeup.take() else {
            return false;
        };
        self.tasks.retain(|task| task.id != id);
        true
    }

    fn tool(&mut self, id: &str, update: &Value) -> bool {
        let meta = &update["_meta"]["claudeCode"];
        let input = &update["rawInput"];
        let wakeup = meta["toolName"] == "ScheduleWakeup" || update["name"] == "ScheduleWakeup";
        let known = matches!(self.calls.get(id), Some(Call::Wakeup { .. }));
        let call = if wakeup || known {
            // AIR reports the final rawInput once, often separately from
            // the tool's name and status. noop only controls output grouping.
            if meta["parentToolUseId"].is_string() {
                return false;
            }
            (!known || input.is_object()).then(|| Call::Wakeup {
                stop: input["stop"] == true,
            })
        } else {
            input["command"].as_str().map(|cmd| Call::Shell(cmd.into()))
        };
        if let Some(call) = call {
            if self.calls.insert(id.into(), call).is_none() {
                self.order.push_back(id.into());
            }
            if self.order.len() > super::MAX_CALLS
                && let Some(old) = self.order.pop_front()
            {
                self.calls.remove(&old);
            }
        }
        if !matches!(update["status"].as_str(), Some("completed" | "failed")) {
            return false;
        }
        let Some(Call::Wakeup { stop }) = self.calls.get(id) else {
            return false;
        };
        let stop = *stop;
        self.calls.remove(id);
        if update["status"] != "completed" {
            return false;
        }
        let cleared = self.clear_wakeup();
        if stop {
            return cleared;
        }
        let id = format!("wakeup:{id}");
        self.wakeup = Some(id.clone());
        self.tasks.push(Task {
            id,
            kind: "other".into(),
            description: Some("Scheduled wakeup".into()),
            can_stop: Some(false),
            ..Task::default()
        });
        true
    }

    fn apply(&mut self, update: &Value) -> bool {
        let call = update["toolCallId"].as_str();
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        if matches!(kind, "tool_call" | "tool_call_update")
            && let Some(call) = call
        {
            return self.tool(call, update);
        }
        let Some(id) = update["asyncTaskId"].as_str() else {
            return false;
        };
        if kind == acp::ASYNC_TASK_STATE && acp::async_task_ended(&update["state"]) {
            let n = self.tasks.len();
            self.tasks.retain(|task| task.id != id);
            return self.tasks.len() != n;
        }
        if kind == acp::ASYNC_TASK_SPAWNED {
            let task_kind = match update["taskType"].as_str() {
                Some(acp::ASYNC_TASK_TURN) => return self.firing && self.clear_wakeup(),
                Some("local_agent") | None => return false,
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
        }
        let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) else {
            return false;
        };
        if kind == acp::ASYNC_TASK_SPAWNED {
            task.can_stop = Some(task.kind == "shell" && update["canStop"] == true);
        }
        if let Some(description) = update["description"]
            .as_str()
            .or_else(|| update["name"].as_str())
        {
            task.description = Some(description.into());
        }
        if let Some(path) = update["outputFilePath"].as_str() {
            task.output_path = Some(path.into());
        }
        if let Some(Call::Shell(command)) = call.and_then(|id| self.calls.get(id)) {
            task.command = Some(command.clone());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(id: &str) -> Value {
        json!({"sessionUpdate":"tool_call_update","toolCallId":id,
            "_meta":{"claudeCode":{"toolName":"ScheduleWakeup"}},
            "rawInput":{"delaySeconds":270,"noop":true},"status":"completed"})
    }

    #[test]
    fn claude_provider_parity_wakeups() {
        let mut state = State::default();
        let mut cases = include_str!("../../../tests/fixtures/claude-wakeups.jsonl").lines();
        let mut check =
            |state: &State| {
                let case: Value =
                    serde_json::from_str(cases.next().expect("recorded state")).unwrap();
                let mut actual: Vec<_> = state.tasks.iter().map(|task|
                json!({"id":task.id,"kind":task.kind,"description":task.description})).collect();
                actual.sort_by_key(|t| t["id"].as_str().unwrap().to_string());
                assert_eq!(json!(actual), case["expected"]);
            };
        assert!(state.apply(&schedule("one")));
        check(&state);
        state.apply(&json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"bash1","taskType":"shell","description":"Wait","canStop":true}));
        check(&state);
        assert!(state.apply(&schedule("two")));
        check(&state);
        let started =
            json!({"type":"command_lifecycle","state":"started","wakeup_source":"loop_wakeup"});
        assert!(!state.lifecycle(&started, false));
        assert_eq!(state.tasks.len(), 2);
        assert!(state.apply(
            &json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"turn","taskType":"turn"})
        ));
        check(&state);
        assert!(cases.next().is_none());
    }

    #[test]
    fn only_a_confirmed_loop_fire_or_stop_consumes_the_wakeup() {
        let mut state = State::default();
        let mut schedule = schedule("one");
        schedule["status"] = json!("pending");
        assert!(!state.apply(&schedule));
        assert!(state.tasks.is_empty());
        assert!(state.apply(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"one","status":"completed"})
        ));
        assert!(!state.lifecycle(&json!({"type":"command_lifecycle","state":"started","wakeup_source":"schedule_wakeup"}),true));
        assert!(!state.apply(
            &json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"turn","taskType":"turn"})
        ));
        schedule["rawInput"] = json!({"stop":true});
        schedule["toolCallId"] = json!("failed");
        schedule["status"] = json!("failed");
        assert!(!state.apply(&schedule));
        assert_eq!(state.tasks[0].id, "wakeup:one");
        schedule["toolCallId"] = json!("stop");
        schedule["status"] = json!("pending");
        assert!(!state.apply(&schedule));
        assert!(state.apply(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"stop","status":"completed"})
        ));
        assert!(state.tasks.is_empty());
    }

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
            for task in &state.tasks {
                assert_eq!(task.can_stop, Some(task.id == "bash1"));
            }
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
