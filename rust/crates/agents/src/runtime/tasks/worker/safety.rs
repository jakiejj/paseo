//! Port of providers/claude/runtime-safety.ts. The worker projects SDK
//! messages into these operations and replaces private strings with opaque
//! identifiers, and sends its own decision with each. Both decisions are
//! kept; `[agents] claude_runtime_safety` picks the one the runtime follows.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use super::super::RuntimeSafetyComparison;
use crate::providers::RuntimeSafetyAuthority;

#[derive(Deserialize)]
struct Frame {
    input: Input,
    /// TypeScript's decision. The native Claude transport has no TypeScript
    /// side and omits it: Rust decides and nothing is compared.
    expected: Option<Decision>,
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

/// One inventory entry. Its id, description and command are the worker's
/// opaque labels; the worker's inventory carries each task's label as
/// `safetyId` next to the real values.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Item {
    pub(super) id: String,
    pub(super) kind: String,
    description: Option<String>,
    command: Option<String>,
    pub(super) can_stop: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Decision {
    can_stop_runtime: bool,
    has_pending_wakeup: bool,
    // None leaves the last publication intact. Some([]) clears it.
    inventory: Option<Vec<Item>>,
}

#[derive(Default, PartialEq)]
enum Support {
    #[default]
    Unknown,
    Supported,
    Retired,
}

/// Replays each frame into the Rust decision and counts how it compared
/// with the worker's. A worker reset clears the decision state, not the
/// counts.
#[derive(Default)]
pub(super) struct Decisions {
    state: State,
    counts: RuntimeSafetyComparison,
    /// A frame failed to parse since the last reset, so the state missed an
    /// input. Holds the runtime until the worker resets.
    lost: bool,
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

// The observer preserves leading and trailing whitespace in anonymized
// labels, so trimming and empty-string fallback remain part of the comparison.
fn label(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

impl Decisions {
    pub(super) fn new(authority: RuntimeSafetyAuthority) -> Self {
        let mut decisions = Self::default();
        decisions.counts.authority = authority;
        decisions
    }

    /// Applies one frame and compares the decisions. True when the Rust
    /// inventory changed.
    pub(super) fn compare(&mut self, update: &Value) -> bool {
        let counts = &mut self.counts;
        let Ok(frame) = Frame::deserialize(update) else {
            counts.invalid += 1;
            self.lost = true;
            tracing::warn!("invalid Claude runtime safety frame");
            return false;
        };
        if matches!(frame.input, Input::Reset | Input::Retire) {
            self.lost = false;
        }
        let actual = self.state.apply(frame.input);
        let changed = actual.inventory.is_some();
        let Some(expected) = frame.expected else {
            return changed;
        };
        counts.compared += 1;
        if actual == expected {
            counts.matched += 1;
            tracing::debug!("Claude runtime safety: Rust matched TypeScript");
            return changed;
        }
        let can_stop = actual.can_stop_runtime != expected.can_stop_runtime;
        let pending = actual.has_pending_wakeup != expected.has_pending_wakeup;
        let inventory = actual.inventory != expected.inventory;
        counts.mismatched += 1;
        counts.can_stop_mismatches += u64::from(can_stop);
        counts.pending_wakeup_mismatches += u64::from(pending);
        counts.inventory_mismatches += u64::from(inventory);
        // Inventory entries hold only the worker's opaque labels.
        tracing::warn!(
            authority = ?counts.authority,
            rust_can_stop = actual.can_stop_runtime,
            typescript_can_stop = expected.can_stop_runtime,
            rust_pending_wakeup = actual.has_pending_wakeup,
            typescript_pending_wakeup = expected.has_pending_wakeup,
            rust_inventory = ?actual.inventory,
            typescript_inventory = ?expected.inventory,
            "Claude runtime safety: Rust and TypeScript disagree"
        );
        changed
    }

    pub(super) fn can_stop_runtime(&self) -> bool {
        !self.lost && self.state.can_stop()
    }

    pub(super) fn has_pending_wakeup(&self) -> bool {
        self.lost || self.state.pending()
    }

    /// The last inventory Rust published.
    pub(super) fn inventory(&self) -> &[Item] {
        self.state.published.as_deref().unwrap_or_default()
    }

    pub(super) fn counts(&self) -> RuntimeSafetyComparison {
        self.counts.clone()
    }
}

impl State {
    fn apply(&mut self, input: Input) -> Decision {
        let inventory = match input {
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
        };
        Decision {
            can_stop_runtime: self.can_stop(),
            has_pending_wakeup: self.pending(),
            inventory,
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

#[test]
fn claude_provider_parity_runtime_safety() {
    let mut shadow = State::default();
    let cases = include_str!("../../../../tests/fixtures/claude-runtime-safety.jsonl");
    assert!(!cases.trim().is_empty());
    for (n, line) in cases.lines().enumerate() {
        let frame: Frame =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
        assert_eq!(
            Some(shadow.apply(frame.input)),
            frame.expected,
            "frame {}",
            n + 1
        );
    }
}

// A quiet warning log cannot show that comparisons ran, so the readout
// counts each outcome. A worker reset clears the decision state only.
#[test]
fn decisions_count_each_comparison_by_outcome() {
    let mut shadow = Decisions::new(RuntimeSafetyAuthority::Rust);
    let frame = |input: Value, can_stop: bool, inventory: Option<Value>| {
        let mut expected = json!({"canStopRuntime": can_stop, "hasPendingWakeup": false});
        if let Some(inventory) = inventory {
            expected["inventory"] = inventory;
        }
        json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": input, "expected": expected})
    };
    shadow.compare(&frame(json!({"type": "reset"}), true, None));
    shadow.compare(&frame(json!({"type": "prompt_sent"}), false, None));
    shadow.compare(&frame(
        json!({"type": "prompt_sent"}),
        true,
        Some(json!([])),
    ));
    shadow.compare(&json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": 1}));
    shadow.compare(&frame(json!({"type": "reset"}), true, None));
    assert_eq!(
        shadow.counts(),
        RuntimeSafetyComparison {
            authority: RuntimeSafetyAuthority::Rust,
            compared: 4,
            matched: 3,
            mismatched: 1,
            can_stop_mismatches: 1,
            pending_wakeup_mismatches: 0,
            inventory_mismatches: 1,
            invalid: 1,
        }
    );
}
