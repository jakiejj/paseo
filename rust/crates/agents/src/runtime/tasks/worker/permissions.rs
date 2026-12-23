//! Shadow of the Claude SDK worker's permission decisions: providers/claude/agent.ts
//! (`handlePermissionRequest`, `respondToPermission`, `bypassApprovesAsk`) and
//! rs-worker-permissions.ts (the ACP prompt and the reply's mapping). The decisions are the
//! native transport's (`claude_native::permissions`), so the shadow replays the worker's
//! recorded asks and answers through the same code and counts how they compare. TypeScript
//! stays authoritative; nothing here changes what the session does.
//!
//! An `ask` frame is one SDK `canUseTool` call: bypass approved it, or the Claude session made
//! a Paseo permission request and the worker an ACP prompt from it (`session/request_permission`
//! or a form `elicitation/create`). An `answer` frame is the user's ACP reply, the worker's
//! response from it, and the SDK result the session returned.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::PermissionComparison;
use crate::claude_native::permissions::{Asked, Asking, Ledger, Scope};

#[derive(Deserialize)]
struct Frame {
    input: Input,
    expected: Value,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Input {
    Ask {
        /// The Paseo request id; none when bypass approved the ask.
        id: Option<String>,
        mode: Option<String>,
        plan_resume_mode: Option<String>,
        tool_name: String,
        input: Value,
        #[serde(default)]
        options: Map<String, Value>,
        #[serde(default)]
        mcp_server_names: Vec<String>,
    },
    Answer {
        id: String,
        plan_resume_mode: Option<String>,
        /// The ACP reply; none when the worker could not show the prompt.
        result: Option<Value>,
    },
}

/// Per worker session: the native ledger for the session's asks and counts.
#[derive(Default)]
pub(super) struct Shadow {
    ledger: Ledger,
    counts: PermissionComparison,
}

impl Shadow {
    pub(super) fn compare(&mut self, update: &Value) {
        let Ok(frame) = Frame::deserialize(update) else {
            self.counts.invalid += 1;
            tracing::warn!("invalid Claude permission frame");
            return;
        };
        let Some(actual) = self.apply(frame.input) else {
            self.counts.invalid += 1;
            tracing::warn!("Claude permission answer for an unknown request");
            return;
        };
        let expected = frame.expected;
        let counts = &mut self.counts;
        counts.compared += 1;
        let differs: Vec<&str> = actual
            .iter()
            .filter(|(k, v)| expected.get(k.as_str()) != Some(v))
            .map(|(k, _)| k.as_str())
            .chain(
                expected
                    .as_object()
                    .into_iter()
                    .flat_map(|e| e.keys())
                    .filter(|k| !actual.contains_key(k.as_str()))
                    .map(String::as_str),
            )
            .collect();
        if differs.is_empty() {
            counts.matched += 1;
            tracing::debug!("Claude permission: Rust matched TypeScript");
            return;
        }
        counts.mismatched += 1;
        for field in &differs {
            match *field {
                "bypass" => counts.bypass_mismatches += 1,
                "retained" => counts.retention_mismatches += 1,
                "request" => counts.request_mismatches += 1,
                "prompt" => counts.prompt_mismatches += 1,
                "response" => counts.response_mismatches += 1,
                "outcome" => counts.outcome_mismatches += 1,
                _ => {}
            }
        }
        // Field names only: the values carry commands, questions and answers.
        tracing::warn!(
            fields = ?differs,
            "Claude permission: Rust and TypeScript disagree"
        );
    }

    pub(super) fn counts(&self) -> PermissionComparison {
        self.counts.clone()
    }

    /// Rust's decision for one frame, in the shape of its `expected`; `None` for an answer to a
    /// request this session never saw, or an ask the native decision cannot make.
    fn apply(&mut self, input: Input) -> Option<Map<String, Value>> {
        let mut out = Map::new();
        match input {
            Input::Ask {
                id,
                mode,
                plan_resume_mode,
                tool_name,
                input,
                options,
                mcp_server_names,
            } => {
                let id = id.unwrap_or_default();
                self.ledger.set_plan_resume(plan_resume_mode.as_deref());
                out.insert(
                    "retained".into(),
                    json!(self.ledger.retained(&tool_name, &input)),
                );
                let asked = self
                    .ledger
                    .ask(
                        Asking {
                            id: &id,
                            cli_id: &id,
                            tool: &tool_name,
                            input: &input,
                            options: &options,
                            mode: mode.as_deref(),
                        },
                        Scope {
                            session_id: "session",
                            servers: &mcp_server_names,
                            cwd: "",
                        },
                    )
                    .ok()?;
                match asked {
                    Asked::Approved(_) => {
                        out.insert("bypass".into(), json!(true));
                    }
                    Asked::Prompt {
                        method,
                        params,
                        request,
                    } => {
                        out.insert("bypass".into(), json!(false));
                        out.insert("request".into(), request);
                        out.insert(
                            "prompt".into(),
                            json!({"method": method, "params": without_session(params)}),
                        );
                    }
                    Asked::Denied { request, .. } => {
                        out.insert("bypass".into(), json!(false));
                        out.insert("request".into(), request);
                        out.insert("prompt".into(), Value::Null);
                    }
                }
            }
            Input::Answer {
                id,
                plan_resume_mode,
                result,
            } => {
                self.ledger.set_plan_resume(plan_resume_mode.as_deref());
                let answer = self.ledger.answer(&id, result.as_ref(), "")?;
                out.insert("response".into(), answer.response);
                out.insert("outcome".into(), answer.outcome);
            }
        }
        Some(out)
    }
}

/// The prompt's params as the shadow records them: the worker's, without the session id.
fn without_session(mut params: Value) -> Value {
    if let Some(p) = params.as_object_mut() {
        p.remove("sessionId");
    }
    params
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    /// The worker's recorded decisions, one session per `session` number.
    #[test]
    fn claude_provider_parity_permissions() {
        let cases = include_str!("../../../../tests/fixtures/claude-permissions.jsonl");
        let mut shadows: HashMap<u64, Shadow> = HashMap::new();
        let mut kinds = HashSet::new();
        for (n, line) in cases.lines().enumerate() {
            let mut frame: Value = serde_json::from_str(line).expect("recorded frame");
            let session = frame["session"].as_u64().expect("session number");
            let shadow = shadows.entry(session).or_default();
            let input = Input::deserialize(frame["input"].take())
                .unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
            let actual = shadow.apply(input).expect("known request");
            assert_eq!(
                Value::Object(actual),
                frame["expected"],
                "frame {}: {line}",
                n + 1
            );
            if let Some(kind) = frame["expected"]["request"]["kind"].as_str() {
                kinds.insert(kind.to_string());
            }
        }
        assert_eq!(
            kinds,
            HashSet::from(["tool", "question", "plan"].map(String::from))
        );
    }

    #[test]
    fn a_session_grant_covers_the_same_command_only_until_the_session_ends() {
        let ask = |id: &str, command: &str| {
            json!({"sessionUpdate": "paseo_claude_permission",
                "input": {"type": "ask", "id": id, "mode": "default", "planResumeMode": "default",
                    "toolName": "Bash", "input": {"command": command},
                    "options": {"suggestions": [{"type": "addRules", "behavior": "allow",
                        "destination": "localSettings",
                        "rules": [{"toolName": "Bash", "ruleContent": command}]}]},
                    "mcpServerNames": []},
                "expected": {}})
        };
        let mut shadow = Shadow::default();
        let decide = |shadow: &mut Shadow, frame: Value| {
            shadow
                .apply(Input::deserialize(&frame["input"]).expect("frame input"))
                .expect("known request")
        };
        let first = decide(&mut shadow, ask("p1", "npm test"));
        assert_eq!(first["retained"], false);
        let options = &first["prompt"]["params"]["options"];
        assert_eq!(options[2]["optionId"], "allow_for_session");
        let answered = decide(
            &mut shadow,
            json!({"input": {"type": "answer", "id": "p1", "planResumeMode": "default",
                "result": {"outcome": {"outcome": "selected", "optionId": "allow_for_session"}}}}),
        );
        assert_eq!(
            answered["outcome"]["result"]["updatedPermissions"][0]["destination"],
            "session"
        );
        assert_eq!(decide(&mut shadow, ask("p2", "npm test"))["retained"], true);
        assert_eq!(decide(&mut shadow, ask("p3", "ls"))["retained"], false);
        let mut fresh = Shadow::default();
        assert_eq!(decide(&mut fresh, ask("p1", "npm test"))["retained"], false);
    }

    #[test]
    fn counts_each_comparison_by_kind() {
        let mut shadow = Shadow::default();
        let bypass = json!({"type": "ask", "mode": "bypassPermissions", "planResumeMode": null,
            "toolName": "Bash", "input": {"command": "rm -rf dist"},
            "options": {"decisionReasonType": "safetyCheck"}, "mcpServerNames": []});
        shadow.compare(&json!({"input": bypass, "expected": {"bypass": true, "retained": false}}));
        // TypeScript prompted where Rust would bypass.
        shadow.compare(&json!({"input": bypass, "expected": {"bypass": false, "retained": false}}));
        shadow.compare(&json!({"input": 1}));
        shadow.compare(&json!({"input": {"type": "answer", "id": "nope"}, "expected": {}}));
        let c = shadow.counts();
        assert_eq!(
            (
                c.compared,
                c.matched,
                c.mismatched,
                c.bypass_mismatches,
                c.invalid
            ),
            (2, 1, 1, 1, 2)
        );
    }
}
