//! Claude Code's stream-json messages, read the way the TypeScript worker reads
//! the SDK's: runtime safety inputs (`rs-runtime-safety.ts`), timeline updates
//! (`rs-worker-events.ts`) and permission requests (`rs-worker-permissions.ts`).
//! Pure: the transport decides when each one is sent.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::acp::RpcError;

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
/// safety frames. Keyed by digest, so no command text is kept.
#[derive(Default)]
pub(super) struct Labels {
    ids: HashMap<[u8; 32], String>,
}

impl Labels {
    pub(super) fn clear(&mut self) {
        self.ids.clear();
    }

    pub(super) fn label(&mut self, value: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        let key: [u8; 32] = Sha256::digest(value.as_bytes()).into();
        let next = self.ids.len() + 1;
        self.ids
            .entry(key)
            .or_insert_with(|| format!("v{next}"))
            .clone()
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

/// The tool fields the worker sends (`toolFields`), from the CLI's tool input.
fn tool_fields(name: &str, input: &Value, cwd: &str) -> (&'static str, Value) {
    match name {
        "Bash" => (
            "execute",
            json!({"command": input["command"], "cwd": input.get("cwd").cloned().unwrap_or(json!(cwd))}),
        ),
        "Read" => (
            "read",
            json!({"filePath": input["file_path"], "offset": input["offset"], "limit": input["limit"]}),
        ),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => (
            "edit",
            json!({
                "type": if name == "Write" { "write" } else { "edit" },
                "filePath": input.get("file_path").or_else(|| input.get("notebook_path")),
                "oldString": input.get("old_string"),
                "newString": input.get("new_string"),
                "content": input.get("content"),
            }),
        ),
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => (
            "search",
            json!({"query": input.get("query").or_else(|| input.get("pattern"))}),
        ),
        "WebFetch" => (
            "fetch",
            json!({"url": input["url"], "prompt": input["prompt"]}),
        ),
        "ExitPlanMode" => ("other", json!({"plan": input["plan"]})),
        "Task" | "Agent" => (
            "other",
            json!({"subagent_type": input["subagent_type"], "description": input["description"]}),
        ),
        _ => ("other", input.clone()),
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The session updates for the main conversation's messages.
#[derive(Default)]
pub(super) struct Timeline {
    /// Tool calls by id: name and input.
    tools: HashMap<String, (String, Value)>,
    open: HashSet<String>,
    /// Messages whose text and thinking arrived as stream deltas.
    streamed: HashSet<String>,
    current: Option<String>,
    /// The main conversation's last request, for the context window.
    last_usage: Option<Value>,
    /// The last assistant message's error (`rate_limit`, `authentication_failed`, ...).
    pub(super) error_kind: Option<String>,
}

impl Timeline {
    pub(super) fn updates(&mut self, msg: &Value, cwd: &str) -> Vec<Value> {
        // A subagent's messages belong to the child's panel.
        if !msg["parent_tool_use_id"].is_null() {
            return vec![];
        }
        let mut out = vec![];
        match msg["type"].as_str().unwrap_or_default() {
            "stream_event" => {
                let event = &msg["event"];
                match event["type"].as_str().unwrap_or_default() {
                    "message_start" => {
                        self.current = event["message"]["id"].as_str().map(String::from);
                    }
                    "content_block_delta" => {
                        let delta = &event["delta"];
                        let (kind, text) = match delta["type"].as_str() {
                            Some("text_delta") => ("agent_message_chunk", &delta["text"]),
                            Some("thinking_delta") => ("agent_thought_chunk", &delta["thinking"]),
                            _ => return out,
                        };
                        if let Some(id) = &self.current {
                            self.streamed.insert(id.clone());
                        }
                        if let Some(text) = text.as_str() {
                            out.push(chunk(kind, text));
                        }
                    }
                    _ => {}
                }
            }
            "assistant" => {
                let message = &msg["message"];
                if let Some(e) = msg["error"].as_str() {
                    self.error_kind = Some(e.into());
                }
                if message["usage"].is_object() {
                    self.last_usage = Some(message["usage"].clone());
                }
                let streamed = message["id"]
                    .as_str()
                    .is_some_and(|id| self.streamed.contains(id));
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str().unwrap_or_default() {
                        "text" if !streamed => {
                            if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) {
                                out.push(chunk("agent_message_chunk", t));
                            }
                        }
                        "thinking" if !streamed => {
                            if let Some(t) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                                out.push(chunk("agent_thought_chunk", t));
                            }
                        }
                        "tool_use" => {
                            let id = block["id"].as_str().unwrap_or_default().to_string();
                            let name = block["name"].as_str().unwrap_or_default().to_string();
                            if name == "TodoWrite" {
                                out.push(plan(&block["input"]));
                                continue;
                            }
                            self.tools
                                .insert(id.clone(), (name, block["input"].clone()));
                            out.extend(self.tool(&id, "in_progress", None, cwd));
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for block in msg["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_result" {
                        continue;
                    }
                    let id = block["tool_use_id"].as_str().unwrap_or_default();
                    let failed = block["is_error"] == true;
                    let text = result_text(&block["content"]);
                    let status = if failed { "failed" } else { "completed" };
                    out.extend(self.tool(id, status, Some(text), cwd));
                }
            }
            "result" => out.extend(self.usage(msg)),
            _ => {}
        }
        out
    }

    fn tool(&mut self, id: &str, status: &str, output: Option<String>, cwd: &str) -> Option<Value> {
        let (name, input) = self.tools.get(id)?;
        let (kind, raw_input) = tool_fields(name, input, cwd);
        let mut update = json!({
            "sessionUpdate": if self.open.contains(id) { "tool_call_update" } else { "tool_call" },
            "toolCallId": id,
            "title": name,
            "_meta": {"claudeCode": {"toolName": name}},
            "status": status,
            "kind": kind,
            "rawInput": raw_input,
        });
        if let Some(text) = output {
            update["rawOutput"] = match (status, kind) {
                ("failed", _) => json!(text),
                (_, "execute") => json!({"output": text}),
                (_, "read") => json!({"content": text}),
                (_, "search") => json!({"content": text}),
                (_, "fetch") => json!({"result": text}),
                _ => json!(text),
            };
        }
        if status == "in_progress" {
            self.open.insert(id.into());
        } else {
            self.open.remove(id);
            self.tools.remove(id);
        }
        Some(update)
    }

    fn usage(&self, result: &Value) -> Option<Value> {
        let size = result["modelUsage"]
            .as_object()?
            .values()
            .filter_map(|m| m["contextWindow"].as_u64())
            .max()?;
        let u = self.last_usage.as_ref()?;
        let used: u64 = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "output_tokens",
        ]
        .iter()
        .filter_map(|k| u[*k].as_u64())
        .sum();
        let mut update = json!({"sessionUpdate": "usage_update", "used": used, "size": size});
        if let Some(cost) = result["total_cost_usd"].as_f64() {
            update["cost"] = json!({"amount": cost, "currency": "USD"});
        }
        Some(update)
    }
}

fn chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

fn plan(input: &Value) -> Value {
    let entries: Vec<_> = input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            json!({
                "content": t["content"],
                "priority": "medium",
                "status": t["status"].as_str().unwrap_or("pending"),
            })
        })
        .collect();
    json!({"sessionUpdate": "plan", "entries": entries})
}

/// A `can_use_tool` request as the runtime sees it, and how to answer the CLI.
pub(super) struct Permission {
    pub(super) method: &'static str,
    pub(super) params: Value,
    input: Value,
    tool_use_id: Value,
    kind: Kind,
}

enum Kind {
    Tool { grant: Option<Value> },
    Question { questions: Vec<Value> },
}

const DENY_MESSAGE: &str = "The user denied this request";

impl Permission {
    pub(super) fn new(session_id: &str, req: &Value) -> Result<Self, String> {
        let name = req["tool_name"].as_str().unwrap_or_default();
        let input = if req["input"].is_object() {
            req["input"].clone()
        } else {
            json!({})
        };
        let tool_use_id = req["tool_use_id"].clone();
        let title = req["title"]
            .as_str()
            .or_else(|| req["display_name"].as_str())
            .unwrap_or(name);
        if name == "AskUserQuestion" {
            let questions = input["questions"]
                .as_array()
                .filter(|q| {
                    !q.is_empty()
                        && q.iter()
                            .all(|q| q["question"].is_string() && q["options"].is_array())
                })
                .ok_or("invalid AskUserQuestion input")?
                .clone();
            let mut properties = Map::new();
            for (index, q) in questions.iter().enumerate() {
                let field = format!("question_{index}");
                let one_of: Vec<_> = q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| json!({"const": o["label"], "title": o["label"], "description": o.get("description")}))
                    .collect();
                let select = json!({"type": "string", "oneOf": one_of});
                let mut property = json!({"title": q.get("header"), "description": q["question"]});
                if q["multiSelect"] == true {
                    property["type"] = json!("array");
                    property["items"] = select;
                } else {
                    property["type"] = json!("string");
                    property["oneOf"] = select["oneOf"].clone();
                }
                properties.insert(field.clone(), property);
                properties.insert(format!("{field}_custom"), json!({"type": "string"}));
            }
            return Ok(Self {
                method: "elicitation/create",
                params: json!({
                    "sessionId": session_id,
                    "toolCallId": tool_use_id,
                    "mode": "form",
                    "message": title,
                    "requestedSchema": {"type": "object", "properties": properties},
                }),
                input,
                tool_use_id,
                kind: Kind::Question { questions },
            });
        }
        let grant = session_grant(name, &input, req);
        let mut options = vec![
            json!({"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}),
            json!({"optionId": "reject_once", "name": "Deny", "kind": "reject_once"}),
        ];
        if grant.is_some() {
            options.push(json!({
                "optionId": "allow_for_session",
                "name": "Allow this command for this session",
                "kind": "allow_always",
            }));
        }
        Ok(Self {
            method: "session/request_permission",
            params: json!({
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": tool_use_id,
                    "title": title,
                    "tool_name": name,
                    "rawInput": input,
                },
                "options": options,
            }),
            input,
            tool_use_id,
            kind: Kind::Tool { grant },
        })
    }

    /// The CLI's `can_use_tool` answer for the runtime's reply.
    pub(super) fn answer(&self, result: &Result<Value, RpcError>) -> Value {
        // A tool policy's refusal says what the agent is told (`crate::tool_policy`).
        let message = result
            .as_ref()
            .ok()
            .and_then(|r| r["_meta"]["paseo"]["denyMessage"].as_str())
            .unwrap_or(DENY_MESSAGE);
        let deny = json!({"behavior": "deny", "message": message, "toolUseID": self.tool_use_id});
        let Ok(result) = result else { return deny };
        match &self.kind {
            Kind::Tool { grant } => {
                let outcome = &result["outcome"];
                if outcome["outcome"] != "selected" {
                    return deny;
                }
                let mut allow = json!({"behavior": "allow", "updatedInput": self.input, "toolUseID": self.tool_use_id});
                match outcome["optionId"].as_str() {
                    Some("allow_once") => allow,
                    Some("allow_for_session") if grant.is_some() => {
                        allow["updatedPermissions"] = json!([grant]);
                        allow
                    }
                    _ => deny,
                }
            }
            Kind::Question { questions } => {
                if result["action"] != "accept" {
                    return deny;
                }
                let content = &result["content"];
                let mut answers = Map::new();
                for (index, q) in questions.iter().enumerate() {
                    let field = format!("question_{index}");
                    let mut parts = vec![];
                    for v in [&content[&field], &content[format!("{field}_custom")]] {
                        match v {
                            Value::String(s) if !s.is_empty() => parts.push(s.clone()),
                            Value::Array(a) => parts.extend(
                                a.iter()
                                    .filter_map(|s| s.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(String::from),
                            ),
                            _ => {}
                        }
                    }
                    if !parts.is_empty()
                        && let Some(question) = q["question"].as_str()
                    {
                        answers.insert(question.into(), json!(parts.join(", ")));
                    }
                }
                if answers.is_empty() {
                    return deny;
                }
                let mut input = self.input.clone();
                input["answers"] = Value::Object(answers);
                json!({"behavior": "allow", "updatedInput": input, "toolUseID": self.tool_use_id})
            }
        }
    }

    /// The answer when the turn is cancelled under the request.
    pub(super) fn cancelled(&self) -> Value {
        json!({"behavior": "deny", "message": DENY_MESSAGE, "interrupt": true, "toolUseID": self.tool_use_id})
    }
}

/// `sessionGrant`: offer "allow for this session" only for the SDK's exact,
/// single literal Bash command, scoped to this session.
fn session_grant(name: &str, input: &Value, req: &Value) -> Option<Value> {
    let command = input["command"].as_str()?;
    let literal = !command.is_empty()
        && command.split(' ').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
        });
    let suggestions = req["permission_suggestions"].as_array()?;
    if name != "Bash"
        || !req["mcp_server"].is_null()
        || req["suppress_always_allow_rule"] == true
        || !literal
        || suggestions.len() != 1
    {
        return None;
    }
    let s = suggestions[0].as_object()?;
    let keys: HashSet<&str> = s.keys().map(String::as_str).collect();
    let rules = s.get("rules")?.as_array()?;
    let rule = rules.first()?.as_object()?;
    let rule_keys: HashSet<&str> = rule.keys().map(String::as_str).collect();
    let valid = keys == HashSet::from(["type", "behavior", "destination", "rules"])
        && s["type"] == "addRules"
        && s["behavior"] == "allow"
        && matches!(s["destination"].as_str(), Some("localSettings" | "session"))
        && rules.len() == 1
        && rule_keys == HashSet::from(["toolName", "ruleContent"])
        && rule["toolName"] == "Bash"
        && rule["ruleContent"] == command;
    valid.then(|| {
        let mut grant = Value::Object(s.clone());
        grant["destination"] = json!("session");
        grant
    })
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
        let cases = include_str!("../../tests/fixtures/claude-runtime-safety.jsonl");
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

    #[test]
    fn exact_bash_suggestion_becomes_a_session_grant() {
        let suggestion = json!({"type": "addRules", "behavior": "allow", "destination": "localSettings",
            "rules": [{"toolName": "Bash", "ruleContent": "npm test"}]});
        let req = json!({"tool_name": "Bash", "input": {"command": "npm test"},
            "tool_use_id": "t1", "permission_suggestions": [suggestion]});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.params["options"].as_array().unwrap().len(), 3);
        let answer = p.answer(&Ok(
            json!({"outcome": {"outcome": "selected", "optionId": "allow_for_session"}}),
        ));
        assert_eq!(answer["updatedPermissions"][0]["destination"], "session");
        assert_eq!(answer["behavior"], "allow");
        // A redirection is not a literal command.
        let req = json!({"tool_name": "Bash", "input": {"command": "npm test > x"},
            "tool_use_id": "t1", "permission_suggestions": [suggestion]});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.params["options"].as_array().unwrap().len(), 2);
        let cancelled = p.answer(&Ok(json!({"outcome": {"outcome": "cancelled"}})));
        assert_eq!(cancelled["behavior"], "deny");
    }

    #[test]
    fn question_answers_join_choices_and_custom_text() {
        let req = json!({"tool_name": "AskUserQuestion", "tool_use_id": "q", "input": {"questions": [
            {"question": "Which?", "multiSelect": true, "options": [{"label": "A"}, {"label": "B"}]}]}});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.method, "elicitation/create");
        let answer = p.answer(&Ok(json!({"action": "accept",
            "content": {"question_0": ["A", "B"], "question_0_custom": "C"}})));
        assert_eq!(answer["updatedInput"]["answers"]["Which?"], "A, B, C");
    }
}
