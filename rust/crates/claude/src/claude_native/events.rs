//! Claude Code's stream-json messages, read the way the TypeScript worker reads
//! the SDK's: the runtime safety inputs (`rs-runtime-safety.ts`).
//! Pure: the transport decides when each one is sent.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Tools whose calls change the background inventory (`TOOLS` in rs-runtime-safety.ts).
const SAFETY_TOOLS: [&str; 5] = [
    "Bash",
    "Monitor",
    "CronCreate",
    "CronDelete",
    "ScheduleWakeup",
];
const SAFETY_TYPES: [&str; 3] = ["local_agent", "local_workflow", "local_bash"];

/// Opaque, equality-preserving labels for the private strings in runtime
/// safety frames. Keyed by digest, so command text is kept
/// only until the frame that introduces it is sent.
#[derive(Default)]
pub(super) struct Labels {
    ids: HashMap<[u8; 32], String>,
    /// The real value of each label first used since the last frame.
    fresh: Map<String, Value>,
}

impl Labels {
    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.fresh.clear();
    }

    /// The frame's `labels`: what each label it introduced stands for.
    pub(super) fn take_fresh(&mut self) -> Map<String, Value> {
        std::mem::take(&mut self.fresh)
    }

    pub(super) fn label(&mut self, value: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        let key: [u8; 32] = Sha256::digest(value.as_bytes()).into();
        if let Some(id) = self.ids.get(&key) {
            return id.clone();
        }
        let id = format!("v{}", self.ids.len() + 1);
        self.ids.insert(key, id.clone());
        self.fresh.insert(id.clone(), json!(value));
        id
    }

    fn label_of(&mut self, value: &Value) -> String {
        self.label(value.as_str().unwrap_or_default())
    }

    /// A label that keeps whether the value had surrounding whitespace.
    fn text(&mut self, value: &Value) -> Option<String> {
        let raw = value.as_str()?;
        let trimmed = raw.trim();
        let label = self.label(trimmed);
        Some(if trimmed == raw {
            label
        } else {
            format!(" {label} ")
        })
    }

    /// The runtime safety input for one CLI message, if it is one.
    pub(super) fn input(&mut self, msg: &Value) -> Option<Value> {
        match msg["type"].as_str()? {
            "system" => self.system(msg),
            "assistant" => {
                let mut tools = vec![];
                for block in msg["message"]["content"].as_array()? {
                    let name = block["name"].as_str().unwrap_or_default();
                    if block["type"] != "tool_use" || !SAFETY_TOOLS.contains(&name) {
                        continue;
                    }
                    let id = self.label_of(&block["id"]);
                    let mut input = Map::new();
                    if let Some(d) = self.text(&block["input"]["description"]) {
                        input.insert("description".into(), json!(d));
                    }
                    if let Some(c) = self.text(&block["input"]["command"]) {
                        input.insert("command".into(), json!(c));
                    }
                    tools.push(json!({"name": name, "id": id, "input": input}));
                }
                (!tools.is_empty()).then(|| json!({"type": "tools", "tools": tools}))
            }
            "stream_event" => {
                let event = &msg["event"];
                let block = &event["content_block"];
                (event["type"] == "content_block_start"
                    && block["type"] == "tool_use"
                    && block["name"] == "Monitor")
                    .then(|| {
                        let id = self.label_of(&block["id"]);
                        json!({"type": "tools", "tools": [{"name": "Monitor", "id": id}]})
                    })
            }
            _ => None,
        }
    }

    fn system(&mut self, msg: &Value) -> Option<Value> {
        match msg["subtype"].as_str()? {
            "init" => Some(json!({
                "type": "init",
                "version": parse_version(msg["claude_code_version"].as_str().unwrap_or_default()),
            })),
            "task_started" => {
                if msg["tool_use_id"].as_str().is_none_or(str::is_empty) {
                    return None;
                }
                let task = self.label_of(&msg["task_id"]);
                let tool = self.label_of(&msg["tool_use_id"]);
                Some(json!({"type": "started", "taskId": task, "toolId": tool}))
            }
            "task_notification" => {
                Some(json!({"type": "notification", "id": self.label_of(&msg["task_id"])}))
            }
            "background_tasks_changed" => {
                let mut tasks = vec![];
                for task in msg["tasks"].as_array()? {
                    let id = self.label_of(&task["task_id"]);
                    let kind = task["task_type"].as_str().unwrap_or_default();
                    let mut out = json!({
                        "task_id": id,
                        "task_type": if SAFETY_TYPES.contains(&kind) { kind } else { "other" },
                    });
                    if let Some(d) = self.text(&task["description"]) {
                        out["description"] = json!(d);
                    }
                    tasks.push(out);
                }
                Some(json!({"type": "tasks", "tasks": tasks}))
            }
            _ => None,
        }
    }

    /// The Stop hook's input (`observeStop`).
    pub(super) fn stop(&mut self, hook: &Value) -> Value {
        let mut input = json!({"type": "stop"});
        if let Some(crons) = hook["session_crons"].as_array() {
            let crons: Vec<_> = crons
                .iter()
                .map(|c| json!({"id": self.label_of(&c["id"]), "recurring": truthy(&c["recurring"])}))
                .collect();
            input["crons"] = json!(crons);
        }
        input
    }
}

/// JavaScript's `Boolean(value)` for the non-boolean values a cron may carry.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `parseClaudeCodeVersion(..)?.join(".") ?? ""`: the version next to
/// "(Claude Code)", else the first `x.y.z`.
pub(super) fn parse_version(value: &str) -> String {
    let triples = version_triples(value);
    let tagged = triples.iter().find(|(_, end)| {
        let rest = &value[*end..];
        let trimmed = rest.trim_start();
        trimmed.len() < rest.len()
            && trimmed
                .get(..13)
                .is_some_and(|t| t.eq_ignore_ascii_case("(claude code)"))
    });
    tagged
        .or_else(|| triples.iter().find(|(_, end)| !word_at(value, *end)))
        .map(|(v, _)| v.clone())
        .unwrap_or_default()
}

fn word_at(s: &str, i: usize) -> bool {
    s[i..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Every `\b\d+\.\d+\.\d+` start, as the normalized version and its end.
fn version_triples(s: &str) -> Vec<(String, usize)> {
    let bytes = s.as_bytes();
    let mut out = vec![];
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit()
            || (start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_'))
        {
            continue;
        }
        let mut parts = vec![];
        let mut i = start;
        while parts.len() < 3 {
            let from = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == from {
                break;
            }
            parts.push(&s[from..i]);
            if parts.len() < 3 {
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                } else {
                    break;
                }
            }
        }
        if parts.len() == 3 {
            let v: Vec<String> = parts
                .iter()
                .map(|p| {
                    let digits = p.trim_start_matches('0');
                    if digits.is_empty() { "0" } else { digits }.to_string()
                })
                .collect();
            out.push((v.join("."), i));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rebuild the CLI message (or the transport event) each recorded input came
    /// from. The recording's labels are first-seen ordinals, so using them as the
    /// raw strings must project back to the same labels.
    fn replay(labels: &mut Labels, input: &Value) -> Value {
        match input["type"].as_str().unwrap() {
            "reset" | "retire" => {
                labels.clear();
                input.clone()
            }
            "prompt_sent" | "prompt_withdrawn" => input.clone(),
            "stop" => {
                let mut hook = json!({"hook_event_name": "Stop"});
                if let Some(crons) = input.get("crons") {
                    hook["session_crons"] = crons.clone();
                }
                labels.stop(&hook)
            }
            kind => {
                let msg = match kind {
                    "init" => {
                        json!({"type": "system", "subtype": "init", "claude_code_version": input["version"]})
                    }
                    "tasks" => {
                        json!({"type": "system", "subtype": "background_tasks_changed", "tasks": input["tasks"]})
                    }
                    "notification" => {
                        json!({"type": "system", "subtype": "task_notification", "task_id": input["id"]})
                    }
                    "started" => {
                        json!({"type": "system", "subtype": "task_started", "task_id": input["taskId"], "tool_use_id": input["toolId"]})
                    }
                    "tools" => {
                        let tools = input["tools"].as_array().unwrap();
                        if tools.len() == 1 && tools[0].get("input").is_none() {
                            json!({"type": "stream_event", "event": {"type": "content_block_start",
                                "content_block": {"type": "tool_use", "name": tools[0]["name"], "id": tools[0]["id"]}}})
                        } else {
                            let blocks: Vec<_> = tools
                                .iter()
                                .map(|t| json!({"type": "tool_use", "name": t["name"], "id": t["id"], "input": t["input"]}))
                                .collect();
                            json!({"type": "assistant", "message": {"content": blocks}})
                        }
                    }
                    other => panic!("unknown input {other}"),
                };
                labels.input(&msg).expect("a safety input")
            }
        }
    }

    // The native transport must project CLI messages into the same inputs the
    // worker recorded, so Rust's decisions see the same transitions.
    #[test]
    fn claude_provider_parity_native_projection() {
        let cases = include_str!("../../../agents/tests/fixtures/claude-runtime-safety.jsonl");
        let mut labels = Labels::default();
        for (n, line) in cases.lines().enumerate() {
            let frame: Value = serde_json::from_str(line).unwrap();
            let input = &frame["input"];
            assert_eq!(&replay(&mut labels, input), input, "frame {}", n + 1);
        }
    }

    #[test]
    fn version_matches_typescript() {
        assert_eq!(parse_version(""), "");
        assert_eq!(parse_version("2.1.346 (Claude Code)"), "2.1.346");
        assert_eq!(parse_version("v1.2.3x 2.01.4 (claude code)"), "2.1.4");
        assert_eq!(parse_version("1.2.3"), "1.2.3");
        assert_eq!(parse_version("1.2.3a"), "");
    }
}
