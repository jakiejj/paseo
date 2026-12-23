//! Codex app-server shapes as ACP: thread items as `session/update`
//! payloads, approvals as `session/request_permission`, user-input
//! questions as form elicitations, and the model and mode catalog as
//! session config options.

use serde_json::{Map, Value, json};

/// The ACP update for a streamed text chunk.
pub fn text_chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

pub fn text_content(t: &str) -> Value {
    json!([{"type": "content", "content": {"type": "text", "text": t}}])
}

/// ACP tool status of an item; items without a status are in progress
/// until `item/completed`.
fn status(item: &Value, started: bool) -> &'static str {
    match item["status"].as_str() {
        Some("completed") => "completed",
        Some("failed" | "declined") => "failed",
        Some("inProgress") => "in_progress",
        Some(_) => "pending",
        None if started => "in_progress",
        None => "completed",
    }
}

fn change_kind(c: &Value) -> &str {
    c["kind"]["type"].as_str().unwrap_or("update")
}

/// The ACP tool call of a tool-like item (`tool_call` when `started`, else
/// `tool_call_update`); `None` for messages, reasoning and other items the
/// timeline gets another way.
pub fn tool_call(item: &Value, started: bool) -> Option<Value> {
    tool_update(item, started, started)
}

/// [`tool_call`] with whether Codex has finished the item said apart from
/// whether this is its first update: a replayed item is a `tool_call` and
/// only some are still running. Items with their own status ignore
/// `in_flight`.
fn tool_update(item: &Value, started: bool, in_flight: bool) -> Option<Value> {
    let id = item["id"].as_str()?;
    let ty = item["type"].as_str()?;
    let mut st = status(item, started);
    let mut u = match ty {
        "commandExecution" => {
            let command = item["command"].as_str().unwrap_or_default();
            let mut u = json!({
                "title": command, "kind": "execute",
                "rawInput": {"command": command, "cwd": item["cwd"]},
            });
            if let Some(out) = item["aggregatedOutput"].as_str().filter(|o| !o.is_empty()) {
                u["content"] = text_content(out);
            }
            if !item["exitCode"].is_null() {
                u["rawOutput"] = json!({"exitCode": item["exitCode"]});
            }
            // The timeline's failure message (TS `commandExitMessage`): Codex's own
            // error, else the exit code. Codex reports a command that could not start
            // as exit code -1, which keeps the generic message.
            if st == "failed" {
                let message = item["error"]["message"]
                    .as_str()
                    .map(String::from)
                    .or_else(|| {
                        item["exitCode"]
                            .as_i64()
                            .filter(|code| *code >= 0)
                            .map(|code| format!("Command exited with code {code}"))
                    });
                if let Some(message) = message {
                    u["rawOutput"]["message"] = json!(message);
                }
            }
            u
        }
        "fileChange" => {
            let changes = item["changes"].as_array().cloned().unwrap_or_default();
            let paths: Vec<&str> = changes.iter().filter_map(|c| c["path"].as_str()).collect();
            let (title, kind) = match changes.as_slice() {
                [c] => {
                    let path = c["path"].as_str().unwrap_or_default();
                    match change_kind(c) {
                        "add" => (format!("Write {path}"), "edit"),
                        "delete" => (format!("Delete {path}"), "delete"),
                        _ => (format!("Edit {path}"), "edit"),
                    }
                }
                _ => (format!("Edit {} files", changes.len()), "edit"),
            };
            let diff: Vec<&str> = changes.iter().filter_map(|c| c["diff"].as_str()).collect();
            let mut u = json!({
                "title": title, "kind": kind,
                "rawInput": {"changes": changes.iter().map(|c| json!({"path": c["path"], "kind": change_kind(c)})).collect::<Vec<_>>()},
                "locations": paths.iter().map(|p| json!({"path": p})).collect::<Vec<_>>(),
            });
            if !diff.is_empty() {
                u["content"] = text_content(&diff.join("\n"));
            }
            u
        }
        "mcpToolCall" => {
            let title = format!(
                "{}.{}",
                item["server"].as_str().unwrap_or("mcp"),
                item["tool"].as_str().unwrap_or("tool")
            );
            let mut u = json!({"title": title, "kind": "other", "rawInput": item["arguments"]});
            // Codex names the server, so the call needs no name parsing (TS `mapMcpToolCallItem`).
            if let Some(server) = item["server"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(tool) = item["tool"]
                    .as_str()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
            {
                u["mcp"] = json!({"server": server, "tool": tool});
            }
            if !item["result"].is_null() {
                u["rawOutput"] = item["result"].clone();
                let texts: Vec<&str> = item["result"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                if !texts.is_empty() {
                    u["content"] = text_content(&texts.join("\n"));
                }
            }
            if let Some(e) = item["error"]["message"].as_str() {
                u["rawOutput"] = json!({"error": e});
                u["content"] = text_content(e);
            }
            u
        }
        "dynamicToolCall" => {
            let mut u = json!({
                "title": item["tool"].as_str().unwrap_or("tool"), "kind": "other",
                "rawInput": item["arguments"],
            });
            let texts: Vec<&str> = item["contentItems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect();
            if !texts.is_empty() {
                u["content"] = text_content(&texts.join("\n"));
            }
            u
        }
        "webSearch" => {
            let query = item["query"].as_str().unwrap_or_default();
            // Codex reports a standalone search's hits beside the action; the timeline keeps
            // the ones that link to a web page as the search's results, as TS does.
            let results: Vec<Value> = item["results"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|hit| {
                    let mut hit = hit.clone();
                    if let Some(title) = hit["title"].as_str().map(str::trim) {
                        hit["title"] = json!(title);
                    }
                    hit
                })
                .collect();
            json!({
                "title": format!("Search: {query}"), "kind": "search", "rawInput": {"query": query},
                "rawOutput": {"toolName": "web_search", "results": results},
            })
        }
        "imageView" => {
            let path = item["path"].as_str().unwrap_or_default();
            json!({"title": format!("View {path}"), "kind": "read", "rawInput": {"path": path}})
        }
        "imageGeneration" => {
            json!({"title": "Generate image", "kind": "other", "rawInput": {"prompt": item["revisedPrompt"]}})
        }
        "collabAgentToolCall" => json!({
            "title": item["tool"].as_str().unwrap_or("agent"), "kind": "other",
            "rawInput": {"prompt": item["prompt"], "threads": item["receiverThreadIds"]},
        }),
        // The timeline shows this title as a compaction notice.
        "contextCompaction" => json!({"title": "Compact conversation", "kind": "other"}),
        "sleep" => {
            st = if in_flight {
                "in_progress"
            } else {
                "completed"
            };
            sleep(item, in_flight)
        }
        _ => return None,
    };
    // A running command can outlive the turn that started it; the timeline keeps its row open.
    if ty == "commandExecution" && st == "in_progress" {
        u["outlivesTurn"] = json!(true);
    }
    u["sessionUpdate"] = json!(if started {
        "tool_call"
    } else {
        "tool_call_update"
    });
    u["toolCallId"] = json!(id);
    u["status"] = json!(st);
    Some(u)
}

/// Codex's `clock.sleep` item (`id`, `durationMs`, no status) as TS's
/// `mapCodexSleepItem`: a `sleep` call labelled with the duration, whose
/// text is what opening the row shows.
fn sleep(item: &Value, in_flight: bool) -> Value {
    let duration = item["durationMs"]
        .as_f64()
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| sleep_duration(ms as u64));
    let verb = if in_flight { "Sleeping" } else { "Slept" };
    let text = match &duration {
        Some(d) => format!("{verb} for {d}"),
        None => verb.to_string(),
    };
    json!({
        // The label of the row's plain_text detail; TS omits it without a duration.
        "title": duration.as_deref().unwrap_or("Sleep"),
        "kind": "other",
        "content": text_content(&text),
        // The timeline's tool name, so the row reads "Sleep" as TS's `name: "sleep"`.
        "_meta": {"claudeCode": {"toolName": "sleep"}},
    })
}

/// TS `formatSleepDuration`.
fn sleep_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 1 {
        return "<1s".into();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return match secs % 60 {
            0 => format!("{mins}m"),
            s => format!("{mins}m {s}s"),
        };
    }
    match mins % 60 {
        0 => format!("{}h", mins / 60),
        m => format!("{}h {m}m", mins / 60),
    }
}

/// The text of a reasoning item: its summary, else its raw content.
pub fn reasoning_text(item: &Value) -> String {
    let join = |k: &str| {
        item[k]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let s = join("summary");
    if s.is_empty() { join("content") } else { s }
}

/// A past item as ACP updates (`session/load` replays the thread).
/// `in_flight`: Codex has not finished it (TS `CodexHistoryRow.inFlight`).
pub fn replay(item: &Value, in_flight: bool) -> Vec<Value> {
    match item["type"].as_str() {
        Some("userMessage") => {
            let text: Vec<&str> = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect();
            vec![text_chunk("user_message_chunk", &text.join("\n"))]
        }
        Some("agentMessage") => {
            vec![text_chunk(
                "agent_message_chunk",
                item["text"].as_str().unwrap_or_default(),
            )]
        }
        Some("reasoning") => vec![text_chunk("agent_thought_chunk", &reasoning_text(item))],
        _ => tool_update(item, true, in_flight).into_iter().collect(),
    }
}

/// A past thread's items, each with whether Codex is still on it. A turn
/// carries no per-item completion, so its last item is in flight while the
/// turn has no `completedAt` (TS `readLegacyRows`).
pub fn history(thread: &Value) -> impl Iterator<Item = (&Value, bool)> {
    thread["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|turn| {
            let items = turn["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let open = turn["completedAt"].is_null();
            items
                .iter()
                .enumerate()
                .map(move |(i, item)| (item, open && i + 1 == items.len()))
        })
}

/// `turn/plan/updated` as an ACP `plan`.
pub fn plan(params: &Value) -> Value {
    let entries: Vec<Value> = params["plan"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let status = match s["status"].as_str() {
                Some("completed") => "completed",
                Some("inProgress") => "in_progress",
                _ => "pending",
            };
            json!({"content": s["step"], "priority": "medium", "status": status})
        })
        .collect();
    json!({"sessionUpdate": "plan", "entries": entries})
}

/// ACP prompt blocks as Codex `UserInput`s.
pub fn user_input(blocks: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                out.push(json!({"type": "text", "text": b["text"], "text_elements": []}))
            }
            Some("image") => {
                let mime = b["mimeType"].as_str().unwrap_or("image/png");
                let data = b["data"].as_str().unwrap_or_default();
                out.push(json!({"type": "image", "url": format!("data:{mime};base64,{data}")}));
            }
            Some("resource") => {
                let r = &b["resource"];
                let uri = r["uri"].as_str().unwrap_or_default();
                let body = r["text"].as_str().unwrap_or_default();
                out.push(json!({"type": "text", "text": format!("<context uri=\"{uri}\">\n{body}\n</context>"), "text_elements": []}));
            }
            Some("resource_link") => {
                let uri = b["uri"].as_str().unwrap_or_default();
                out.push(json!({"type": "text", "text": uri, "text_elements": []}));
            }
            _ => {}
        }
    }
    out
}

/// The options of every approval: Codex decisions as ACP option ids.
pub fn approval_options(session: bool) -> Value {
    let mut o = vec![json!({"optionId": "accept", "name": "Allow", "kind": "allow_once"})];
    if session {
        o.push(json!({"optionId": "acceptForSession", "name": "Allow for this session", "kind": "allow_always"}));
    }
    o.push(json!({"optionId": "decline", "name": "Deny", "kind": "reject_once"}));
    Value::Array(o)
}

/// Default for a denied command or file change without a policy message.
pub const DENIED: &str = "Permission denied";

/// The ACP permission request for a Codex approval request.
pub fn approval_request(session_id: &str, method: &str, params: &Value) -> Value {
    let item = params["itemId"].as_str().unwrap_or_default();
    let reason = params["reason"].as_str();
    let tool = match method {
        "item/commandExecution/requestApproval" => {
            let command = params["command"].as_str().unwrap_or("command");
            json!({"tool_name":"CodexBash", "title": command, "kind": "execute",
                   "rawInput": {"command": command, "cwd": params["cwd"], "reason": reason}})
        }
        "item/fileChange/requestApproval" => json!({
            "tool_name":"CodexFileChange", "title": reason.unwrap_or("Apply file changes"), "kind": "edit",
            "rawInput": {"reason": reason, "grantRoot": params["grantRoot"]},
        }),
        _ => json!({
            "title": reason.unwrap_or("Grant permissions"), "kind": "other",
            "rawInput": {"permissions": params["permissions"], "reason": reason},
        }),
    };
    let mut tool = tool;
    tool["toolCallId"] = json!(item);
    tool["status"] = json!("pending");
    json!({
        "sessionId": session_id,
        "toolCall": tool,
        "options": approval_options(method != "item/permissions/requestApproval"),
    })
}

/// The ACP option the person picked, `None` when cancelled.
pub fn picked(outcome: &Value) -> Option<&str> {
    let o = &outcome["outcome"];
    (o["outcome"] == "selected")
        .then(|| o["optionId"].as_str())
        .flatten()
}

/// Codex's reply to an approval request.
pub fn approval_reply(method: &str, params: &Value, picked: Option<&str>) -> Value {
    if method == "item/permissions/requestApproval" {
        return match picked {
            Some("accept" | "acceptForSession") => {
                json!({"permissions": params["permissions"], "scope": "turn"})
            }
            _ => json!({"permissions": {}, "scope": "turn"}),
        };
    }
    let decision = picked
        .filter(|d| matches!(*d, "accept" | "acceptForSession" | "decline"))
        .unwrap_or("cancel");
    json!({"decision": decision})
}

/// The persistence choices Paseo labels for a Codex MCP approval: Codex's `_meta.persist`
/// value, its option id and label (TS `CODEX_MCP_PERSIST_ACTIONS`).
const MCP_PERSIST: [(&str, &str, &str); 2] = [
    ("session", "mcp_persist_session", "Allow for this session"),
    ("always", "mcp_persist_always", "Always allow"),
];

/// The persistence choices a `mcpServer/elicitation/request` offers in `_meta.persist` (one
/// value or a list), keeping only the ones Paseo can label.
fn mcp_persist_options(params: &Value) -> Vec<(&'static str, &'static str, &'static str)> {
    let persist = &params["_meta"]["persist"];
    let offered: Vec<&Value> = match persist.as_array() {
        Some(list) => list.iter().collect(),
        None => vec![persist],
    };
    MCP_PERSIST
        .into_iter()
        .filter(|(value, ..)| offered.iter().any(|o| *o == value))
        .collect()
}

/// The ACP permission request for a Codex MCP elicitation (such as a Computer Use app
/// approval), as TS's `handleMcpElicitationRequest`: Deny, the persistence choices Codex
/// offers and Allow once. `Err` is the reply for one Paseo declines unasked: a URL
/// elicitation or a form with required fields.
pub fn mcp_elicitation_request(
    session_id: &str,
    tool_call_id: &str,
    params: &Value,
) -> Result<Value, Value> {
    let declined = json!({"action": "decline", "content": null, "_meta": null});
    if !matches!(params["mode"].as_str(), Some("form" | "openai/form")) {
        return Err(declined);
    }
    if params["requestedSchema"]["required"]
        .as_array()
        .is_some_and(|r| !r.is_empty())
    {
        return Err(declined);
    }
    let server = params["serverName"].as_str().unwrap_or_default();
    let message = params["message"].as_str().unwrap_or_default();
    let mut tool = json!({
        "toolCallId": tool_call_id,
        "tool_name":"CodexMcpElicitation", "title": format!("MCP approval: {server}"),
        "kind": "other",
        "status": "pending",
        "rawInput": {
            "mode": params["mode"],
            "requestedSchema": params["requestedSchema"],
            "url": params["url"],
        },
    });
    if !message.is_empty() {
        tool["content"] = text_content(message);
    }
    let meta = &params["_meta"];
    if meta["codex_approval_kind"] == "mcp_tool_call"
        && let Some(name) = meta["tool_name"].as_str().filter(|n| !n.is_empty())
    {
        tool["tool_name"] = json!(format!("{server}.{name}"));
        tool["mcp"] = json!({"server": server, "tool": name});
    }
    let persist = mcp_persist_options(params);
    let options =
        if persist.is_empty() {
            json!([
                {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
            ])
        } else {
            let mut o = vec![json!({"optionId": "deny", "name": "Deny", "kind": "reject_once"})];
            o.extend(persist.iter().map(
                |(_, id, label)| json!({"optionId": id, "name": label, "kind": "allow_always"}),
            ));
            o.push(json!({"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}));
            Value::Array(o)
        };
    Ok(json!({"sessionId": session_id, "toolCall": tool, "options": options}))
}

/// Codex's reply to an MCP elicitation for the option the person `picked` (`None` when
/// cancelled), with the persistence choice when they picked one Codex offered.
pub fn mcp_elicitation_reply(params: &Value, picked: Option<&str>) -> Value {
    let action = match picked {
        Some("deny") => "decline",
        Some(_) => "accept",
        None => "cancel",
    };
    let persist = picked.and_then(|id| {
        mcp_persist_options(params)
            .into_iter()
            .find(|(_, option, _)| *option == id)
    });
    json!({
        "action": action,
        "content": if action == "accept" { json!({}) } else { Value::Null },
        "_meta": persist.map(|(value, ..)| json!({"persist": value})),
    })
}

/// A `item/tool/requestUserInput` as an ACP form elicitation. Fields are
/// `qNN` (and `qNN_note` for a free-text answer beside the options), so
/// their sorted order is the questions' order.
pub fn user_input_form(session_id: &str, params: &Value) -> Value {
    let mut props = Map::new();
    for (i, q) in params["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let key = format!("q{i:02}");
        let mut p = json!({
            "type": "string",
            "title": q["question"],
            "description": q["header"],
        });
        let options: Vec<Value> = q["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| json!({"const": o["label"], "title": o["label"], "description": o["description"]}))
            .collect();
        let has_options = !options.is_empty();
        if has_options {
            p["oneOf"] = Value::Array(options);
        }
        props.insert(key.clone(), p);
        if has_options && q["isOther"] == true {
            props.insert(
                format!("{key}_note"),
                json!({"type": "string", "title": "Other"}),
            );
        }
    }
    json!({
        "sessionId": session_id,
        "toolCallId": params["itemId"],
        "mode": "form",
        "message": "Codex has a question",
        "requestedSchema": {"type": "object", "properties": props},
    })
}

/// Codex's `{answers}` for the elicitation reply `reply`.
pub fn user_input_answers(params: &Value, reply: &Value) -> Value {
    let mut answers = Map::new();
    if reply["action"] != "accept" {
        return json!({"answers": answers});
    }
    let content = &reply["content"];
    for (i, q) in params["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(id) = q["id"].as_str() else { continue };
        let key = format!("q{i:02}");
        let mut list: Vec<Value> = match &content[&key] {
            Value::String(s) if !s.is_empty() => vec![json!(s)],
            Value::Array(a) => a.iter().filter(|v| v.is_string()).cloned().collect(),
            _ => vec![],
        };
        if let Some(note) = content[format!("{key}_note")]
            .as_str()
            .filter(|n| !n.is_empty())
        {
            list.push(json!(note));
        }
        answers.insert(id.to_string(), json!({"answers": list}));
    }
    json!({"answers": answers})
}

/// The modes: Codex approval policy and sandbox presets (as codex-acp's).
pub const MODES: &[(&str, &str, &str)] = &[
    (
        "read-only",
        "Read only",
        "Read files; ask before editing or running commands",
    ),
    (
        "auto",
        "Default",
        "Edit files and run commands in the workspace; ask for anything else",
    ),
    (
        AUTO_REVIEW_MODE,
        "Auto-review",
        "Same workspace-write permissions as Default, but eligible on-request approvals are routed through the auto-reviewer subagent",
    ),
    (
        "full-access",
        "Full access",
        "Edit files, run commands and use the network without asking",
    ),
];
pub const DEFAULT_MODE: &str = "auto";
/// [`DEFAULT_MODE`]'s policy with a reviewer subagent answering approvals. Codex 0.115.0+.
pub const AUTO_REVIEW_MODE: &str = "auto-review";

/// [`MODES`], without Auto-review when the running Codex does not have it.
pub fn modes(
    auto_review: bool,
) -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> {
    MODES
        .iter()
        .filter(move |(id, _, _)| auto_review || *id != AUTO_REVIEW_MODE)
}

/// A mode's `approvalsReviewer`: who answers approval requests.
pub fn mode_reviewer(mode: &str) -> &'static str {
    if mode == AUTO_REVIEW_MODE {
        "auto_review"
    } else {
        "user"
    }
}

/// Whether a thread's `approvalsReviewer` is the reviewer subagent, under either of its names.
pub fn is_auto_reviewer(reviewer: &Value) -> bool {
    matches!(reviewer.as_str(), Some("auto_review" | "guardian_subagent"))
}

/// `(approvalPolicy, sandbox mode, turn sandboxPolicy)` of a mode.
pub fn mode_policy(mode: &str) -> (&'static str, &'static str, Value) {
    match mode {
        "read-only" => ("on-request", "read-only", json!({"type": "readOnly"})),
        "full-access" => (
            "never",
            "danger-full-access",
            json!({"type": "dangerFullAccess"}),
        ),
        _ => (
            "on-request",
            "workspace-write",
            json!({"type": "workspaceWrite"}),
        ),
    }
}

/// The reasoning efforts a Codex model offers.
fn efforts(model: &Value) -> Vec<&str> {
    model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["reasoningEffort"].as_str())
        .collect()
}

/// The base id and optional effort from an ACP model choice (`model[effort]`).
pub(crate) fn split_model_choice(value: &str) -> (&str, Option<&str>) {
    match value.strip_suffix(']').and_then(|v| v.rsplit_once('[')) {
        Some((model, effort)) if !model.is_empty() && !effort.is_empty() => (model, Some(effort)),
        _ => (value, None),
    }
}

/// Resolve a model choice against Codex's model catalog. A bare model keeps
/// the current effort when the model supports it, otherwise uses its default.
pub fn resolve_model_choice(
    models: &[Value],
    value: &str,
    current_model: Option<&str>,
    current_effort: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let (base, requested_effort) = split_model_choice(value);
    let found = models.iter().find(|m| {
        m["id"].as_str().is_some_and(|id| {
            let (id_base, _) = split_model_choice(id);
            id == base || id_base == base
        }) || m["model"].as_str() == Some(base)
    });
    let Some(model) = found else {
        return Err(format!("Codex does not offer model {base}"));
    };
    let id = model["id"].as_str().unwrap_or(base);
    let (id_base, _) = split_model_choice(id);
    let model_id = model["model"].as_str().unwrap_or(id_base).to_string();
    let supported = efforts(model);
    let effort = if let Some(want) = requested_effort {
        if !supported.contains(&want) && !supported.is_empty() {
            return Err(format!(
                "Codex model {base} does not offer reasoning effort {want}"
            ));
        }
        Some(want.to_string())
    } else {
        current_effort
            .filter(|e| {
                current_model.is_some_and(|m| split_model_choice(m).0 == base)
                    && supported.contains(e)
            })
            .map(String::from)
            .or_else(|| default_effort(models, id).or_else(|| default_effort(models, base)))
    };
    Ok((model_id, effort))
}

/// A model's default effort, if it offers efforts.
pub fn default_effort(models: &[Value], model: &str) -> Option<String> {
    let (base, _) = split_model_choice(model);
    let m = models.iter().find(|m| {
        m["id"]
            .as_str()
            .is_some_and(|id| split_model_choice(id).0 == base)
            || m["model"].as_str() == Some(base)
    })?;
    let list = efforts(m);
    m["defaultReasoningEffort"]
        .as_str()
        .filter(|d| list.contains(d))
        .or_else(|| list.first().copied())
        .map(String::from)
}

/// Whether `effort` is one of `model`'s (true for an unknown model).
pub fn effort_valid(models: &[Value], model: &str, effort: &str) -> bool {
    let (base, _) = split_model_choice(model);
    models
        .iter()
        .find(|m| {
            m["id"]
                .as_str()
                .is_some_and(|id| split_model_choice(id).0 == base)
                || m["model"].as_str() == Some(base)
        })
        .is_none_or(|m| efforts(m).contains(&effort))
}

/// The session config options: mode, model (with each model's efforts in
/// `_meta.reasoningEfforts`) and the current model's reasoning effort.
pub fn config_options(
    models: &[Value],
    auto_review: bool,
    mode: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Value {
    let mut opts = vec![json!({
        "id": "mode", "name": "Mode", "category": "mode", "type": "select",
        "currentValue": mode,
        "options": modes(auto_review).map(|(id, name, d)| json!({"value": id, "name": name, "description": d})).collect::<Vec<_>>(),
    })];
    if !models.is_empty() {
        let choices: Vec<Value> = models
            .iter()
            .flat_map(|m| {
                let efforts: Vec<Value> = m["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| json!({"value": e["reasoningEffort"], "label": e["reasoningEffort"], "description": e["description"]}))
                    .collect();
                let id = m["id"].as_str().unwrap_or_default();
                let (base, _) = split_model_choice(id);
                let mut ids = vec![base.to_string()];
                ids.extend(efforts.iter().filter_map(|e| {
                    Some(format!("{}[{}]", base, e["value"].as_str()?))
                }));
                ids.dedup();
                ids.into_iter().map(move |choice_id| json!({
                    "value": choice_id,
                    "name": m["displayName"].as_str().or(m["id"].as_str()),
                    "description": m["description"],
                    "_meta": {"reasoningEfforts": efforts, "reasoningEffort": m["defaultReasoningEffort"]},
                }))
            })
            .collect();
        opts.push(json!({
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": model.map(|m| {
                let (base, explicit_effort) = split_model_choice(m);
                let qualified = models.iter().any(|model| {
                    model["id"].as_str().is_some_and(|id| {
                        let (id_base, id_effort) = split_model_choice(id);
                        id_base == base && id_effort.is_some()
                    })
                });
                match explicit_effort
                    .map(String::from)
                    .or_else(|| {
                        qualified
                            .then(|| effort.map(String::from).or_else(|| default_effort(models, base)))
                            .flatten()
                    })
                {
                    Some(e) => format!("{base}[{e}]"),
                    None => m.to_string(),
                }
            }), "options": choices,
        }));
    }
    if let Some(m) = model.and_then(|id| {
        let (base, _) = split_model_choice(id);
        models.iter().find(|m| {
            m["id"]
                .as_str()
                .is_some_and(|v| split_model_choice(v).0 == base)
                || m["model"].as_str() == Some(base)
        })
    }) {
        let list = efforts(m);
        if !list.is_empty() {
            opts.push(json!({
                "id": "reasoning_effort", "name": "Thinking", "category": "thought_level",
                "type": "select", "currentValue": effort,
                "options": list.iter().map(|e| json!({"value": e, "name": e})).collect::<Vec<_>>(),
            }));
        }
    }
    Value::Array(opts)
}

/// ACP `mcpServers` as Codex's `mcp_servers` config table.
pub fn mcp_config(servers: &Value) -> Value {
    let mut out = Map::new();
    for s in servers.as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str() else {
            continue;
        };
        let pairs = |v: &Value| -> Map<String, Value> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((p["name"].as_str()?.to_string(), p["value"].clone())))
                .collect()
        };
        let cfg = if let Some(url) = s["url"].as_str() {
            json!({"url": url, "http_headers": pairs(&s["headers"])})
        } else if let Some(cmd) = s["command"].as_str() {
            json!({"command": cmd, "args": s["args"], "env": pairs(&s["env"])})
        } else {
            continue;
        };
        out.insert(name.to_string(), cfg);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_model_uses_current_effort_then_model_default() {
        let models = vec![json!({
            "id": "gpt-6-luna[low]", "model": "gpt-6-luna",
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low"}, {"reasoningEffort": "medium"}
            ]
        })];
        assert_eq!(
            resolve_model_choice(&models, "gpt-6-luna", Some("gpt-6-luna"), Some("low")),
            Ok(("gpt-6-luna".into(), Some("low".into())))
        );
        assert_eq!(
            resolve_model_choice(&models, "gpt-6-luna", Some("gpt-6.2-sol"), Some("low")),
            Ok(("gpt-6-luna".into(), Some("medium".into())))
        );
        assert_eq!(
            resolve_model_choice(&models, "gpt-6-luna[low]", None, None),
            Ok(("gpt-6-luna".into(), Some("low".into())))
        );
    }

    #[test]
    fn unavailable_model_and_effort_keep_their_reason() {
        let models = vec![json!({
            "id": "gpt-6-luna[low]", "model": "gpt-6-luna",
            "supportedReasoningEfforts": [{"reasoningEffort": "low"}]
        })];
        assert_eq!(
            resolve_model_choice(&models, "gpt-not-offered", None, None),
            Err("Codex does not offer model gpt-not-offered".into())
        );
        assert_eq!(
            resolve_model_choice(&models, "gpt-6-luna[high]", None, None),
            Err("Codex model gpt-6-luna does not offer reasoning effort high".into())
        );
    }

    /// A running command may outlive its turn, so its update says so until it finishes.
    #[test]
    fn running_commands_outlive_their_turn_until_they_finish() {
        let running = json!({"type": "commandExecution", "id": "c1", "command": "sleep 30", "status": "inProgress"});
        let u = tool_call(&running, true).expect("a tool call");
        assert_eq!(u["outlivesTurn"], true);
        let done = json!({"type": "commandExecution", "id": "c1", "command": "sleep 30", "status": "completed"});
        let u = tool_call(&done, false).expect("a tool call");
        assert!(u.get("outlivesTurn").is_none());
    }

    #[test]
    fn command_items_become_execute_tool_calls() {
        let item = json!({"type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/w",
            "status": "inProgress", "aggregatedOutput": null, "exitCode": null});
        let u = tool_call(&item, true).unwrap_or_default();
        assert_eq!(u["sessionUpdate"], "tool_call");
        assert_eq!(u["toolCallId"], "c1");
        assert_eq!(u["kind"], "execute");
        assert_eq!(u["status"], "in_progress");
        assert_eq!(u["rawInput"]["command"], "ls");
        let done = json!({"type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/w",
            "status": "completed", "aggregatedOutput": "a\nb", "exitCode": 0});
        let u = tool_call(&done, false).unwrap_or_default();
        assert_eq!(u["sessionUpdate"], "tool_call_update");
        assert_eq!(u["status"], "completed");
        assert_eq!(u["rawOutput"]["exitCode"], 0);
        assert_eq!(u["content"][0]["content"]["text"], "a\nb");
        let declined =
            json!({"type": "commandExecution", "id": "c2", "command": "rm", "status": "declined"});
        assert_eq!(
            tool_call(&declined, false).unwrap_or_default()["status"],
            "failed"
        );
    }

    #[test]
    fn file_changes_and_messages() {
        let item = json!({"type": "fileChange", "id": "f1", "status": "completed",
            "changes": [{"path": "/w/a.rs", "kind": {"type": "update", "move_path": null}, "diff": "@@ -1 +1 @@\n-a\n+b"}]});
        let u = tool_call(&item, true).unwrap_or_default();
        assert_eq!(u["title"], "Edit /w/a.rs");
        assert_eq!(u["kind"], "edit");
        assert_eq!(u["locations"][0]["path"], "/w/a.rs");
        assert!(
            tool_call(
                &json!({"type": "agentMessage", "id": "m", "text": "x"}),
                true
            )
            .is_none()
        );
        let r = replay(
            &json!({"type": "userMessage", "id": "u", "content": [{"type": "text", "text": "hi"}]}),
            false,
        );
        assert_eq!(r, vec![text_chunk("user_message_chunk", "hi")]);
        let r = replay(
            &json!({"type": "reasoning", "id": "r", "summary": ["a", "b"], "content": []}),
            false,
        );
        assert_eq!(r, vec![text_chunk("agent_thought_chunk", "a\n\nb")]);
    }

    #[test]
    fn approvals_map_both_ways() {
        let p = json!({"threadId": "t", "turnId": "u", "itemId": "c1", "command": "rm -rf x", "cwd": "/w"});
        let req = approval_request("t", "item/commandExecution/requestApproval", &p);
        assert_eq!(req["toolCall"]["toolCallId"], "c1");
        assert_eq!(req["toolCall"]["title"], "rm -rf x");
        assert_eq!(req["options"].as_array().map(Vec::len), Some(3));
        let sel = json!({"outcome": {"outcome": "selected", "optionId": "acceptForSession"}});
        assert_eq!(
            approval_reply("item/commandExecution/requestApproval", &p, picked(&sel)),
            json!({"decision": "acceptForSession"})
        );
        let cancelled = json!({"outcome": {"outcome": "cancelled"}});
        assert_eq!(
            approval_reply("item/fileChange/requestApproval", &p, picked(&cancelled)),
            json!({"decision": "cancel"})
        );
        let perms = json!({"itemId": "p", "permissions": {"network": {"enabled": true}}});
        assert_eq!(
            approval_reply("item/permissions/requestApproval", &perms, Some("accept")),
            json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"})
        );
    }

    #[test]
    fn questions_round_trip_through_a_form() {
        let p = json!({"itemId": "i", "questions": [
            {"id": "color", "header": "Color", "question": "Which color?", "isOther": true,
             "options": [{"label": "red", "description": "warm"}, {"label": "blue", "description": "cool"}]},
            {"id": "name", "header": "Name", "question": "Your name?"},
        ]});
        let form = user_input_form("t", &p);
        let qs = paseo_provider::elicitation::parse(&form, None).unwrap_or_default();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].question, "Which color?");
        assert_eq!(qs[0].options.len(), 2);
        assert_eq!(qs[0].custom_field.as_deref(), Some("q00_note"));
        assert_eq!(qs[1].field, "q01");
        let reply = json!({"action": "accept", "content": {"q00": "blue", "q00_note": "navy", "q01": "Mo"}});
        assert_eq!(
            user_input_answers(&p, &reply),
            json!({"answers": {"color": {"answers": ["blue", "navy"]}, "name": {"answers": ["Mo"]}}})
        );
        assert_eq!(
            user_input_answers(&p, &json!({"action": "cancel"})),
            json!({"answers": {}})
        );
    }

    #[test]
    fn catalog_as_config_options() {
        let models = vec![
            json!({"id": "gpt-a", "displayName": "A", "description": "a", "defaultReasoningEffort": "medium",
                   "supportedReasoningEfforts": [{"reasoningEffort": "low", "description": ""}, {"reasoningEffort": "medium", "description": ""}]}),
            json!({"id": "gpt-b", "displayName": "B", "description": "b", "defaultReasoningEffort": "high",
                   "supportedReasoningEfforts": [{"reasoningEffort": "high", "description": ""}]}),
        ];
        let o = config_options(&models, true, "auto", Some("gpt-a"), Some("low"));
        assert_eq!(o[0]["currentValue"], "auto");
        assert!(
            o[1]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["value"] == "gpt-b")
        );
        assert_eq!(o[2]["category"], "thought_level");
        assert_eq!(o[2]["currentValue"], "low");
        assert_eq!(default_effort(&models, "gpt-b").as_deref(), Some("high"));
        assert!(!effort_valid(&models, "gpt-b", "low"));
        assert!(effort_valid(&models, "other", "low"));
    }

    #[test]
    fn mcp_servers_become_codex_config() {
        let s = json!([
            {"type": "http", "name": "paseo", "url": "http://x/mcp", "headers": [{"name": "Authorization", "value": "Bearer t"}]},
            {"name": "fs", "command": "fs-mcp", "args": ["-v"], "env": [{"name": "A", "value": "1"}]},
        ]);
        assert_eq!(
            mcp_config(&s),
            json!({
                "paseo": {"url": "http://x/mcp", "http_headers": {"Authorization": "Bearer t"}},
                "fs": {"command": "fs-mcp", "args": ["-v"], "env": {"A": "1"}},
            })
        );
    }

    /// Feeds ACP updates through the daemon's timeline and returns each tool call's
    /// `(tool_call_id, name, status, detail, error)` as the app reads them.
    fn tool_rows(updates: &[Value]) -> Vec<(String, String, String, Value, Option<String>)> {
        let mut tl = crate::timeline::Timeline::new("agt", 0);
        let now = std::time::Instant::now();
        let mut rows: Vec<paseo_protocol::types::TimelineItem> = vec![];
        for e in updates.iter().flat_map(|u| tl.apply(u, now)) {
            match rows.iter_mut().find(|i| i.id == e.item.id) {
                Some(i) => *i = e.item,
                None => rows.push(e.item),
            }
        }
        rows.iter()
            .filter(|i| i.kind == paseo_protocol::types::TimelineKind::ToolCall)
            .map(|i| {
                let d = &i.data;
                let name = d["tool_name"]
                    .as_str()
                    .or(d["title"].as_str())
                    .unwrap_or_default();
                (
                    d["tool_call_id"].as_str().unwrap_or_default().to_string(),
                    name.to_string(),
                    d["status"].as_str().unwrap_or_default().to_string(),
                    d["detail"].clone(),
                    d["error"].as_str().map(String::from),
                )
            })
            .collect()
    }

    fn sleep_detail(label: &str, text: &str) -> Value {
        json!({"type": "plain_text", "label": label, "icon": "wrench", "text": text})
    }

    /// TS: "emits a Codex sleep item as a running tool call and settles it on completion".
    #[test]
    fn a_sleep_item_runs_then_settles() {
        let item = json!({"type": "sleep", "id": "sleep-live", "durationMs": 300_000});
        let started = tool_call(&item, true).expect("sleep is a tool call");
        assert_eq!(started["status"], "in_progress");
        let rows = tool_rows(std::slice::from_ref(&started));
        assert_eq!(
            rows,
            vec![(
                "sleep-live".into(),
                "sleep".into(),
                "in_progress".into(),
                sleep_detail("5m", "Sleeping for 5m"),
                None
            )]
        );
        let done = tool_call(&item, false).expect("sleep is a tool call");
        assert_eq!(done["sessionUpdate"], "tool_call_update");
        assert_eq!(
            tool_rows(&[started, done]),
            vec![(
                "sleep-live".into(),
                "sleep".into(),
                "completed".into(),
                sleep_detail("5m", "Slept for 5m"),
                None
            )]
        );
    }

    /// TS: "replays Codex sleep items from history, leaving an unfinished sleep running".
    #[test]
    fn replayed_sleeps_stay_running_only_while_their_turn_is_on_them() {
        let thread = json!({"turns": [
            {"id": "turn-done", "completedAt": 1_780_000_000,
             "items": [{"type": "sleep", "id": "sleep-done", "durationMs": 90_000}]},
            {"id": "turn-active", "completedAt": null, "items": [
                {"type": "sleep", "id": "sleep-woke", "durationMs": 60_000},
                {"type": "agentMessage", "id": "after-sleep", "text": "Back."},
                {"type": "sleep", "id": "sleep-active", "durationMs": 3_600_000},
            ]},
        ]});
        let updates: Vec<Value> = history(&thread)
            .flat_map(|(item, in_flight)| replay(item, in_flight))
            .collect();
        let rows: Vec<_> = tool_rows(&updates)
            .into_iter()
            .map(|(id, _, status, detail, _)| (id, status, detail))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "sleep-done".into(),
                    "completed".into(),
                    sleep_detail("1m 30s", "Slept for 1m 30s")
                ),
                (
                    "sleep-woke".into(),
                    "completed".into(),
                    sleep_detail("1m", "Slept for 1m")
                ),
                (
                    "sleep-active".into(),
                    "in_progress".into(),
                    sleep_detail("1h", "Sleeping for 1h")
                ),
            ]
        );
    }

    /// TS: "describes a Codex sleep item %j as %j".
    #[test]
    fn sleep_durations_read_as_ts_formats_them() {
        for (fields, label, text) in [
            (json!({"durationMs": 30_000}), "30s", "Slept for 30s"),
            (json!({"durationMs": 900}), "<1s", "Slept for <1s"),
            (
                json!({"durationMs": 3_599_000}),
                "59m 59s",
                "Slept for 59m 59s",
            ),
            (
                json!({"durationMs": 9_000_000}),
                "2h 30m",
                "Slept for 2h 30m",
            ),
            (json!({"durationMs": 7_200_000}), "2h", "Slept for 2h"),
            (json!({"durationMs": 0}), "Sleep", "Slept"),
            (json!({}), "Sleep", "Slept"),
        ] {
            let mut item = json!({"type": "sleep", "id": "sleep-1"});
            item.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let rows = tool_rows(&replay(&item, false));
            assert_eq!(
                rows,
                vec![(
                    "sleep-1".into(),
                    "sleep".into(),
                    "completed".into(),
                    sleep_detail(label, text),
                    None
                )],
                "{item}"
            );
        }
    }

    /// TS tool-call-mapper: "reports command exit code %i without changing failed status".
    #[test]
    fn a_failed_command_reports_its_exit_code() {
        for code in [1, 127] {
            let item = json!({"type": "commandExecution", "id": "failed-search", "status": "failed",
                "command": "rg missing existing.txt", "aggregatedOutput": "diagnostic output",
                "exitCode": code});
            let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
            let (id, _, status, detail, error) = &rows[0];
            assert_eq!((id.as_str(), status.as_str()), ("failed-search", "failed"));
            assert_eq!(
                error.as_deref(),
                Some(format!("Command exited with code {code}").as_str())
            );
            assert_eq!(detail["type"], "shell");
            assert_eq!(detail["command"], "rg missing existing.txt");
            assert_eq!(detail["output"], "diagnostic output");
            assert_eq!(detail["exit_code"], code);
        }
    }

    /// TS: "keeps generic failure for an invocation failure" and "preserves an explicit
    /// command error even with an exit code".
    #[test]
    fn a_command_that_could_not_start_keeps_the_generic_failure() {
        for code in [json!(-1), Value::Null] {
            let item = json!({"type": "commandExecution", "id": "invocation-failure",
                "status": "failed", "command": "pwd", "exitCode": code});
            let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
            assert_eq!(rows[0].4.as_deref(), Some("Tool call failed"), "{code}");
        }
        let item = json!({"type": "commandExecution", "id": "invocation-failure", "status": "failed",
            "command": "pwd", "exitCode": 1, "error": {"message": "Invocation denied", "code": "DENIED"}});
        let rows = tool_rows(&[tool_call(&item, false).unwrap()]);
        assert_eq!(rows[0].4.as_deref(), Some("Invocation denied"));
        // A command that exits 0 is not failed and carries no message.
        let ok = json!({"type": "commandExecution", "id": "ok", "status": "completed",
            "command": "true", "exitCode": 0});
        assert_eq!(
            tool_call(&ok, false).unwrap()["rawOutput"],
            json!({"exitCode": 0})
        );
    }

    /// TS: "replays failed command exit codes and invocation errors from Codex history".
    #[test]
    fn replayed_failed_commands_keep_their_exit_codes() {
        let thread = json!({"turns": [{"completedAt": 1, "items": [
            {"type": "commandExecution", "id": "history-exit", "status": "failed",
             "command": "rg missing existing.txt", "exitCode": 1},
            {"type": "commandExecution", "id": "history-invocation", "status": "failed",
             "command": "pwd", "exitCode": -1},
        ]}]});
        let updates: Vec<Value> = history(&thread)
            .flat_map(|(item, in_flight)| replay(item, in_flight))
            .collect();
        let rows: Vec<_> = tool_rows(&updates)
            .into_iter()
            .map(|(id, _, status, detail, error)| (id, status, detail["exit_code"].clone(), error))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "history-exit".into(),
                    "failed".into(),
                    json!(1),
                    Some("Command exited with code 1".into())
                ),
                (
                    "history-invocation".into(),
                    "failed".into(),
                    json!(-1),
                    Some("Tool call failed".into())
                ),
            ]
        );
    }

    /// The timeline's search detail of a finished Codex item.
    fn codex_detail(item: Value) -> Value {
        let mut tl = crate::timeline::Timeline::new("a", 0);
        let mut last = Value::Null;
        for started in [true, false] {
            let u = tool_call(&item, started).expect("tool call");
            if let Some(e) = tl.apply(&u, std::time::Instant::now()).pop() {
                last = e.item.data;
            }
        }
        last["detail"].clone()
    }

    /// TS codex/tool-call-mapper.test.ts: "maps Codex web search results to webResults".
    #[test]
    fn web_search_results_are_web_results() {
        let opened = codex_detail(json!({
            "type": "webSearch", "id": "codex-open-page", "status": "completed",
            "query": "https://chatgpt.com/s/t_example",
            "action": {"type": "openPage", "url": "https://chatgpt.com/s/t_example"},
            "results": [{"type": "text_result", "domain": "chatgpt.com", "ref_id": "turn0view0",
                "snippet": "Total lines: 40", "title": "ChatGPT - Example plan",
                "url": "https://chatgpt.com/s/t_example"}],
        }));
        assert_eq!(
            opened,
            json!({"type": "search", "query": "https://chatgpt.com/s/t_example",
                "tool_name": "web_search", "web_results": [
                    {"title": "ChatGPT - Example plan", "url": "https://chatgpt.com/s/t_example"}]})
        );

        let searched = codex_detail(json!({
            "type": "webSearch", "id": "codex-search-results", "status": "completed",
            "query": "react native onLayout",
            "action": {"type": "search", "query": "react native onLayout", "queries": null},
            "results": [
                {"type": "text_result", "title": "View", "url": "https://reactnative.dev/docs/view"},
                {"type": "text_result", "title": "View (again)",
                    "url": "https://reactnative.dev/docs/view"},
                {"type": "text_result", "title": null,
                    "url": "https://github.com/facebook/react-native"},
                {"type": "text_result", "title": "Local", "url": "file:///etc/hosts"},
                {"type": "image_result", "thumbnail_url": "https://example.com/a.png"},
                "plain text summary",
            ],
        }));
        assert_eq!(
            searched,
            json!({"type": "search", "query": "react native onLayout",
                "tool_name": "web_search", "web_results": [
                    {"title": "View", "url": "https://reactnative.dev/docs/view"},
                    {"title": "https://github.com/facebook/react-native",
                     "url": "https://github.com/facebook/react-native"}]})
        );

        let no_results = codex_detail(json!({
            "type": "webSearch", "id": "codex-search-empty", "status": "completed",
            "query": "nothing here", "action": {"type": "search", "query": "nothing here"},
            "results": [],
        }));
        assert_eq!(
            no_results,
            json!({"type": "search", "query": "nothing here", "tool_name": "web_search"})
        );
    }

    /// TS: "maps results for a page opened by reference ID without a display query".
    #[test]
    fn web_search_results_without_a_display_query() {
        let d = codex_detail(json!({
            "type": "webSearch", "id": "codex-open-by-reference", "status": "completed",
            "query": "", "action": {"type": "other"},
            "results": [{"type": "text_result", "ref_id": "turn0view0",
                "title": "Example page", "url": "https://example.com/page"}],
        }));
        assert_eq!(
            d,
            json!({"type": "search", "query": "", "tool_name": "web_search",
                "web_results": [{"title": "Example page", "url": "https://example.com/page"}]})
        );
    }

    fn computer_use(persist: Value) -> Value {
        json!({"threadId": "thread-1", "turnId": "turn-1", "serverName": "computer-use",
            "mode": "form", "message": "Allow Computer Use to use Safari?",
            "requestedSchema": {"type": "object", "properties": {}},
            "_meta": {"connector_id": "computer-use", "persist": persist}})
    }

    fn selected(id: &str) -> Value {
        json!({"outcome": {"outcome": "selected", "optionId": id}})
    }

    /// TS codex-app-server-agent.test.ts: "offers the persistence choices from a Codex MCP
    /// elicitation and returns the selected one".
    #[test]
    fn mcp_elicitation_offers_persistence_choices() {
        let params = computer_use(json!(["session", "always", "forever"]));
        let req = mcp_elicitation_request("s1", "e1", &params).expect("a permission request");
        assert_eq!(
            req["options"],
            json!([
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                {"optionId": "mcp_persist_session", "name": "Allow for this session",
                    "kind": "allow_always"},
                {"optionId": "mcp_persist_always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
            ])
        );
        assert_eq!(req["sessionId"], "s1");
        assert_eq!(req["toolCall"]["title"], "MCP approval: computer-use");
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("mcp_persist_always"))),
            json!({"action": "accept", "content": {}, "_meta": {"persist": "always"}})
        );
    }

    /// TS: "offers a single persistence choice from a Codex MCP elicitation".
    #[test]
    fn mcp_elicitation_offers_a_single_persistence_choice() {
        let params = computer_use(json!("session"));
        let req = mcp_elicitation_request("s1", "e1", &params).expect("a permission request");
        assert_eq!(
            req["options"],
            json!([
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                {"optionId": "mcp_persist_session", "name": "Allow for this session",
                    "kind": "allow_always"},
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
            ])
        );
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("mcp_persist_session"))),
            json!({"action": "accept", "content": {}, "_meta": {"persist": "session"}})
        );
        // A choice Codex did not offer persists nothing.
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("mcp_persist_always"))),
            json!({"action": "accept", "content": {}, "_meta": null})
        );
    }

    /// TS: "replies without persistence when the user allows a Codex MCP elicitation once".
    #[test]
    fn mcp_elicitation_allowed_once_persists_nothing() {
        let params = computer_use(json!(["session", "always"]));
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("allow_once"))),
            json!({"action": "accept", "content": {}, "_meta": null})
        );
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("deny"))),
            json!({"action": "decline", "content": null, "_meta": null})
        );
        assert_eq!(
            mcp_elicitation_reply(&params, None),
            json!({"action": "cancel", "content": null, "_meta": null})
        );
    }

    /// TS `mapMcpToolCallItem`: Codex names the server, so the call carries `mcp` as is.
    #[test]
    fn mcp_tool_call_names_its_server_and_tool() {
        let item = json!({"type": "mcpToolCall", "id": "m1", "status": "inProgress",
            "server": "test_mcp", "tool": "echo_ping", "arguments": {"text": "hi"}});
        let u = tool_call(&item, true).expect("a tool call");
        assert_eq!(u["mcp"], json!({"server": "test_mcp", "tool": "echo_ping"}));
        let unnamed = json!({"type": "mcpToolCall", "id": "m2", "status": "inProgress",
            "server": " ", "tool": "echo_ping"});
        assert!(
            tool_call(&unnamed, true)
                .expect("a tool call")
                .get("mcp")
                .is_none()
        );
    }

    /// TS `handleMcpElicitationRequest`: an approval without persistence choices is a plain
    /// allow or deny; URL elicitations and forms with required fields are declined.
    #[test]
    fn mcp_elicitation_without_choices_and_declined_shapes() {
        let mut params = computer_use(Value::Null);
        params["_meta"] = json!({"codex_approval_kind": "mcp_tool_call", "tool_name": "open_app"});
        let req = mcp_elicitation_request("s1", "e1", &params).expect("a permission request");
        assert_eq!(
            req["options"],
            json!([
                {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
            ])
        );
        assert_eq!(req["toolCall"]["tool_name"], "computer-use.open_app");
        assert_eq!(
            req["toolCall"]["mcp"],
            json!({"server": "computer-use", "tool": "open_app"})
        );
        assert_eq!(
            mcp_elicitation_reply(&params, picked(&selected("allow_once"))),
            json!({"action": "accept", "content": {}, "_meta": null})
        );
        let declined = json!({"action": "decline", "content": null, "_meta": null});
        let mut url = computer_use(Value::Null);
        url["mode"] = json!("url");
        assert_eq!(
            mcp_elicitation_request("s1", "e1", &url),
            Err(declined.clone())
        );
        let mut required = computer_use(Value::Null);
        required["requestedSchema"] = json!({"type": "object",
            "properties": {"name": {"type": "string"}}, "required": ["name"]});
        assert_eq!(
            mcp_elicitation_request("s1", "e1", &required),
            Err(declined)
        );
        let mut openai = computer_use(Value::Null);
        openai["mode"] = json!("openai/form");
        assert!(mcp_elicitation_request("s1", "e1", &openai).is_ok());
    }
}
