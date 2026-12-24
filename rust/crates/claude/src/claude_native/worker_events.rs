//! Port of `ClaudeWorkerEvents` (rs-worker-events.ts), except the timeline rows
//! (`timeline.rs`): the inventory the runtime reads, Claude's own turns as async
//! tasks, and when each is sent. Pure: frames go to `sent`, in order.

use serde_json::{Value, json};

/// `AgentStreamEvent` (agent-sdk-types.ts) as far as the worker acts on it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Event {
    /// A session update an area module already mapped: timeline, usage, metrics, mode.
    Update(Value),
    /// `background_work`: the background tasks, without `startedAt`.
    Tasks(Vec<Value>),
    /// `provider_subagent`: the subagents the inventory lists now.
    Subagents(Vec<Value>),
    TurnStarted,
    TurnCompleted,
    TurnFailed {
        error: String,
        code: Option<String>,
    },
    TurnCanceled,
    /// An event the worker sends nothing for. It still leads to a safety probe.
    Unseen,
}

impl Event {
    /// Port of `isTerminalTurnEvent` (agent.ts).
    pub(super) fn terminal(&self) -> bool {
        self.end_state().is_some()
    }

    /// `TURN_END_STATE`.
    fn end_state(&self) -> Option<&'static str> {
        match self {
            Event::TurnCompleted => Some("completed"),
            Event::TurnFailed { .. } => Some("failed"),
            Event::TurnCanceled => Some("stopped"),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct WorkerEvents {
    /// The session updates to send.
    pub(super) sent: Vec<Value>,
    foreground: bool,
    /// The turn the runtime can steer.
    turn_id: Option<String>,
    autonomous_id: Option<String>,
    can_stop: Option<bool>,
    idle: Option<bool>,
    tasks: Vec<Value>,
    subagents: Vec<Value>,
}

impl WorkerEvents {
    pub(super) fn set_foreground(&mut self, foreground: bool) {
        self.foreground = foreground;
    }

    /// The subagents a resumed session's history holds, listed without an update.
    pub(super) fn restore(&mut self, subagents: Vec<Value>) {
        self.subagents = subagents;
    }

    pub(super) fn active_turn(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }

    /// Whether the listed task `id` can be stopped.
    pub(super) fn can_stop_task(&self, id: &str) -> bool {
        self.tasks
            .iter()
            .any(|t| t["id"] == id && t["canStop"] == true)
    }

    pub(super) fn set_can_stop(&mut self, safe: bool, idle: bool) {
        // The worker probes after every event, including incremental text chunks.
        if self.can_stop == Some(safe) && self.idle == Some(idle) {
            return;
        }
        self.can_stop = Some(safe);
        self.idle = Some(idle);
        self.publish();
    }

    /// Hold the runtime until the next probe.
    fn hold(&mut self) {
        self.can_stop = Some(false);
        self.idle = Some(false);
    }

    pub(super) fn inventory(&self) -> Value {
        let idle = self.idle == Some(true)
            && self.autonomous_id.is_none()
            && !self.subagents.iter().any(|s| s["status"] == "running");
        json!({
            "sessionUpdate": "paseo_background_tasks",
            "tasks": self.tasks,
            "subagents": self.subagents,
            "canStopRuntime": idle && self.can_stop == Some(true) && self.tasks.is_empty(),
            "idle": idle,
        })
    }

    fn publish(&mut self) {
        let inventory = self.inventory();
        self.sent.push(inventory);
    }

    /// Port of `observe`. `turn` is the turn the event belongs to.
    pub(super) fn observe(&mut self, event: Event, turn: Option<&str>, now: i64) {
        match event {
            Event::Update(update) => self.sent.push(update),
            Event::Tasks(items) => self.replace_tasks(items, now),
            Event::Subagents(list) => {
                self.subagents = list;
                self.hold();
                self.publish();
            }
            Event::TurnStarted => {
                self.turn_id = turn.map(String::from);
                self.hold();
                if !self.foreground && self.autonomous_id.is_none() {
                    let id = turn.unwrap_or_default().to_string();
                    self.sent.push(json!({
                        "sessionUpdate": "async_task_spawned",
                        "asyncTaskId": id,
                        "name": "Claude is working",
                        "taskType": "turn",
                        "showInTranscript": false,
                    }));
                    self.autonomous_id = Some(id);
                }
            }
            Event::TurnCompleted | Event::TurnFailed { .. } | Event::TurnCanceled => {
                self.finish_turn(&event, turn)
            }
            Event::Unseen => {}
        }
    }

    fn replace_tasks(&mut self, items: Vec<Value>, now: i64) {
        let next = items
            .into_iter()
            .map(|mut item| {
                let known = self.tasks.iter().find(|t| t["id"] == item["id"]);
                item["startedAt"] = known.map_or(json!(now), |t| t["startedAt"].clone());
                item
            })
            .collect();
        // A completion may already have queued another autonomous turn. The safety
        // probe after this must confirm whether release is allowed.
        self.hold();
        self.tasks = next;
        self.publish();
    }

    fn finish_turn(&mut self, event: &Event, turn: Option<&str>) {
        // Match AgentManager.applyActiveTurnTerminal before applying any side effects.
        // A turn of Claude's own can end behind a prompt that was sent meanwhile.
        let autonomous = turn.is_some() && self.autonomous_id.as_deref() == turn;
        let active = turn.is_none() || self.turn_id.is_none() || turn == self.turn_id.as_deref();
        if !autonomous && !active {
            return;
        }
        if active {
            self.turn_id = None;
        }
        // Foreground prompts end through the RPC result. Send the complete inventory first
        // for both paths, before the runtime is free to consider releasing the process.
        self.hold();
        self.publish();
        if autonomous && let Some(id) = self.autonomous_id.take() {
            self.sent.push(json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": id,
                "state": event.end_state(),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(events: &mut WorkerEvents) -> Vec<String> {
        std::mem::take(&mut events.sent)
            .iter()
            .map(|u| match u["sessionUpdate"].as_str() {
                Some("paseo_background_tasks") => {
                    format!("idle={} stop={}", u["idle"], u["canStopRuntime"])
                }
                Some("async_task_state_update") => format!("ended {}", u["state"]),
                other => other.unwrap_or_default().into(),
            })
            .collect()
    }

    // rs-worker-events.test.ts.
    #[test]
    fn an_autonomous_turn_holds_the_runtime_until_a_probe() {
        let mut e = WorkerEvents::default();
        e.set_can_stop(true, true);
        e.observe(Event::TurnStarted, Some("a1"), 0);
        e.set_can_stop(false, false);
        e.observe(Event::TurnCompleted, Some("a1"), 0);
        e.set_can_stop(true, true);
        assert_eq!(
            kinds(&mut e),
            [
                "idle=true stop=true",
                "async_task_spawned",
                "idle=false stop=false",
                "ended \"completed\"",
                "idle=true stop=true",
            ]
        );
    }

    #[test]
    fn a_stale_terminal_does_not_end_the_current_turn() {
        let mut e = WorkerEvents::default();
        e.set_foreground(true);
        e.observe(Event::TurnStarted, Some("f2"), 0);
        e.observe(Event::TurnCanceled, Some("f1"), 0);
        assert_eq!(e.active_turn(), Some("f2"));
        e.observe(Event::TurnCanceled, Some("f2"), 0);
        assert_eq!(e.active_turn(), None);
    }

    #[test]
    fn a_wake_up_ends_behind_a_prompt_sent_meanwhile() {
        let mut e = WorkerEvents::default();
        e.observe(Event::TurnStarted, Some("a1"), 0);
        e.set_foreground(true);
        e.observe(Event::TurnStarted, Some("f1"), 0);
        e.observe(Event::TurnCompleted, Some("a1"), 0);
        assert_eq!(e.active_turn(), Some("f1"));
        e.observe(Event::TurnCompleted, Some("f1"), 0);
        e.set_foreground(false);
        e.set_can_stop(true, true);
        assert_eq!(
            kinds(&mut e),
            [
                "async_task_spawned",
                "idle=false stop=false",
                "ended \"completed\"",
                "idle=false stop=false",
                "idle=true stop=true",
            ]
        );
    }

    #[test]
    fn tasks_and_running_subagents_veto_a_stop() {
        let mut e = WorkerEvents::default();
        e.observe(
            Event::Tasks(vec![json!({"id": "t", "canStop": true})]),
            None,
            5,
        );
        e.observe(
            Event::Tasks(vec![json!({"id": "t", "canStop": true})]),
            None,
            9,
        );
        e.set_can_stop(true, true);
        assert_eq!(e.inventory()["tasks"][0]["startedAt"], 5);
        assert_eq!(e.inventory()["canStopRuntime"], false);
        assert!(e.can_stop_task("t") && !e.can_stop_task("u"));
        e.observe(
            Event::Subagents(vec![json!({"status": "running"})]),
            None,
            9,
        );
        e.set_can_stop(true, true);
        assert_eq!(e.inventory()["idle"], false);
    }
}
