//! The TypeScript worker's comparison with the Rust subagent decisions
//! (`claude_native::children::State`). The worker requests a decision before
//! routing (`rs-subagents.ts`) and sends its own answer afterwards.
//! Presentation (model, effort and usage subtitles) and workflow results read
//! from output files are not compared.

use serde::Deserialize;
use serde_json::Value;

use super::super::SubagentComparison;
use crate::claude_native::children::{Decision, Input, State};

#[derive(Deserialize)]
struct Frame {
    inputs: Vec<Input>,
    expected: Vec<Decision>,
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
            let running: Vec<_> = next.running().map(|(id, _)| id).collect();
            let foreground: Vec<_> = next
                .running()
                .filter(|(_, background)| !background)
                .map(|(id, _)| id)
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
        self.state.running().next().is_some()
    }

    pub(super) fn counts(&self) -> SubagentComparison {
        self.counts.clone()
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
