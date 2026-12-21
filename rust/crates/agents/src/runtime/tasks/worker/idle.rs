//! Shadow of the worker's `idle`: no prompt in flight, no Claude turn open,
//! no queued message, no open permission and no running subagent. Rust derives
//! it from the worker's `paseo_claude_activity` frames (SDK turn brackets and
//! command lifecycle, permission requests, the prompt RPC) and its own
//! subagent state, and compares it with the `idle` of each probed inventory.
//! TypeScript stays in charge.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;

use super::super::DecisionComparison;
use crate::providers::RuntimeSafetyAuthority;

#[derive(Deserialize)]
struct Frame {
    input: Input,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Input {
    /// The worker's `session/prompt` started or settled.
    Prompt {
        active: bool,
    },
    /// Claude opened a turn (`system/init`).
    Init,
    /// Claude closed its turn.
    Result,
    /// A message written to Claude: queued, started, completed or cancelled.
    Command {
        id: String,
        state: String,
    },
    Permission {
        id: String,
        open: bool,
    },
}

#[derive(Default)]
pub(super) struct Activity {
    prompt: bool,
    turn: bool,
    queued: HashSet<String>,
    permissions: HashSet<String>,
    counts: DecisionComparison,
}

impl Activity {
    pub(super) fn new() -> Self {
        let mut activity = Self::default();
        activity.counts.authority = RuntimeSafetyAuthority::Typescript;
        activity
    }

    pub(super) fn apply(&mut self, update: &Value) {
        let Ok(frame) = Frame::deserialize(update) else {
            self.counts.invalid += 1;
            tracing::warn!("invalid Claude activity frame");
            return;
        };
        match frame.input {
            Input::Prompt { active } => self.prompt = active,
            Input::Init => self.turn = true,
            Input::Result => self.turn = false,
            Input::Command { id, state } => {
                if state == "queued" {
                    self.queued.insert(id);
                } else {
                    self.queued.remove(&id);
                    if state == "started" {
                        self.turn = true;
                    }
                }
            }
            Input::Permission { id, open } => {
                if open {
                    self.permissions.insert(id);
                } else {
                    self.permissions.remove(&id);
                }
            }
        }
    }

    /// A fresh Claude process has no turn of its own in flight.
    pub(super) fn process_restarted(&mut self) {
        self.turn = false;
    }

    pub(super) fn idle(&self, running_children: bool) -> bool {
        !self.prompt
            && !self.turn
            && self.queued.is_empty()
            && self.permissions.is_empty()
            && !running_children
    }

    /// Compares with the worker's idle from a safety probe.
    pub(super) fn compare(&mut self, typescript: bool, running_children: bool) {
        let rust = self.idle(running_children);
        let counts = &mut self.counts;
        counts.compared += 1;
        if rust == typescript {
            counts.matched += 1;
            return;
        }
        counts.mismatched += 1;
        tracing::warn!(
            rust_idle = rust,
            typescript_idle = typescript,
            prompt = self.prompt,
            turn = self.turn,
            queued = self.queued.len(),
            permissions = self.permissions.len(),
            running_children,
            "Claude idle: Rust and TypeScript disagree"
        );
    }

    pub(super) fn counts(&self) -> DecisionComparison {
        self.counts.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(activity: &mut Activity, input: Value) {
        activity.apply(&json!({"sessionUpdate": "paseo_claude_activity", "input": input}));
    }

    #[test]
    fn idle_follows_prompts_turns_queued_messages_and_permissions() {
        let mut a = Activity::new();
        assert!(a.idle(false));
        assert!(!a.idle(true), "a running subagent keeps the session busy");
        step(&mut a, json!({"type": "prompt", "active": true}));
        step(
            &mut a,
            json!({"type": "command", "id": "m1", "state": "queued"}),
        );
        step(
            &mut a,
            json!({"type": "command", "id": "m1", "state": "started"}),
        );
        step(&mut a, json!({"type": "init"}));
        step(
            &mut a,
            json!({"type": "permission", "id": "p1", "open": true}),
        );
        step(&mut a, json!({"type": "prompt", "active": false}));
        step(&mut a, json!({"type": "result"}));
        assert!(!a.idle(false), "the permission is still open");
        step(
            &mut a,
            json!({"type": "permission", "id": "p1", "open": false}),
        );
        assert!(a.idle(false));
        // A steer queued between turns waits for Claude to start it.
        step(
            &mut a,
            json!({"type": "command", "id": "m2", "state": "queued"}),
        );
        assert!(!a.idle(false));
        step(
            &mut a,
            json!({"type": "command", "id": "m2", "state": "cancelled"}),
        );
        assert!(a.idle(false));
        // An autonomous turn opens with init alone.
        step(&mut a, json!({"type": "init"}));
        assert!(!a.idle(false));
        a.process_restarted();
        assert!(a.idle(false));
    }

    #[test]
    fn counts_each_probe_by_outcome() {
        let mut a = Activity::new();
        a.compare(true, false);
        a.compare(true, true);
        a.apply(&json!({"input": {"type": "bogus"}}));
        let c = a.counts();
        assert_eq!(
            (c.authority, c.compared, c.matched, c.mismatched, c.invalid),
            (RuntimeSafetyAuthority::Typescript, 2, 1, 1, 1)
        );
    }
}
