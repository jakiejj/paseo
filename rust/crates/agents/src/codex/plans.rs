//! A Plan-mode answer proposes work. Only an explicit Implement response
//! starts a new, ordinary prompt. In code mode a plan update is a todo list.
use serde_json::{Value, json};

use super::St;

#[derive(Default)]
pub(super) struct Modes {
    plan: Option<Value>,
    code: Option<Value>,
    pub enabled: bool,
}

impl Modes {
    pub(super) fn from_list(response: &Value) -> Self {
        let modes = response["data"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let find = |words: &[&str]| {
            modes.iter().find(|m| {
                let name = m["name"].as_str().unwrap_or_default().to_lowercase();
                words.iter().any(|w| name.contains(w))
            })
        };
        let plan = find(&["plan", "read"]);
        let code = find(&["auto", "code"]).or_else(|| {
            modes.iter().find(|m| {
                let name = m["name"].as_str().unwrap_or_default().to_lowercase();
                !name.contains("plan") && !name.contains("read")
            })
        });
        Self {
            plan: plan.cloned(),
            code: code.cloned(),
            enabled: false,
        }
    }

    pub(super) fn available(&self) -> bool {
        self.plan.is_some() && self.code.is_some()
    }

    pub(super) fn config(&self) -> Option<Value> {
        self.available().then(||json!({
            "id":"plan_mode","name":"Plan mode","type":"select","currentValue":self.enabled.to_string(),
            "options":[{"value":"false","name":"Off"},{"value":"true","name":"On"}]
        }))
    }
}

impl St {
    pub(super) fn collaboration(&self) -> Option<Value> {
        let profile = if self.modes.enabled {
            self.modes.plan.as_ref()
        } else {
            self.modes.code.as_ref()
        }?;
        let mut settings = json!({"developer_instructions":profile["developer_instructions"]});
        for (key, selected) in [("model", &self.model), ("reasoning_effort", &self.effort)] {
            if let Some(value) = selected.as_deref().or_else(|| profile[key].as_str()) {
                settings[key] = json!(value);
            }
        }
        Some(json!({"mode":profile["mode"].as_str().unwrap_or("code"),"settings":settings}))
    }

    pub(super) fn proposal(&mut self, method: &str, p: &Value) -> bool {
        if !self.modes.enabled {
            return false;
        }
        let Some(turn) = self.turn.as_mut() else {
            return false;
        };
        if let (Some(id), Some(other)) = (&turn.id, p["turnId"].as_str())
            && other != id
        {
            return false;
        }
        let text = match method {
            "turn/plan/updated" => p["plan"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["step"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(step)
                .collect::<Vec<_>>()
                .join("\n"),
            "item/completed" if matches!(p["item"]["type"].as_str(), Some("plan" | "Plan")) => {
                p["item"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .map(str::trim_end)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string()
            }
            _ => return false,
        };
        if !text.is_empty() {
            turn.proposal = Some(text);
        }
        true
    }
}

fn step(text: &str) -> String {
    let prefix = text.split_whitespace().next().unwrap_or_default();
    if matches!(prefix, "-" | "*" | "+")
        || (prefix.len() <= 6 && prefix.chars().all(|c| c == '#'))
        || prefix
            .strip_suffix('.')
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        text.to_string()
    } else {
        format!("- {text}")
    }
}

pub(crate) fn request(text: &str) -> Value {
    json!({
        "toolCall":{"tool_name":"CodexPlanApproval","sessionUpdate":"tool_call","title":"Plan","kind":"switch_mode","status":"in_progress","outlivesTurn":true,"toolCallId":paseo_core::ids::new_id("plan"),"rawInput":{"plan":text}},
        "options":[{"optionId":"dismiss","name":"Dismiss","kind":"reject_once"},{"optionId":"implement","name":"Implement","kind":"allow_once"}]
    })
}

pub(crate) fn follow_up(text: &str) -> String {
    format!(
        "The user approved the plan. Implement it now. Do not restate or revise the plan unless blocked.\n\nApproved plan:\n\n{text}\n\nCarry out the work, make the necessary code changes, and verify the result."
    )
}
