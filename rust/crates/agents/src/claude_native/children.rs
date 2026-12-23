//! Subagents: the children a Claude session has, their status, and whether a
//! finished task reports to the parent or to the subagent that started it.
//! Port of `subagents/live-source.ts`, `subagents/observation.ts`,
//! `subagents/task-status.ts`, `sidechain-tracker.ts` and `subagent-handback.ts`,
//! and of the rows `rs-worker-events.ts` keeps. Pure: no `crate::` imports.
//!
//! [`project`] reads a CLI message, [`State`] decides, and [`Children`] keeps
//! what the inventory lists. The TypeScript worker's comparison replays its
//! recorded inputs through the same [`State`].
//!
//! A child's messages are not sent anywhere: its panel reads the transcript
//! Claude Code writes (`crate::subagents`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::js::{trim, trimmed, truthy};
use super::presentation::{Facts, resolve_observed_model, subtitle};

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Input {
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
        subagents: Vec<RestoredTask>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoredTask {
    task_id: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(
    tag = "subtype",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum TaskMessage {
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
pub(crate) enum Block {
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
pub(crate) struct Handback {
    report: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Decision {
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Entry {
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
pub(crate) struct State {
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

impl State {
    pub(crate) fn apply(&mut self, input: Input) -> Vec<Decision> {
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
                        id,
                        handback: Some(handback),
                        ..
                    } => {
                        // The handback's result is an acknowledgement, never a tool card.
                        side.completed.extend(id.clone());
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

    /// Declared children still running, with whether each is in the background.
    pub(crate) fn running(&self) -> impl Iterator<Item = (&String, bool)> {
        self.declared
            .iter()
            .filter(|id| self.status.get(*id) == Some(&RUNNING))
            .map(|id| (id, self.backgrounded.contains(id)))
    }

    /// Port of `resolveSubagentId` (live-source.ts).
    fn resolve(&self, tool: &str) -> Option<&String> {
        self.canonical
            .get(tool)
            .filter(|id| self.declared.contains(*id))
    }
}

const TOOL_BLOCKS: [&str; 3] = ["tool_use", "mcp_tool_use", "server_tool_use"];

/// Port of `readClaudeParentToolUseId` (agent.ts). A long main-thread call's
/// liveness tick names that call as its parent and is no sidechain frame.
pub(crate) fn sidechain_parent(msg: &Value) -> Option<&str> {
    if msg["type"] == "tool_progress" && msg["heartbeat"] == true {
        return None;
    }
    msg["parent_tool_use_id"].as_str().filter(|p| !p.is_empty())
}

/// The session skips the replayed echo of a prompt it sent.
fn is_replayed_prompt(msg: &Value) -> bool {
    msg["type"] == "user" && truthy(&msg["isReplay"]) && msg["origin"]["kind"] != "plugin"
}

/// Port of `ClaudeSubagentRecorder.project` (rs-subagents.ts): what a CLI
/// message says about subagents, with its real text instead of labels.
pub(crate) fn project(msg: &Value) -> Option<Input> {
    let kind = msg["type"].as_str()?;
    if is_replayed_prompt(msg) {
        return None;
    }
    let parent = sidechain_parent(msg).map(String::from);
    let system = if parent.is_none() && kind == "system" {
        task_message(msg)
    } else {
        None
    };
    let blocks = project_blocks(kind, msg, parent.is_some());
    if parent.is_none() && system.is_none() && blocks.is_empty() {
        return None;
    }
    Some(Input::Message {
        kind: kind.into(),
        parent,
        system,
        blocks,
    })
}

/// Port of `ClaudeSubagentRecorder.system` (rs-subagents.ts).
fn task_message(msg: &Value) -> Option<TaskMessage> {
    let task_id = msg["task_id"].as_str().unwrap_or_default().to_string();
    let string = |v: &Value| v.as_str().map(String::from);
    Some(match msg["subtype"].as_str()? {
        "task_started" => TaskMessage::Started {
            task_id,
            tool_id: trimmed(&msg["tool_use_id"]),
            task_type: string(&msg["task_type"]).filter(|t| !t.is_empty()),
            subagent_type: trimmed(&msg["subagent_type"]),
            prompt: trimmed(&msg["prompt"]),
            description: trimmed(&msg["description"]),
            skip_transcript: msg["skip_transcript"] == true,
            backgrounded: msg["is_backgrounded"].as_bool(),
        },
        "task_updated" => TaskMessage::Updated {
            task_id,
            status: string(&msg["patch"]["status"]),
            backgrounded: msg["patch"]["is_backgrounded"].as_bool(),
        },
        "task_notification" => TaskMessage::Notification {
            task_id,
            tool_id: string(&msg["tool_use_id"]),
            status: string(&msg["status"]),
        },
        _ => return None,
    })
}

/// Port of `ClaudeSubagentRecorder.blocks` (rs-subagents.ts).
fn project_blocks(kind: &str, msg: &Value, sidechain: bool) -> Vec<Block> {
    match kind {
        "stream_event" if sidechain => return stream_start(&msg["event"]).into_iter().collect(),
        "tool_progress" if sidechain => {
            return vec![Block::Progress {
                id: trimmed(&msg["tool_use_id"]),
                name: trimmed(&msg["tool_name"]),
            }];
        }
        "stream_event" | "tool_progress" => return vec![],
        _ => {}
    }
    content(msg)
        .filter_map(|block| {
            let block_kind = block["type"].as_str()?;
            if block_kind.ends_with("tool_result") {
                project_result(block, block_kind, sidechain)
            } else if kind == "assistant" {
                project_content(block, block_kind, sidechain)
            } else {
                None
            }
        })
        .collect()
}

fn content(msg: &Value) -> impl Iterator<Item = &Value> {
    msg["message"]["content"].as_array().into_iter().flatten()
}

/// Port of `streamStart` (rs-subagents.ts).
fn stream_start(event: &Value) -> Option<Block> {
    let block = &event["content_block"];
    if event["type"] != "content_block_start"
        || !TOOL_BLOCKS.contains(&block["type"].as_str().unwrap_or_default())
    {
        return None;
    }
    Some(Block::Start {
        id: trimmed(&block["id"]),
        name: block["name"].as_str()?.into(),
        // A streamed call starts with `{}` until its input arrives.
        input: match &block["input"] {
            Value::Object(o) => !o.is_empty(),
            Value::Array(a) => !a.is_empty(),
            _ => false,
        },
        index: event["index"].as_i64().unwrap_or(0),
    })
}

/// Port of `result` (rs-subagents.ts). The main thread reads only Claude's
/// own result blocks, to end a child's frames.
fn project_result(block: &Value, kind: &str, sidechain: bool) -> Option<Block> {
    let call_id = if sidechain {
        trimmed(&block["tool_use_id"])
    } else {
        Some(
            block["tool_use_id"]
                .as_str()
                .filter(|_| kind == "tool_result")?
                .into(),
        )
    };
    Some(Block::Result {
        kind: kind.into(),
        call_id,
        tool_name: trimmed(&block["tool_name"]),
        error: truthy(&block["is_error"]),
    })
}

/// Port of `ClaudeSubagentRecorder.content` (rs-subagents.ts).
fn project_content(block: &Value, kind: &str, sidechain: bool) -> Option<Block> {
    if TOOL_BLOCKS.contains(&kind)
        && let Some(name) = block["name"].as_str()
    {
        // The main thread's tool input names the subagent it launches.
        if !sidechain {
            return Some(Block::Tool {
                kind: kind.into(),
                id: Some(block["id"].as_str()?.into()),
                name: String::new(),
                input: true,
                named: Some(trimmed(&block["input"]["name"])?),
                handback: None,
            });
        }
        return Some(Block::Tool {
            kind: kind.into(),
            id: trimmed(&block["id"]),
            name: name.into(),
            input: !block["input"].is_null(),
            named: trimmed(&block["input"]["name"]),
            handback: read_handback(block),
        });
    }
    match kind {
        "text" if sidechain => Some(Block::Text {
            text: trimmed(&block["text"]),
        }),
        "thinking" if sidechain => Some(Block::Thinking {
            text: trimmed(&block["thinking"]),
        }),
        _ => None,
    }
}

/// Port of `readClaudeSubagentHandback` (subagent-handback.ts): a subagent in
/// auto mode reports through a tool call instead of its final text.
fn read_handback(block: &Value) -> Option<Handback> {
    if block["type"] != "tool_use"
        || block["name"] != HANDBACK_TOOL
        || block["id"].as_str().is_none_or(str::is_empty)
    {
        return None;
    }
    let report = block["input"]["message"].as_str().unwrap_or_default();
    Some(Handback {
        report: (!trim(report).is_empty()).then(|| report.into()),
    })
}

/// A subagent the session's inventory lists.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Child {
    pub(crate) id: String,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) subtitle: Option<String>,
    pub(crate) parent_subagent_id: Option<String>,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) status: &'static str,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

/// A `ProviderSubagentInputEvent` upsert: an omitted field keeps its value.
#[derive(Default)]
struct Upsert {
    title: Option<String>,
    /// `Some(None)` clears it.
    description: Option<Option<String>>,
    subtitle: Option<String>,
    parent_subagent_id: Option<String>,
    tool_call_id: Option<String>,
    status: Option<&'static str>,
}

struct Row {
    child: Child,
    /// Read from the transcript, and nothing live said about it yet.
    historical: bool,
}

/// `ClaudeRestoredSubagent`, with the row the transcript gives it.
pub(crate) struct Restored {
    /// The transcript's agent id: the task id Claude resumes the child under.
    pub(crate) task_id: Option<String>,
    pub(crate) facts: Facts,
    pub(crate) child: Child,
}

/// A main-thread tool call (`ToolUseCacheEntry`).
#[derive(Clone)]
struct Call {
    name: String,
    input: Value,
}

/// `settledSubagentToolCalls` (agent.ts): a call Claude answered whose child still runs.
struct Settled {
    call_id: String,
    name: String,
    input: Value,
    failed: bool,
    content: Value,
}

/// `SubAgentActivityState` (sidechain-tracker.ts): what the launching call named the child.
#[derive(Default)]
struct Named {
    name: Option<String>,
    agent_type: Option<String>,
    description: Option<String>,
}

impl Named {
    /// `state.name ?? state.subAgentType ?? "Claude subagent"`
    fn upsert(&self, id: &str, status: &'static str) -> Upsert {
        Upsert {
            title: Some(
                self.name
                    .clone()
                    .or_else(|| self.agent_type.clone())
                    .unwrap_or_else(|| "Claude subagent".into()),
            ),
            description: Some(self.description.clone()),
            tool_call_id: Some(id.into()),
            status: Some(status),
            ..Upsert::default()
        }
    }
}

/// The parent's tool card for the call that launched a child
/// (`buildClaudeSubagentCardDetail` in agent.ts).
pub(crate) struct Card {
    pub(crate) id: String,
    name: String,
    agent_type: Option<String>,
    description: Option<String>,
    /// The call's answer: whether it failed, and what it said.
    settled: Option<(bool, Value)>,
}

impl Card {
    /// Port of `ClaudeWorkerEvents.timeline` (rs-worker-events.ts) for this card.
    pub(crate) fn update(self, open: bool) -> Value {
        let mut input = serde_json::Map::new();
        for (key, value) in [
            ("subagent_type", self.agent_type),
            ("description", self.description),
        ] {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                input.insert(key.into(), json!(v));
            }
        }
        let mut card = json!({
            "sessionUpdate": if open { "tool_call_update" } else { "tool_call" },
            "toolCallId": self.id,
            "title": self.name,
            "_meta": {"claudeCode": {"toolName": self.name}},
            "status": match self.settled {
                None => "in_progress",
                Some((true, _)) => "failed",
                Some((false, _)) => "completed",
            },
            "kind": "other",
            "rawInput": input,
        });
        if let Some((true, content)) = self.settled {
            card["rawOutput"] = content;
        }
        card
    }

    pub(crate) fn running(&self) -> bool {
        self.settled.is_none()
    }
}

/// The children a session's inventory lists: `ClaudeTaskProtocolSource`,
/// `ClaudeSidechainTracker` and `ClaudeWorkerEvents.applyChild` together.
#[derive(Default)]
pub(crate) struct Children {
    state: State,
    rows: Vec<Row>,
    /// `presentationById` and `lastSubtitleById` (live-source.ts).
    facts: HashMap<String, Facts>,
    subtitles: HashMap<String, String>,
    /// What a restored child already showed, by task id, until Claude resumes it.
    restored: HashMap<String, (String, Facts)>,
    /// `idsWithExistingParentToolCard` (live-source.ts).
    has_card: HashSet<String>,
    calls: HashMap<String, Call>,
    settled: HashMap<String, Settled>,
    /// Per active sidechain of `state`.
    named: HashMap<String, Named>,
}

impl Children {
    /// Port of `ClaudeTaskProtocolSource.restore`, and of the replayed events'
    /// rows: list what the transcript of a reopened session holds.
    pub(crate) fn restore(&mut self, children: Vec<Restored>) {
        for r in children {
            let id = r.child.id.clone();
            if let Some(task) = r.task_id {
                self.state.apply(Input::Restore {
                    subagents: vec![RestoredTask {
                        task_id: task.clone(),
                        id: id.clone(),
                    }],
                });
                if self.state.restored.contains_key(&task) {
                    self.restored.insert(task, (id.clone(), r.facts));
                }
            }
            match self.rows.iter_mut().find(|row| row.child.id == id) {
                Some(row) if row.historical => row.child = r.child,
                // A live child is not replaced by its history.
                Some(_) => {}
                None => self.rows.push(Row {
                    child: r.child,
                    historical: true,
                }),
            }
        }
    }

    /// The inventory's rows. A child the transcript left running ended with
    /// its process, so it is not listed until Claude says something about it.
    pub(crate) fn listed(&self) -> Vec<&Child> {
        self.rows
            .iter()
            .filter(|r| !(r.historical && r.child.status == RUNNING))
            .map(|r| &r.child)
            .collect()
    }

    /// A listed child runs, so the session is not idle and Claude must stay.
    pub(crate) fn running(&self) -> bool {
        self.listed().iter().any(|c| c.status == RUNNING)
    }

    /// One CLI message, in stream order. Returns the session updates for the
    /// cards of the calls that launched children.
    pub(crate) fn observe(&mut self, msg: &Value, now: i64) -> Vec<Card> {
        let input = project(msg);
        if let Some(parent) = sidechain_parent(msg) {
            let parent = parent.to_string();
            return input.map_or_else(Vec::new, |i| self.observe_sidechain(i, &parent, msg, now));
        }
        if is_replayed_prompt(msg) {
            return vec![];
        }
        // `task_progress` and `task_notification` carry the child's usage.
        self.observe_usage(msg, now);
        let cards = input.map_or_else(Vec::new, |i| self.observe_main(i, msg, now));
        self.observe_calls(msg, now);
        self.named.retain(|id, _| self.state.sides.contains_key(id));
        cards
    }

    /// Port of the main-thread half of `translateMessageToEvents` (agent.ts).
    fn observe_main(&mut self, input: Input, msg: &Value, now: i64) -> Vec<Card> {
        let mut cards = vec![];
        let decisions = self.state.apply(input);
        // Port of `adoptRestored` (live-source.ts).
        if msg["subtype"] == "task_started"
            && let Some(task) = msg["task_id"].as_str()
            && !self.state.restored.contains_key(task)
            && let Some((id, facts)) = self.restored.remove(task)
        {
            if let Some(s) = subtitle(&facts) {
                self.subtitles.insert(id.clone(), s);
            }
            self.facts.insert(id, facts);
        }
        for d in decisions {
            match d {
                Decision::Declared {
                    id,
                    title,
                    description,
                    tool_call_id,
                    parent_subagent_id,
                } => {
                    let workflow = msg["task_type"] == WORKFLOW_TASK;
                    if workflow || parent_subagent_id.is_some() {
                        self.has_card.insert(id.clone());
                    }
                    // The launching call may already be answered, which `State` forgets.
                    let title = if workflow {
                        title
                    } else {
                        trimmed(&self.tool_input(&id)["name"])
                            .or_else(|| trimmed(&msg["subagent_type"]))
                    };
                    let facts = Facts {
                        title: title.clone(),
                        ..Facts::default()
                    };
                    if let Some(s) = subtitle(&facts) {
                        self.subtitles.insert(id.clone(), s);
                    }
                    self.facts.insert(id.clone(), facts);
                    if !self.has_card.contains(&id) {
                        cards.push(Card {
                            id: id.clone(),
                            name: "Task".into(),
                            agent_type: title.clone(),
                            description: description.clone(),
                            settled: None,
                        });
                    }
                    self.upsert(
                        &id,
                        Upsert {
                            title,
                            description: description.map(Some),
                            tool_call_id,
                            parent_subagent_id,
                            status: Some(RUNNING),
                            ..Upsert::default()
                        },
                        now,
                    );
                }
                Decision::Status { id, status } => {
                    let status = task_status_name(&status);
                    // Port of `releaseFinishedSubagentToolCalls` (agent.ts).
                    if status != RUNNING {
                        self.settled.remove(&id);
                    }
                    self.upsert(
                        &id,
                        Upsert {
                            status: Some(status),
                            ..Upsert::default()
                        },
                        now,
                    );
                }
                Decision::Timeline { .. } | Decision::Delivery { .. } => {}
            }
        }
        cards
    }

    /// The main thread's tool calls and their answers (`toolUseCache`,
    /// `rememberSettledSubagentToolCall`, `appendSidechainResultEvents` in agent.ts).
    fn observe_calls(&mut self, msg: &Value, now: i64) {
        for block in content(msg) {
            let kind = block["type"].as_str().unwrap_or_default();
            if msg["type"] == "assistant" && TOOL_BLOCKS.contains(&kind) {
                if let Some(id) = block["id"].as_str() {
                    self.calls.insert(
                        id.into(),
                        Call {
                            name: block["name"].as_str().unwrap_or_default().into(),
                            input: block["input"].clone(),
                        },
                    );
                }
            } else if kind == "tool_result"
                && let Some(id) = block["tool_use_id"].as_str()
            {
                let failed = truthy(&block["is_error"]);
                let call = self.calls.remove(id);
                if let Some(child) = self.state.resolve(id) {
                    self.settled.insert(
                        child.clone(),
                        Settled {
                            call_id: id.into(),
                            name: call
                                .as_ref()
                                .map_or_else(|| "tool".into(), |c| c.name.clone()),
                            input: call.map_or(Value::Null, |c| c.input),
                            failed,
                            content: block["content"].clone(),
                        },
                    );
                }
                // Port of `ClaudeSidechainTracker.finish`.
                if let Some(named) = self.named.remove(id)
                    && !self.state.saw_started
                {
                    let status = if failed { "failed" } else { "completed" };
                    self.upsert(id, named.upsert(id, status), now);
                }
            }
        }
    }

    /// Port of `translateSidechainFrameToEvents` (agent.ts) and
    /// `ClaudeSidechainTracker.handleMessage`.
    fn observe_sidechain(
        &mut self,
        input: Input,
        parent: &str,
        msg: &Value,
        now: i64,
    ) -> Vec<Card> {
        let canonical = self.state.resolve(parent).cloned();
        if self.state.saw_any && canonical.is_none() {
            return vec![];
        }
        let id = canonical.unwrap_or_else(|| parent.into());
        // Port of `observeSidechainFrame` (live-source.ts).
        if msg["type"] == "assistant"
            && self.state.declared.contains(&id)
            && let Some(model) = msg["message"]["model"]
                .as_str()
                .and_then(resolve_observed_model)
        {
            self.update_facts(&id, now, |f| f.model = Some(model));
        }
        let first = !self.state.sides.contains_key(&id);
        let named = self.name_from_call(&id);
        let items = self.state.apply(input);
        // The card is a launch marker: it changes when the child is first seen
        // or the launching call names it differently.
        let card_updated = named || first;
        if !card_updated && items.is_empty() {
            return vec![];
        }
        let Some(named) = self.named.get(&id) else {
            return vec![];
        };
        if !self.state.saw_started {
            let upsert = named.upsert(&id, RUNNING);
            self.upsert(&id, upsert, now);
        }
        let known = self.calls.contains_key(&id) || self.settled.contains_key(&id);
        if card_updated && known && !self.has_card.contains(&id) {
            let named = &self.named[&id];
            let settled = self.settled.get(&id);
            return vec![Card {
                name: settled.map_or_else(|| "Task".into(), |s| s.name.clone()),
                agent_type: named.agent_type.clone(),
                description: named.description.clone(),
                settled: settled.map(|s| (s.failed, s.content.clone())),
                id: settled.map_or(id, |s| s.call_id.clone()),
            }];
        }
        vec![]
    }

    /// `getToolInput` (agent.ts).
    fn tool_input(&self, id: &str) -> &Value {
        match self.calls.get(id) {
            Some(call) if call.input.is_object() => &call.input,
            _ => self.settled.get(id).map_or(&Value::Null, |s| &s.input),
        }
    }

    /// Port of `updateSubAgentContextFromTaskInput` (sidechain-tracker.ts).
    fn name_from_call(&mut self, id: &str) -> bool {
        let input = self.tool_input(id);
        let next = [
            normalize_text(&input["name"]),
            normalize_text(&input["subagent_type"]),
            normalize_text(&input["description"]),
        ];
        let named = self.named.entry(id.into()).or_default();
        let mut changed = false;
        for (field, next) in [
            &mut named.name,
            &mut named.agent_type,
            &mut named.description,
        ]
        .into_iter()
        .zip(next)
        {
            if next.is_some() && next != *field {
                *field = next;
                changed = true;
            }
        }
        changed
    }

    /// Port of `observeUsage` (live-source.ts).
    fn observe_usage(&mut self, msg: &Value, now: i64) {
        if msg["type"] != "system"
            || !matches!(
                msg["subtype"].as_str(),
                Some("task_progress" | "task_notification")
            )
            || sidechain_parent(msg).is_some()
        {
            return;
        }
        let task = msg["task_id"].as_str().unwrap_or_default();
        if let Some(tokens) = msg["usage"]["total_tokens"].as_f64()
            && let Some(id) = self.state.by_task.get(task).cloned()
        {
            self.update_facts(&id, now, |f| f.total_tokens = Some(tokens));
        }
    }

    /// Port of `observeHook` (live-source.ts): a hook that fires inside a
    /// subagent names the effort its turn runs at, after any downgrade for its
    /// model. Nothing on the stream carries it.
    pub(crate) fn observe_hook(&mut self, input: &Value, now: i64) {
        if let Some(task) = trimmed(&input["agent_id"])
            && let Some(effort) = trimmed(&input["effort"]["level"])
            && let Some(id) = self.state.by_task.get(&task).cloned()
        {
            self.update_facts(&id, now, |f| f.effort = Some(effort));
        }
    }

    /// Port of `updatePresentation` (live-source.ts).
    fn update_facts(&mut self, id: &str, now: i64, set: impl FnOnce(&mut Facts)) {
        let facts = self.facts.entry(id.into()).or_default();
        set(facts);
        let Some(subtitle) = subtitle(facts) else {
            return;
        };
        if self.subtitles.get(id) == Some(&subtitle) {
            return;
        }
        self.subtitles.insert(id.into(), subtitle.clone());
        self.upsert(
            id,
            Upsert {
                subtitle: Some(subtitle),
                ..Upsert::default()
            },
            now,
        );
    }

    /// Port of `ClaudeWorkerEvents.applyChild` (rs-worker-events.ts).
    fn upsert(&mut self, id: &str, event: Upsert, now: i64) {
        let at = self
            .rows
            .iter()
            .position(|r| r.child.id == id)
            .unwrap_or_else(|| {
                self.rows.push(Row {
                    child: Child {
                        id: id.into(),
                        title: None,
                        description: None,
                        subtitle: None,
                        parent_subagent_id: None,
                        tool_call_id: None,
                        status: RUNNING,
                        created_at: now,
                        updated_at: now,
                    },
                    historical: false,
                });
                self.rows.len() - 1
            });
        let row = &mut self.rows[at];
        row.historical = false;
        let child = &mut row.child;
        child.title = event.title.or(child.title.take());
        child.subtitle = event.subtitle.or(child.subtitle.take());
        child.parent_subagent_id = event.parent_subagent_id.or(child.parent_subagent_id.take());
        child.tool_call_id = event.tool_call_id.or(child.tool_call_id.take());
        if let Some(d) = event.description {
            child.description = d;
        }
        child.status = event.status.unwrap_or(child.status);
        child.updated_at = now;
    }

    /// Port of `flushPendingToolCalls` (agent.ts): the turn was cancelled or
    /// failed, and its foreground children with it.
    pub(crate) fn cancel_foreground(&mut self, now: i64) {
        self.calls.clear();
        self.named.clear();
        self.state.apply(Input::Clear);
        self.settle(Input::CancelForeground, now);
    }

    /// The Claude process ended, and every child with it (`failRunningTasks`).
    pub(crate) fn fail_running(&mut self, now: i64) {
        self.settle(Input::FailRunning, now);
    }

    fn settle(&mut self, input: Input, now: i64) {
        for d in self.state.apply(input) {
            if let Decision::Status { id, status } = d {
                self.upsert(
                    &id,
                    Upsert {
                        status: Some(task_status_name(&status)),
                        ..Upsert::default()
                    },
                    now,
                );
            }
        }
    }

    /// Port of `ClaudeSidechainTracker.finishAll`: a turn's result ends the
    /// children of a Claude Code that announces no tasks.
    pub(crate) fn finish_all(&mut self, status: &'static str, now: i64) {
        if !self.state.saw_started {
            let mut named: Vec<_> = self.named.drain().collect();
            named.sort_by_key(|(id, _)| self.rows.iter().position(|r| r.child.id == *id));
            for (id, named) in named {
                self.upsert(&id, named.upsert(&id, status), now);
            }
        }
        self.state.apply(Input::FinishAll);
    }

    /// A finished task that has no row in the main conversation: it is a
    /// child, or a child started it (`appendTaskNotificationEvents` and
    /// `appendUserTaskNotificationEvent` in agent.ts).
    pub(crate) fn owns_task(&self, task: Option<&str>, tool: Option<&str>) -> bool {
        let declared = task
            .and_then(|t| self.state.by_task.get(t))
            .is_some_and(|id| self.state.declared.contains(id));
        declared
            || task.is_some_and(|t| self.state.owner_by_task.contains_key(t))
            || tool.is_some_and(|t| self.state.owner_by_tool.contains_key(t))
    }

    /// The call that started a task launches a subagent (`isClaudeSubagentToolName`
    /// in agent.ts), for a Claude Code that announces no tasks.
    pub(crate) fn launches_child(&self, tool: &str) -> bool {
        self.calls
            .get(tool)
            .is_some_and(|c| matches!(c.name.as_str(), "Task" | "Agent" | "Workflow"))
    }
}

/// Port of `normalizeSubAgentText` (sidechain-tracker.ts).
fn normalize_text(value: &Value) -> Option<String> {
    let text = trimmed(value)?;
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if super::js::is_space(c) {
            space = true;
            continue;
        }
        if std::mem::take(&mut space) {
            out.push(' ');
        }
        out.push(c);
    }
    let units: Vec<u16> = out.encode_utf16().take(MAX_SUMMARY + 1).collect();
    if units.len() > MAX_SUMMARY {
        out = String::from_utf16_lossy(&units[..MAX_SUMMARY]) + "...";
    }
    Some(out)
}

/// `MAX_SUB_AGENT_SUMMARY_CHARS` (sidechain-tracker.ts).
const MAX_SUMMARY: usize = 160;

/// A decision's status, which is one of the four [`State`] writes.
fn task_status_name(status: &str) -> &'static str {
    match status {
        "completed" => "completed",
        "failed" => "failed",
        "canceled" => "canceled",
        _ => RUNNING,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(task: &str, tool: &str, extra: Value) -> Value {
        merge(
            json!({"type": "system", "subtype": "task_started", "task_id": task, "tool_use_id": tool,
                "task_type": "local_agent", "subagent_type": "Explore", "description": "look around",
                "prompt": "look"}),
            extra,
        )
    }

    fn updated(task: &str, patch: Value) -> Value {
        json!({"type": "system", "subtype": "task_updated", "task_id": task, "patch": patch})
    }

    fn notified(task: &str, tool: &str, status: &str) -> Value {
        json!({"type": "system", "subtype": "task_notification", "task_id": task,
            "tool_use_id": tool, "status": status, "usage": {"total_tokens": 12_345}})
    }

    fn call(id: &str, input: Value) -> Value {
        frame(
            Value::Null,
            json!([{"type": "tool_use", "id": id, "name": "Agent", "input": input}]),
        )
    }

    fn frame(parent: Value, content: Value) -> Value {
        json!({"type": "assistant", "parent_tool_use_id": parent,
            "message": {"model": "claude-opus-5-5", "content": content}})
    }

    fn result(id: &str) -> Value {
        json!({"type": "user", "parent_tool_use_id": null, "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": "ok"}]}})
    }

    fn merge(mut base: Value, extra: Value) -> Value {
        for (k, v) in extra.as_object().expect("an object") {
            base[k] = v.clone();
        }
        base
    }

    fn play(messages: &[Value]) -> Children {
        let mut children = Children::default();
        for (n, m) in messages.iter().enumerate() {
            children.observe(m, n as i64);
        }
        children
    }

    fn statuses(children: &Children) -> Vec<(&str, &str)> {
        let rows = children.listed().into_iter();
        rows.map(|c| (c.id.as_str(), c.status)).collect()
    }

    /// The CLI message a recorded projection came from, with its labels as text.
    fn message(input: &Value) -> Value {
        let mut msg = json!({"type": input["kind"], "parent_tool_use_id": input["parent"]});
        if let Some(s) = input["system"].as_object() {
            for (from, to) in [
                ("subtype", "subtype"),
                ("taskId", "task_id"),
                ("toolId", "tool_use_id"),
                ("taskType", "task_type"),
                ("subagentType", "subagent_type"),
                ("prompt", "prompt"),
                ("description", "description"),
                ("skipTranscript", "skip_transcript"),
            ] {
                if let Some(v) = s.get(from) {
                    msg[to] = v.clone();
                }
            }
            if s["subtype"] == "task_updated" {
                msg["patch"] =
                    json!({"status": s.get("status"), "is_backgrounded": s.get("backgrounded")});
            } else {
                msg["status"] = json!(s.get("status"));
                msg["is_backgrounded"] = json!(s.get("backgrounded"));
            }
        }
        let mut content = vec![];
        for b in input["blocks"].as_array().into_iter().flatten() {
            let tool_input = if !b["handback"].is_null() {
                json!({"message": b["handback"]["report"]})
            } else if b["input"] == true {
                json!({"name": b["named"], "x": 1})
            } else {
                Value::Null
            };
            match b["t"].as_str().expect("a block kind") {
                "text" => content.push(json!({"type": "text", "text": b["text"]})),
                "thinking" => content.push(json!({"type": "thinking", "thinking": b["text"]})),
                "tool" => content.push(json!({"type": b["kind"], "id": b["id"], "name": b["name"],
                    "input": tool_input})),
                "result" => content.push(json!({"type": b["kind"], "tool_use_id": b["callId"],
                    "tool_name": b["toolName"], "is_error": b["error"]})),
                "start" => {
                    msg["event"] = json!({"type": "content_block_start", "index": b["index"],
                        "content_block": {"type": "tool_use", "id": b["id"], "name": b["name"],
                            "input": if b["input"] == true { json!({"x": 1}) } else { json!({}) }}});
                }
                "progress" => {
                    msg["tool_use_id"] = b["id"].clone();
                    msg["tool_name"] = b["name"].clone();
                }
                other => panic!("unknown block {other}"),
            }
        }
        msg["message"] = json!({"content": content});
        msg
    }

    /// Native reads CLI messages into the decisions the TypeScript worker recorded.
    #[test]
    fn claude_provider_parity_native_subagents() {
        let cases = include_str!("../../tests/fixtures/claude-subagent-decisions.jsonl");
        let mut state = State::default();
        let mut messages = 0;
        for (n, line) in cases.lines().enumerate() {
            let frame: Value = serde_json::from_str(line).expect("a frame");
            let mut actual = vec![];
            for input in frame["inputs"].as_array().expect("inputs") {
                let input = if input["type"] == "message" {
                    messages += 1;
                    project(&message(input)).expect("the message is about subagents")
                } else {
                    Input::deserialize(input).expect("a lifecycle input")
                };
                actual.extend(state.apply(input));
            }
            let mut expected = Vec::<Decision>::deserialize(&frame["expected"]).expect("decisions");
            actual.sort();
            expected.sort();
            assert_eq!(actual, expected, "frame {}: {line}", n + 1);
        }
        assert!(messages > 0);
        assert_eq!(state.running().count(), 0, "every child settled");
    }

    #[test]
    fn a_child_has_one_row_from_its_announcement_to_its_end() {
        let mut children = play(&[
            call("c1", json!({"subagent_type": "Explore", "name": "Scout"})),
            started("t1", "c1", json!({})),
        ]);
        assert!(children.running());
        let row = children.listed()[0].clone();
        assert_eq!(row.title.as_deref(), Some("Scout"));
        assert_eq!(row.description.as_deref(), Some("look around"));
        assert_eq!(row.tool_call_id.as_deref(), Some("c1"));
        // The title alone is no subtitle.
        assert_eq!(row.subtitle, None);
        children.observe(&frame(json!("c1"), json!([])), 5);
        children.observe_hook(&json!({"agent_id": "t1", "effort": {"level": "xhigh"}}), 6);
        children.observe_hook(&json!({"agent_id": "t9", "effort": {"level": "low"}}), 7);
        children.observe(&notified("t1", "c1", "completed"), 8);
        let row = children.listed()[0].clone();
        assert_eq!(
            row.subtitle.as_deref(),
            Some("Scout · Opus 5.5 · Extra High · 12.3k tokens")
        );
        assert_eq!(
            (row.created_at, row.updated_at, row.status),
            (1, 8, "completed")
        );
        assert!(!children.running());
    }

    #[test]
    fn only_subagents_and_workflows_are_children() {
        let children = play(&[
            started(
                "sh",
                "c1",
                json!({"task_type": "local_bash", "subagent_type": null}),
            ),
            started("amb", "c2", json!({"skip_transcript": true})),
            started("none", "", json!({})),
            started("old", "c3", json!({"task_type": null})),
            started(
                "wf",
                "c4",
                json!({"task_type": "local_workflow", "subagent_type": null}),
            ),
            // A frame of a task that was filtered out makes no child of it.
            frame(json!("c1"), json!([{"type": "text", "text": "hi"}])),
            notified("sh", "c1", "completed"),
        ]);
        assert_eq!(statuses(&children), [("c3", "running"), ("c4", "running")]);
        assert_eq!(children.listed()[1].title.as_deref(), Some("Workflow"));
    }

    #[test]
    fn a_nested_child_and_its_background_task_belong_to_the_child_that_started_them() {
        let children = play(&[
            started("t1", "c1", json!({})),
            frame(
                json!("c1"),
                json!([{"type": "tool_use", "id": "n1", "name": "Agent", "input": {}},
                    {"type": "tool_use", "id": "b1", "name": "Bash", "input": {}}]),
            ),
            started("t2", "n1", json!({})),
            started(
                "sh",
                "b1",
                json!({"task_type": "local_bash", "subagent_type": null}),
            ),
        ]);
        assert_eq!(
            children.listed()[1].parent_subagent_id.as_deref(),
            Some("c1")
        );
        assert!(children.owns_task(Some("t1"), None));
        assert!(children.owns_task(Some("sh"), None));
        assert!(!children.owns_task(Some("other"), Some("zz")));
    }

    #[test]
    fn a_cancelled_turn_ends_foreground_children_and_a_lost_process_all() {
        let mut children = play(&[
            started("fg", "c1", json!({"is_backgrounded": false})),
            started("bg", "c2", json!({"is_backgrounded": true})),
            started("moved", "c3", json!({})),
            updated("moved", json!({"is_backgrounded": true})),
            updated("moved", json!({"status": "paused"})),
        ]);
        children.cancel_foreground(9);
        assert_eq!(
            statuses(&children),
            [("c1", "canceled"), ("c2", "running"), ("c3", "running")]
        );
        // A late notification corrects the guess.
        children.observe(&notified("fg", "c1", "completed"), 10);
        children.fail_running(11);
        assert_eq!(
            statuses(&children),
            [("c1", "completed"), ("c2", "failed"), ("c3", "failed")]
        );
    }

    fn restored(status: &'static str) -> Restored {
        let facts = Facts {
            title: Some("Explore".into()),
            model: Some("claude-opus-5".into()),
            ..Facts::default()
        };
        Restored {
            task_id: Some("t1".into()),
            child: Child {
                id: "c1".into(),
                title: Some("Explore".into()),
                description: None,
                subtitle: subtitle(&facts),
                parent_subagent_id: None,
                tool_call_id: Some("c1".into()),
                status,
                created_at: 1,
                updated_at: 2,
            },
            facts,
        }
    }

    #[test]
    fn claude_resumes_a_restored_child_on_its_own_row() {
        let mut children = Children::default();
        children.restore(vec![restored("completed")]);
        assert!(!children.running());
        children.observe(&started("t1", "c9", json!({})), 5);
        assert_eq!(statuses(&children), [("c1", "running")]);
        children.observe(&notified("t1", "c9", "completed"), 6);
        let row = children.listed()[0].clone();
        assert_eq!(
            row.subtitle.as_deref(),
            Some("Explore · Opus 5 · 12.3k tokens")
        );
        assert_eq!((row.created_at, row.status), (1, "completed"));
    }

    #[test]
    fn a_child_left_running_by_a_dead_process_is_listed_once_claude_settles_it() {
        let mut children = Children::default();
        children.restore(vec![restored("running")]);
        assert!(children.listed().is_empty() && !children.running());
        children.observe(&notified("t1", "c1", "stopped"), 5);
        assert_eq!(statuses(&children), [("c1", "canceled")]);
    }

    #[test]
    fn a_child_labels_the_card_of_its_call() {
        let mut children = Children::default();
        children.observe(&call("c1", json!({"subagent_type": "Explore"})), 1);
        let mut cards = children.observe(&started("t1", "c1", json!({})), 2);
        let card = cards.remove(0).update(true);
        assert_eq!(card["status"], "in_progress");
        assert_eq!(
            card["rawInput"],
            json!({"subagent_type": "Explore", "description": "look around"})
        );
        // A background child is answered at launch and streams afterwards: its card stays settled.
        children.observe(&result("c1"), 3);
        let text = json!([{"type": "text", "text": "hi"}]);
        let mut cards = children.observe(&frame(json!("c1"), text.clone()), 4);
        assert_eq!(cards.remove(0).update(false)["status"], "completed");
        assert!(children.observe(&frame(json!("c1"), text), 5).is_empty());
        // A workflow's call has a card of its own.
        let workflow = started("t2", "c2", json!({"task_type": "local_workflow"}));
        assert!(children.observe(&workflow, 6).is_empty());
    }

    /// sidechain-tracker.test.ts: Claude Code before the task protocol.
    #[test]
    fn frames_declare_children_when_claude_announces_no_tasks() {
        let text = json!([{"type": "text", "text": "hi"}]);
        let mut children = play(&[
            call(
                "c1",
                json!({"name": "Scout", "subagent_type": "Explore", "description": "a\n b"}),
            ),
            call("c2", json!({})),
            frame(json!("c1"), text.clone()),
            frame(json!("c2"), text),
        ]);
        assert_eq!(statuses(&children), [("c1", "running"), ("c2", "running")]);
        assert_eq!(children.listed()[0].title.as_deref(), Some("Scout"));
        assert_eq!(children.listed()[0].description.as_deref(), Some("a b"));
        assert_eq!(
            children.listed()[1].title.as_deref(),
            Some("Claude subagent")
        );
        children.observe(&result("c1"), 5);
        children.finish_all("failed", 6);
        assert_eq!(statuses(&children), [("c1", "completed"), ("c2", "failed")]);
    }
}
