//! Rust implementation of the Claude worker's subagent decisions: each child's
//! declaration and status, the entries its history gains, and whether a
//! finished task's completion is delivered to the parent or to the subagent
//! that started it. Port of `subagents/live-source.ts` and
//! `sidechain-tracker.ts`, fed the inputs `rs-subagents.ts` records with the
//! worker's decisions. The worker requests a decision before routing and sends its own answer afterwards.
//! Presentation (model, effort and usage subtitles) and workflow results read
//! from output files are not compared.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;

use super::super::SubagentComparison;

#[derive(Deserialize)]
struct Frame {
    inputs: Vec<Input>,
    expected: Vec<Decision>,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Input {
    Message {
        kind: String,
        #[serde(default)]
        parent: Option<String>,
        #[serde(default)]
        system: Option<TaskMessage>,
        #[serde(default)]
        blocks: Vec<Block>,
    },
    CancelForeground,
    FailRunning,
    Reset,
    Clear,
    FinishAll,
    Restore {
        subagents: Vec<Restored>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Restored {
    task_id: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(
    tag = "subtype",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum TaskMessage {
    #[serde(rename = "task_started")]
    Started {
        task_id: String,
        tool_id: Option<String>,
        task_type: Option<String>,
        subagent_type: Option<String>,
        prompt: Option<String>,
        description: Option<String>,
        skip_transcript: bool,
        backgrounded: Option<bool>,
    },
    #[serde(rename = "task_updated")]
    Updated {
        task_id: String,
        status: Option<String>,
        backgrounded: Option<bool>,
    },
    #[serde(rename = "task_notification")]
    Notification {
        task_id: String,
        tool_id: Option<String>,
        status: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", rename_all_fields = "camelCase")]
enum Block {
    Text {
        text: Option<String>,
    },
    Thinking {
        text: Option<String>,
    },
    Tool {
        kind: String,
        id: Option<String>,
        name: String,
        input: bool,
        named: Option<String>,
        handback: Option<Handback>,
    },
    Result {
        kind: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        error: bool,
    },
    Start {
        id: Option<String>,
        name: String,
        input: bool,
        index: i64,
    },
    Progress {
        id: Option<String>,
        name: Option<String>,
    },
}

#[derive(Deserialize)]
struct Handback {
    report: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Decision {
    Declared {
        id: String,
        title: Option<String>,
        description: Option<String>,
        tool_call_id: Option<String>,
        parent_subagent_id: Option<String>,
    },
    Status {
        id: String,
        status: String,
    },
    Timeline {
        id: String,
        item: Entry,
    },
    Delivery {
        task_id: String,
        owner: Option<String>,
    },
}

#[derive(Clone, Debug, serde::Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Entry {
    UserMessage {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        status: String,
    },
    #[serde(other)]
    Other,
}

const RUNNING: &str = "running";
const SUBAGENT_TASK: &str = "local_agent";
const WORKFLOW_TASK: &str = "local_workflow";
const HANDBACK_TOOL: &str = "SubagentHandback";

/// task-status.ts: paused and pending read as running; killed is a cancellation.
fn task_status(raw: Option<&str>) -> Option<&'static str> {
    Some(match raw? {
        "pending" | "running" | "paused" => RUNNING,
        "completed" => "completed",
        "failed" => "failed",
        "killed" | "stopped" => "canceled",
        _ => return None,
    })
}

/// The sidechain tracker's view of one child's frames.
#[derive(Default, Clone)]
struct Side {
    /// Tool calls awaiting results: name, and whether the call carried input.
    running: HashMap<String, (String, bool)>,
    completed: HashSet<String>,
}

#[derive(Default, Clone)]
struct State {
    by_task: HashMap<String, String>,
    canonical: HashMap<String, String>,
    owner_by_tool: HashMap<String, String>,
    owner_by_task: HashMap<String, String>,
    declared: HashSet<String>,
    backgrounded: HashSet<String>,
    status: HashMap<String, &'static str>,
    restored: HashMap<String, String>,
    saw_started: bool,
    saw_any: bool,
    /// The main thread's tool inputs' `name`, by tool id, until the call's result.
    names: HashMap<String, String>,
    sides: HashMap<String, Side>,
}

#[derive(Default)]
pub(super) struct Children {
    state: State,
    counts: SubagentComparison,
    pub(super) routed: u64,
    pub(super) fallbacks: u64,
}

impl Children {
    // Only the subsequent comparison commits state. A timeout, cancellation or a
    // late answer must never apply a frame twice or disturb the reference replay.
    pub(super) fn preview(&self, input: &Value) -> Option<Value> {
        let input = Input::deserialize(input).ok()?;
        let mut next = self.state.clone();
        let lifecycle = matches!(
            input,
            Input::Message {
                system: Some(_),
                ..
            }
        );
        let decisions = next.apply(input);
        let mut result = serde_json::json!({"decisions": decisions});
        if lifecycle {
            let running: Vec<_> = next
                .declared
                .iter()
                .filter(|id| next.status.get(*id) == Some(&RUNNING))
                .collect();
            let foreground: Vec<_> = running
                .iter()
                .copied()
                .filter(|id| !next.backgrounded.contains(*id))
                .collect();
            result["running"] = serde_json::json!(running);
            result["foreground"] = serde_json::json!(foreground);
        }
        Some(result)
    }

    pub(super) fn compare(&mut self, update: &Value) {
        match update["routedBy"].as_str() {
            Some("rust") => self.routed += 1,
            Some("fallback") => {
                self.fallbacks += 1;
                // TEMP(subagent-fallback-reason): remove once the cause of bakery's fallbacks is known.
                tracing::warn!(
                    reason = update["fallback"]["reason"].as_str().unwrap_or("unknown"),
                    wait_ms = update["fallback"]["waitMs"].as_u64(),
                    "Claude subagents: decision unavailable, used TypeScript"
                );
            }
            _ => {}
        }
        let Ok(frame) = Frame::deserialize(update) else {
            self.counts.invalid += 1;
            tracing::warn!("invalid Claude subagent frame");
            return;
        };
        let mut actual = Vec::new();
        for input in frame.inputs {
            actual.extend(self.state.apply(input));
        }
        let mut expected = frame.expected;
        actual.sort();
        expected.sort();
        let counts = &mut self.counts;
        counts.compared += 1;
        if actual == expected {
            counts.matched += 1;
            tracing::debug!("Claude subagents: Rust matched TypeScript");
            return;
        }
        let differs = |keep: fn(&Decision) -> bool| {
            let pick = |d: &[Decision]| d.iter().filter(|d| keep(d)).cloned().collect::<Vec<_>>();
            pick(&actual) != pick(&expected)
        };
        counts.mismatched += 1;
        counts.status_mismatches += u64::from(differs(|d| {
            matches!(d, Decision::Declared { .. } | Decision::Status { .. })
        }));
        counts.history_mismatches += u64::from(differs(|d| matches!(d, Decision::Timeline { .. })));
        counts.delivery_mismatches +=
            u64::from(differs(|d| matches!(d, Decision::Delivery { .. })));
        // Text in decisions is the worker's opaque labels.
        tracing::warn!(
            rust = ?actual,
            typescript = ?expected,
            "Claude subagents: Rust and TypeScript disagree"
        );
    }

    /// A declared child is still running.
    pub(super) fn running(&self) -> bool {
        let s = &self.state;
        s.declared
            .iter()
            .any(|id| s.status.get(id) == Some(&RUNNING))
    }

    pub(super) fn counts(&self) -> SubagentComparison {
        self.counts.clone()
    }
}

impl State {
    fn apply(&mut self, input: Input) -> Vec<Decision> {
        match input {
            Input::Message {
                kind,
                parent: Some(parent),
                blocks,
                ..
            } => self.sidechain(&kind, parent, &blocks),
            Input::Message { system, blocks, .. } => {
                let mut out = Vec::new();
                if let Some(system) = system {
                    out = self.task(system);
                }
                for block in blocks {
                    match block {
                        Block::Tool {
                            id: Some(id),
                            named: Some(named),
                            ..
                        } => {
                            self.names.insert(id, named);
                        }
                        // Claude answered the call: the child streams no more frames for it.
                        Block::Result {
                            kind,
                            call_id: Some(id),
                            ..
                        } if kind == "tool_result" => {
                            self.names.remove(&id);
                            self.sides.remove(&id);
                        }
                        _ => {}
                    }
                }
                out
            }
            Input::CancelForeground => {
                self.settle_running(|s, id| !s.backgrounded.contains(id), "canceled")
            }
            Input::FailRunning => self.settle_running(|_, _| true, "failed"),
            // The task protocol's session ends; the tracker and tool inputs are cleared apart.
            Input::Reset => {
                let sides = std::mem::take(&mut self.sides);
                let names = std::mem::take(&mut self.names);
                *self = Self {
                    sides,
                    names,
                    ..Self::default()
                };
                vec![]
            }
            Input::Clear => {
                self.sides.clear();
                self.names.clear();
                vec![]
            }
            Input::FinishAll => {
                // Without the task protocol the tracker owns children and forgets them here.
                if !self.saw_started {
                    self.sides.clear();
                }
                vec![]
            }
            Input::Restore { subagents } => {
                for r in subagents {
                    if !self.by_task.contains_key(&r.task_id) {
                        self.restored.insert(r.task_id, r.id);
                    }
                }
                vec![]
            }
        }
    }

    fn settle_running(
        &mut self,
        settles: fn(&Self, &String) -> bool,
        status: &'static str,
    ) -> Vec<Decision> {
        let ids: Vec<String> = self
            .declared
            .iter()
            .filter(|id| settles(self, id) && self.status.get(*id) == Some(&RUNNING))
            .cloned()
            .collect();
        ids.into_iter()
            .map(|id| {
                self.status.insert(id.clone(), status);
                Decision::Status {
                    id,
                    status: status.into(),
                }
            })
            .collect()
    }

    fn task(&mut self, message: TaskMessage) -> Vec<Decision> {
        let out = match message {
            TaskMessage::Started {
                task_id,
                tool_id,
                task_type,
                subagent_type,
                prompt,
                description,
                skip_transcript,
                backgrounded,
            } => {
                self.saw_any = true;
                let parent = tool_id
                    .as_ref()
                    .and_then(|id| self.owner_by_tool.get(id))
                    .cloned();
                if let Some(p) = &parent {
                    self.owner_by_task.insert(task_id.clone(), p.clone());
                }
                let subagent = match task_type.as_deref().filter(|t| !t.is_empty()) {
                    Some(t) => t == SUBAGENT_TASK || t == WORKFLOW_TASK,
                    None => subagent_type.is_some(),
                };
                let Some(id) = tool_id.filter(|_| !skip_transcript && subagent) else {
                    return vec![];
                };
                self.saw_started = true;
                let workflow = task_type.as_deref() == Some(WORKFLOW_TASK);
                let prompt = if workflow {
                    description.clone()
                } else {
                    prompt
                };
                let existing = self
                    .by_task
                    .get(&task_id)
                    .cloned()
                    .or_else(|| self.adopt_restored(&task_id));
                self.record_backgrounded(existing.as_ref().unwrap_or(&id), backgrounded);
                let mut out = Vec::new();
                let child = match existing {
                    Some(existing) => {
                        self.canonical.insert(id, existing.clone());
                        if self.status.get(&existing) != Some(&RUNNING) {
                            self.status.insert(existing.clone(), RUNNING);
                            out.push(Decision::Status {
                                id: existing.clone(),
                                status: RUNNING.into(),
                            });
                        }
                        existing
                    }
                    None => {
                        self.by_task.insert(task_id, id.clone());
                        self.canonical.insert(id.clone(), id.clone());
                        self.declared.insert(id.clone());
                        self.status.insert(id.clone(), RUNNING);
                        let title = if workflow {
                            Some("Workflow".into())
                        } else {
                            self.names.get(&id).cloned().or(subagent_type)
                        };
                        out.push(Decision::Declared {
                            id: id.clone(),
                            title,
                            description,
                            tool_call_id: Some(id.clone()),
                            parent_subagent_id: parent,
                        });
                        id
                    }
                };
                if let Some(text) = prompt {
                    out.push(Decision::Timeline {
                        id: child,
                        item: Entry::UserMessage { text },
                    });
                }
                out
            }
            TaskMessage::Updated {
                task_id,
                status,
                backgrounded,
            } => {
                if let Some(id) = self.by_task.get(&task_id).cloned() {
                    self.record_backgrounded(&id, backgrounded);
                }
                self.observe_status(&task_id, status.as_deref())
            }
            TaskMessage::Notification {
                task_id,
                tool_id,
                status,
            } => {
                // A task a subagent started reports to that subagent, not the parent.
                let owner = self
                    .owner_by_task
                    .get(&task_id)
                    .or_else(|| tool_id.as_ref().and_then(|t| self.owner_by_tool.get(t)))
                    .cloned();
                let mut out = self.observe_status(&task_id, status.as_deref());
                out.push(Decision::Delivery { task_id, owner });
                out
            }
        };
        // A finished child streams no more frames.
        for d in &out {
            if let Decision::Status { id, status } = d
                && status != RUNNING
            {
                self.sides.remove(id);
            }
        }
        out
    }

    fn adopt_restored(&mut self, task_id: &str) -> Option<String> {
        let id = self.restored.remove(task_id)?;
        self.by_task.insert(task_id.into(), id.clone());
        self.canonical.insert(id.clone(), id.clone());
        self.declared.insert(id.clone());
        Some(id)
    }

    fn record_backgrounded(&mut self, id: &str, backgrounded: Option<bool>) {
        match backgrounded {
            Some(true) => {
                self.backgrounded.insert(id.into());
            }
            Some(false) => {
                self.backgrounded.remove(id);
            }
            None => {}
        }
    }

    fn observe_status(&mut self, task_id: &str, raw: Option<&str>) -> Vec<Decision> {
        let Some(status) = task_status(raw) else {
            return vec![];
        };
        let restored = (status != RUNNING)
            .then(|| self.restored.get(task_id))
            .flatten();
        let Some(id) = self.by_task.get(task_id).or(restored).cloned() else {
            return vec![];
        };
        if self.status.get(&id) == Some(&status) {
            return vec![];
        }
        self.status.insert(id.clone(), status);
        vec![Decision::Status {
            id,
            status: status.into(),
        }]
    }

    /// A frame from inside a subagent: the entries it adds to that child's history.
    fn sidechain(&mut self, kind: &str, parent: String, blocks: &[Block]) -> Vec<Decision> {
        let canonical = self
            .canonical
            .get(&parent)
            .filter(|id| self.declared.contains(*id))
            .cloned();
        // Once Claude announces its tasks, a frame for an undeclared one is work the
        // declaration filter refused.
        if self.saw_any && canonical.is_none() {
            return vec![];
        }
        let routed = canonical.unwrap_or(parent);
        if kind == "assistant" && self.declared.contains(&routed) {
            for block in blocks {
                if let Block::Tool {
                    kind, id: Some(id), ..
                } = block
                    && kind == "tool_use"
                {
                    self.owner_by_tool.insert(id.clone(), routed.clone());
                }
            }
        }
        let side = self.sides.entry(routed.clone()).or_default();
        let mut items = Vec::new();
        if kind == "assistant" {
            for block in blocks {
                match block {
                    Block::Text { text: Some(text) } => {
                        items.push(Entry::AssistantMessage { text: text.clone() })
                    }
                    Block::Thinking { text: Some(text) } => {
                        items.push(Entry::Reasoning { text: text.clone() })
                    }
                    Block::Tool {
                        id: Some(id),
                        handback: Some(handback),
                        ..
                    } => {
                        // The handback's result is an acknowledgement, never a tool card.
                        side.completed.insert(id.clone());
                        if let Some(report) = &handback.report {
                            items.push(Entry::AssistantMessage {
                                text: report.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        for block in blocks {
            let Block::Result {
                kind,
                call_id: Some(call),
                tool_name,
                error,
            } = block
            else {
                continue;
            };
            if !kind.ends_with("tool_result") || side.completed.contains(call) {
                continue;
            }
            let known = side.running.get(call).map(|(name, _)| name.clone());
            if known.or_else(|| tool_name.clone()).is_none() {
                continue;
            }
            side.running.remove(call);
            side.completed.insert(call.clone());
            items.push(Entry::ToolCall {
                call_id: call.clone(),
                status: if *error { "failed" } else { "completed" }.into(),
            });
        }
        let mut actions = Vec::new();
        for block in blocks {
            match block {
                Block::Tool {
                    id, name, input, ..
                } if kind == "assistant" => {
                    let key = id
                        .clone()
                        .unwrap_or_else(|| format!("assistant:{name}:{}", actions.len()));
                    actions.push((key, name.clone(), *input));
                }
                Block::Start {
                    id,
                    name,
                    input,
                    index,
                } => actions.push((
                    id.clone()
                        .unwrap_or_else(|| format!("stream:{name}:{index}")),
                    name.clone(),
                    *input,
                )),
                Block::Progress {
                    id,
                    name: Some(name),
                } => actions.push((
                    id.clone().unwrap_or_else(|| format!("progress:{name}")),
                    name.clone(),
                    false,
                )),
                _ => {}
            }
        }
        for (key, name, input) in actions {
            let name = name.trim();
            if name == HANDBACK_TOOL || name.is_empty() || side.completed.contains(&key) {
                continue;
            }
            if side
                .running
                .get(&key)
                .is_some_and(|(_, had)| *had || !input)
            {
                continue;
            }
            side.running.insert(key.clone(), (name.into(), input));
            items.push(Entry::ToolCall {
                call_id: key,
                status: RUNNING.into(),
            });
        }
        items
            .into_iter()
            .map(|item| Decision::Timeline {
                id: routed.clone(),
                item,
            })
            .collect()
    }
}

#[test]
fn claude_provider_parity_subagents() {
    let mut children = Children::default();
    let cases = include_str!("../../../../tests/fixtures/claude-subagent-decisions.jsonl");
    assert!(!cases.trim().is_empty());
    for (n, line) in cases.lines().enumerate() {
        let frame: Frame =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
        let mut actual = Vec::new();
        for input in frame.inputs {
            actual.extend(children.state.apply(input));
        }
        let mut expected = frame.expected;
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected, "frame {}: {line}", n + 1);
    }
    assert!(!children.running(), "every child settled");
}

#[test]
fn counts_each_frame_by_kind() {
    use serde_json::json;
    let mut children = Children::default();
    let started = json!({"type": "message", "kind": "system", "system": {
        "subtype": "task_started", "taskId": "t1", "toolId": "c1", "taskType": "local_agent",
        "skipTranscript": false}});
    let answer = children.preview(&started).expect("start decision");
    assert_eq!(answer["foreground"], json!(["c1"]));
    assert_eq!(answer["decisions"][0]["toolCallId"], "c1");
    assert!(!children.running());
    children.compare(&json!({"inputs": [started], "expected": [
        {"kind": "declared", "id": "c1", "toolCallId": "c1"}]}));
    assert!(children.running());
    let done = json!({"type": "message", "kind": "system", "system": {
        "subtype": "task_notification", "taskId": "t1", "status": "completed"}});
    // TypeScript says it failed and delivers it to a subagent.
    children.compare(&json!({"inputs": [done], "expected": [
        {"kind": "status", "id": "c1", "status": "failed"},
        {"kind": "delivery", "taskId": "t1", "owner": "c9"}]}));
    children.compare(&json!({"inputs": 1}));
    assert_eq!(
        children.counts(),
        SubagentComparison {
            compared: 2,
            matched: 1,
            mismatched: 1,
            status_mismatches: 1,
            history_mismatches: 0,
            delivery_mismatches: 1,
            invalid: 1,
        }
    );
}
