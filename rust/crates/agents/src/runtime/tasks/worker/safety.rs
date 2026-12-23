//! Port of providers/claude/runtime-safety.ts. The native transport projects the
//! CLI's messages into these operations (`claude_native::events`) and replaces private
//! strings with opaque labels. Each frame also resolves the labels it introduced, so the
//! inventory can show each task's real id, description and command (see [`Detail`]).
//! Never log those values.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

#[derive(Deserialize)]
struct Frame {
    input: Input,
    /// The real value of each label this frame introduced.
    #[serde(default)]
    labels: HashMap<String, String>,
    /// When the transport sent the frame, ms since the epoch.
    #[serde(default)]
    at: Option<i64>,
}

/// A task's real fields, resolved from the labels the frames carried.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Detail {
    pub(crate) id: String,
    pub(crate) description: Option<String>,
    pub(crate) command: Option<String>,
    /// The time of the frame that first listed the task.
    pub(crate) started_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Input {
    Reset,
    Retire,
    PromptSent,
    PromptWithdrawn,
    Init { version: String },
    Stop { crons: Option<Vec<Cron>> },
    Tasks { tasks: Vec<LiveTask> },
    Notification { id: String },
    Started { task_id: String, tool_id: String },
    Tools { tools: Vec<Tool> },
}

#[derive(Deserialize)]
struct Cron {
    id: String,
    recurring: bool,
}

#[derive(Deserialize)]
struct LiveTask {
    task_id: String,
    task_type: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Tool {
    name: String,
    id: String,
    input: Option<ToolInput>,
}

#[derive(Deserialize)]
struct ToolInput {
    description: Option<String>,
    command: Option<String>,
}

/// One inventory entry. Its id, description and command are opaque labels.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Item {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) description: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) can_stop: bool,
}

#[derive(Default, PartialEq)]
enum Support {
    #[default]
    Unknown,
    Supported,
    Retired,
}

/// Replays each frame into the decision state.
#[derive(Default)]
pub(crate) struct Decisions {
    state: State,
    /// A frame failed to parse since the last reset, so the state missed an
    /// input. Holds the runtime until the next reset.
    lost: bool,
    /// Real values by label, cleared with the state.
    labels: HashMap<String, String>,
    /// When each listed item first appeared, by label.
    first_seen: HashMap<String, i64>,
}

#[derive(Default)]
struct State {
    support: Support,
    turn_seen: bool,
    init_seen: bool,
    tasks: Vec<LiveTask>,
    awaiting: HashSet<String>,
    monitors: HashSet<String>,
    inputs: HashMap<String, ToolInput>,
    tools: HashMap<String, String>,
    crons: usize,
    crons_unknown: bool,
    wakeups: Vec<String>,
    published: Option<Vec<Item>>,
}

// The projection keeps whether a value had surrounding whitespace, so trimming and
// the empty-string fallback happen here, as in runtime-safety.ts.
fn label(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

impl Decisions {
    /// Applies one frame. True when the inventory changed.
    pub(crate) fn apply(&mut self, update: &Value) -> bool {
        let Ok(frame) = Frame::deserialize(update) else {
            self.lost = true;
            tracing::warn!("invalid Claude runtime safety frame");
            return false;
        };
        if matches!(frame.input, Input::Reset | Input::Retire) {
            self.lost = false;
            self.labels.clear();
            self.first_seen.clear();
        }
        self.labels.extend(frame.labels);
        let Some(items) = self.state.apply(frame.input) else {
            return false;
        };
        self.first_seen
            .retain(|id, _| items.iter().any(|i| &i.id == id));
        if let Some(at) = frame.at {
            for item in &items {
                self.first_seen.entry(item.id.clone()).or_insert(at);
            }
        }
        true
    }

    pub(crate) fn can_stop_runtime(&self) -> bool {
        !self.lost && self.state.can_stop()
    }

    pub(crate) fn has_pending_wakeup(&self) -> bool {
        self.lost || self.state.pending()
    }

    /// The last inventory Rust published.
    pub(crate) fn inventory(&self) -> &[Item] {
        self.state.published.as_deref().unwrap_or_default()
    }

    /// The item's real fields, or None while a label is unresolved.
    pub(crate) fn detail(&self, item: &Item) -> Option<Detail> {
        let real = |label: &Option<String>| match label {
            Some(label) => self.labels.get(label).cloned().map(Some),
            None => Some(None),
        };
        let (id, description) = match item.id.strip_prefix("wakeup:") {
            Some(cron) => (
                format!("wakeup:{}", self.labels.get(cron)?),
                item.description.clone(),
            ),
            None => (self.labels.get(&item.id)?.clone(), real(&item.description)?),
        };
        Some(Detail {
            id,
            description,
            command: real(&item.command)?,
            started_at: self.first_seen.get(&item.id).copied(),
        })
    }
}

impl State {
    /// The new inventory, when the input changed it. `Some([])` clears it.
    fn apply(&mut self, input: Input) -> Option<Vec<Item>> {
        match input {
            Input::Reset | Input::Retire => {
                *self = Self::default();
                if matches!(input, Input::Retire) {
                    self.support = Support::Retired;
                }
                None
            }
            Input::PromptSent => {
                self.turn_seen = true;
                None
            }
            Input::PromptWithdrawn => {
                if !self.init_seen {
                    self.turn_seen = false;
                }
                None
            }
            _ if self.support == Support::Retired => None,
            Input::Stop { crons } => {
                self.crons_unknown = false;
                crons.and_then(|crons| {
                    self.crons = crons.len();
                    self.wakeups = crons
                        .into_iter()
                        .filter(|c| !c.recurring)
                        .map(|c| c.id)
                        .collect();
                    self.changed_inventory()
                })
            }
            Input::Init { version } => {
                self.turn_seen = true;
                self.init_seen = true;
                // Observer has already selected the Claude Code version from
                // any multi-version banner using parseClaudeCodeVersion.
                if self.support == Support::Unknown
                    && paseo_plugin::version::parse_semver_triplet(&version)
                        .is_some_and(|v| v >= [2, 1, 292])
                {
                    self.support = Support::Supported;
                    self.changed_inventory()
                } else {
                    None
                }
            }
            Input::Tasks { tasks } => {
                self.support = Support::Supported;
                // The roster can empty before the completion reaches Claude.
                self.awaiting
                    .extend(tasks.iter().map(|t| t.task_id.clone()));
                self.tasks = tasks;
                self.changed_inventory()
            }
            Input::Notification { id } => {
                self.awaiting.remove(&id);
                None
            }
            Input::Started { task_id, tool_id } => {
                self.tools.insert(task_id, tool_id);
                self.refresh_tools()
            }
            Input::Tools { tools } => {
                for tool in tools {
                    match tool.name.as_str() {
                        "CronCreate" | "CronDelete" | "ScheduleWakeup" => self.crons_unknown = true,
                        "Bash" | "Monitor" => {
                            if tool.name == "Monitor" {
                                self.monitors.insert(tool.id.clone());
                            }
                            // A streamed Monitor start has no input yet.
                            if let Some(input) = tool.input {
                                self.inputs.insert(tool.id, input);
                            }
                        }
                        _ => {}
                    }
                }
                self.refresh_tools()
            }
        }
    }

    fn pending(&self) -> bool {
        !self.tasks.is_empty() || !self.awaiting.is_empty() || !self.wakeups.is_empty()
    }

    fn can_stop(&self) -> bool {
        (self.support == Support::Unknown && !self.turn_seen)
            || (self.support == Support::Supported
                && self.crons == 0
                && !self.crons_unknown
                && !self.pending())
    }

    fn refresh_tools(&mut self) -> Option<Vec<Item>> {
        if self.support == Support::Supported && !self.tasks.is_empty() {
            self.changed_inventory()
        } else {
            None
        }
    }

    fn changed_inventory(&mut self) -> Option<Vec<Item>> {
        let mut items = Vec::new();
        for task in &self.tasks {
            if matches!(task.task_type.as_str(), "local_agent" | "local_workflow") {
                continue;
            }
            let shell = task.task_type == "local_bash";
            let tool = self.tools.get(&task.task_id);
            let input = tool.and_then(|id| self.inputs.get(id));
            let kind = if tool.is_some_and(|id| self.monitors.contains(id)) {
                "monitor"
            } else if shell {
                "shell"
            } else {
                "other"
            };
            items.push(Item {
                id: task.task_id.clone(),
                kind: kind.into(),
                can_stop: shell,
                description: input
                    .and_then(|i| label(&i.description))
                    .or_else(|| label(&task.description)),
                command: input.and_then(|i| label(&i.command)),
            });
        }
        items.extend(self.wakeups.iter().map(|id| Item {
            id: format!("wakeup:{id}"),
            kind: "other".into(),
            description: Some("Scheduled wakeup".into()),
            command: None,
            can_stop: false,
        }));
        if self.published.as_ref() == Some(&items) {
            return None;
        }
        self.published = Some(items.clone());
        Some(items)
    }
}

/// What runtime-safety.ts decided after a recorded input.
#[cfg(test)]
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Decision {
    can_stop_runtime: bool,
    has_pending_wakeup: bool,
    // None leaves the last publication intact. Some([]) clears it.
    inventory: Option<Vec<Item>>,
}

// The recording is frozen: its TypeScript recorder is gone.
#[test]
fn claude_provider_parity_runtime_safety() {
    #[derive(Deserialize)]
    struct Recorded {
        input: Input,
        expected: Decision,
    }
    let mut state = State::default();
    let cases = include_str!("../../../../tests/fixtures/claude-runtime-safety.jsonl");
    assert!(!cases.trim().is_empty());
    for (n, line) in cases.lines().enumerate() {
        let recorded: Recorded =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
        let inventory = state.apply(recorded.input);
        let actual = Decision {
            can_stop_runtime: state.can_stop(),
            has_pending_wakeup: state.pending(),
            inventory,
        };
        assert_eq!(actual, recorded.expected, "frame {}", n + 1);
    }
}

/// TypeScript's real inventory after a recorded transition.
#[cfg(test)]
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct RealItem {
    id: String,
    kind: String,
    can_stop: bool,
    description: Option<String>,
    #[serde(default)]
    command: Option<String>,
}

// Rust resolves its own inventory to real fields from the labels each frame
// carries, and must name the same tasks TypeScript listed. The recording is frozen.
#[test]
fn claude_provider_parity_task_details() {
    #[derive(Deserialize)]
    struct Recorded {
        input: Value,
        #[serde(default)]
        labels: Value,
        tasks: Option<Vec<RealItem>>,
    }
    let mut decisions = Decisions::default();
    let cases = include_str!("../../../../tests/fixtures/claude-task-details.jsonl");
    let mut checked = 0;
    for (n, line) in cases.lines().enumerate() {
        let r: Recorded =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
        let mut frame = json!({"input": r.input, "at": n});
        if r.labels.is_object() {
            frame["labels"] = r.labels;
        }
        decisions.apply(&frame);
        let Some(tasks) = r.tasks else { continue };
        let actual: Vec<RealItem> = decisions
            .inventory()
            .iter()
            .map(|item| {
                let d = decisions
                    .detail(item)
                    .unwrap_or_else(|| panic!("frame {}: unresolved {}", n + 1, item.id));
                RealItem {
                    id: d.id,
                    kind: item.kind.clone(),
                    can_stop: item.can_stop,
                    description: d.description,
                    command: d.command,
                }
            })
            .collect();
        assert_eq!(actual, tasks, "frame {}", n + 1);
        checked += 1;
    }
    assert!(checked > 5, "only {checked} inventories compared");
}

#[test]
fn a_task_starts_when_rust_first_lists_it_and_labels_reset_with_the_state() {
    let mut decisions = Decisions::default();
    let frame =
        |input: Value, at: i64, labels: Value| json!({"input": input, "at": at, "labels": labels});
    let task =
        |id: &str| json!({"type": "tasks", "tasks": [{"task_id": id, "task_type": "local_bash"}]});
    decisions.apply(&frame(json!({"type": "prompt_sent"}), 1, json!({})));
    decisions.apply(&frame(task("v1"), 10, json!({"v1": "bash-1"})));
    decisions.apply(&frame(
        json!({"type": "tasks", "tasks": [
        {"task_id": "v1", "task_type": "local_bash"},
        {"task_id": "v2", "task_type": "local_bash"}]}),
        20,
        json!({"v2": "bash-2"}),
    ));
    let details: Vec<_> = decisions
        .inventory()
        .iter()
        .map(|i| decisions.detail(i).expect("resolved"))
        .map(|d| (d.id, d.started_at))
        .collect();
    assert_eq!(
        details,
        [("bash-1".into(), Some(10)), ("bash-2".into(), Some(20))]
    );
    decisions.apply(&frame(json!({"type": "reset"}), 30, json!({})));
    decisions.apply(&frame(task("v1"), 40, json!({})));
    let item = &decisions.inventory()[0];
    assert_eq!(decisions.detail(item), None, "a reset forgets the labels");
}
