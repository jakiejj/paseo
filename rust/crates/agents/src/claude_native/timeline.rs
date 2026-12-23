//! The main conversation's session updates (`rs-worker-events.ts`): text,
//! thinking, tool calls with their details, plans and usage. Pure.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

/// The tool fields the worker sends (`toolFields`), from the CLI's tool input.
pub(super) fn tool_fields(name: &str, input: &Value, cwd: &str) -> (&'static str, Value) {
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

    /// The card of a call that launched a subagent, named by the child.
    pub(super) fn child_card(&mut self, card: super::children::Card) -> Value {
        let open = self.open.contains(&card.id);
        if card.running() {
            self.open.insert(card.id.clone());
        } else {
            self.open.remove(&card.id);
        }
        card.update(open)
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
