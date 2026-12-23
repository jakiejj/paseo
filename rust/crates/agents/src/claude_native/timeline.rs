//! The main conversation's session updates (`ClaudeAgentSession` and `ClaudeWorkerEvents` in
//! `providers/claude/agent.ts` and `rs-worker-events.ts`): text, thinking, tool calls with
//! their details and plans, as the worker sent them over ACP. Usage is in `metrics.rs`. Pure.

mod assembler;
mod images;
mod limit;
mod noise;
mod replay;
mod task_state;
mod tools;

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

use super::notification;
use super::partial_json::parse_partial_json_object;
use super::tool_detail::Detail;
use super::tool_detail::utils::js_trim;
use super::tool_mapper::{self as mapper, ToolCall};
use assembler::{Assembler, Item as AssembledItem};
use noise::is_transcript_noise_text;
use task_state::TaskState;
use tools::{Cache, handle_tool_input_delta, handle_tool_result, handle_tool_use_start, truthy};

type Owned<'a> = &'a dyn Fn(Option<&str>, Option<&str>) -> bool;

/// A timeline item the worker forwards (`AgentTimelineItem` for the types it sends).
#[derive(Debug, Clone)]
enum Item {
    /// The todo list (`todo`), shown as the plan.
    Todo(Value),
    UserMessage(String),
    Assistant(String),
    Reasoning(String),
    Tool(Box<ToolCall>),
}

/// The session updates for the main conversation's messages.
#[derive(Default)]
pub(super) struct Timeline {
    cache: Cache,
    assembler: Assembler,
    /// Claude's todo list, from its task tools and `TodoWrite` snapshots (`ClaudeTaskState`).
    tasks: TaskState,
    /// Subagent handbacks whose acknowledgement has not come yet (`subagentHandbackIds`).
    handbacks: Vec<String>,
    /// The Paseo home images are written under (see `images::paseo_home`).
    paseo_home: Option<std::path::PathBuf>,
    /// Calls the turn cancelled: a late denial for one of them is dropped (`canceledCalls`).
    canceled_calls: HashSet<String>,
    /// Calls shown as running (`openCalls`): the next update for them is `tool_call_update`.
    open_calls: HashSet<String>,
    /// User messages already shown, by uuid (`emittedUserMessageIds`).
    emitted_user_ids: HashSet<String>,
}

impl Timeline {
    /// Sets the Paseo home from the environment the CLI is launched with.
    pub(super) fn set_home_from_env(&mut self, env: &BTreeMap<String, String>) {
        self.paseo_home = images::paseo_home(env);
    }

    /// The tool calls and user text of one CLI message of the main conversation
    /// (`translateMessageToEvents`). Its assistant text is in [`Timeline::text`]. `owned` tells
    /// whether a finished task, by its id and call, is or belongs to a child.
    pub(super) fn updates(&mut self, msg: &Value, owned: Owned) -> Vec<Value> {
        // The replay of a prompt Paseo sent is already on the timeline. A Claude Code plugin's
        // prompt is not, and its replay is the only copy (`routeSdkMessageFromPump`).
        if msg["type"] == "user" && msg["isReplay"] == true && msg["origin"]["kind"] != "plugin" {
            return vec![];
        }
        // The task state sees every message, ahead of the message's own items (`appendTaskStateEvent`).
        let mut items: Vec<Item> = self
            .tasks
            .observe(msg)
            .map(Item::Todo)
            .into_iter()
            .collect();
        items.extend(match msg["type"].as_str().unwrap_or_default() {
            "stream_event" => self.stream_event(msg),
            "assistant" => self.assistant_content(msg),
            "user" => self.user(msg, owned),
            "system" if msg["subtype"] == "task_notification" => self.task_ended(msg, owned),
            _ => vec![],
        });
        self.frames(items)
    }

    /// The assistant text and thinking one message adds to the turn `run`
    /// (`timelineAssembler.consume`).
    pub(super) fn text(&mut self, msg: &Value, run: Option<&str>) -> Vec<Value> {
        let items = self.assembler.consume(msg, run, message_id(msg).as_deref());
        self.frames(items.into_iter().map(assembled_item).collect())
    }

    /// The text still open when the turn `run` ends (`timelineAssembler.finishRun`).
    pub(super) fn finish_run(&mut self, run: &str) -> Vec<Value> {
        let items = self.assembler.finish_run(run);
        self.frames(items.into_iter().map(assembled_item).collect())
    }

    /// Port of `flushPendingToolCalls`: a stopped turn's started calls end canceled.
    pub(super) fn flush_turn(&mut self) -> Vec<Value> {
        let canceled = tools::flush_pending(&mut self.cache, &[]);
        self.frames(
            canceled
                .into_iter()
                .map(|c| Item::Tool(Box::new(c)))
                .collect(),
        )
    }

    /// A settled row another module made: its call is no longer open.
    pub(super) fn settle(&mut self, row: &Value) {
        if let Some(id) = row["toolCallId"].as_str() {
            self.open_calls.remove(id);
        }
    }

    /// The card of a call that launched a subagent, named by the child.
    pub(super) fn child_card(&mut self, card: super::children::Card) -> Value {
        let open = self.open_calls.contains(&card.id);
        if card.running() {
            self.open_calls.insert(card.id.clone());
        } else {
            self.open_calls.remove(&card.id);
        }
        card.update(open)
    }

    /// Called when a turn starts (`turn_started`): late denials of the last turn no longer apply.
    pub(super) fn begin_turn(&mut self) {
        self.canceled_calls.clear();
    }

    /// Called when a turn ends (`finishTurn`): nothing is still running.
    pub(super) fn end_turn(&mut self) {
        self.open_calls.clear();
    }

    fn frames(&mut self, items: Vec<Item>) -> Vec<Value> {
        items.into_iter().filter_map(|i| self.frame(i)).collect()
    }

    /// `ClaudeWorkerEvents.timeline`: one item as the session update the worker sends.
    fn frame(&mut self, item: Item) -> Option<Value> {
        match item {
            Item::Todo(todo) => {
                let entries: Vec<Value> = todo["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|task| {
                        json!({
                            "content": task["text"],
                            "priority": "medium",
                            "status": task["status"],
                        })
                    })
                    .collect();
                Some(json!({"sessionUpdate": "plan", "entries": entries}))
            }
            Item::UserMessage(text) => Some(json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text},
            })),
            Item::Assistant(text) => Some(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            })),
            Item::Reasoning(text) => Some(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": text},
            })),
            Item::Tool(call) => self.tool_frame(*call),
        }
    }

    fn tool_frame(&mut self, call: ToolCall) -> Option<Value> {
        // After a cancelled approval, the SDK can still deliver its denial. The turn is closed,
        // and a second row for the same call would be wrong.
        if self.canceled_calls.remove(&call.call_id) && call.status == mapper::Status::Failed {
            return None;
        }
        if call.status == mapper::Status::Canceled {
            self.canceled_calls.insert(call.call_id.clone());
        }
        let running = call.status == mapper::Status::Running;
        let failed = matches!(
            call.status,
            mapper::Status::Failed | mapper::Status::Canceled
        );
        let status = match call.status {
            mapper::Status::Running => "in_progress",
            mapper::Status::Completed => "completed",
            mapper::Status::Failed | mapper::Status::Canceled => "failed",
        };
        let update_kind = if self.open_calls.contains(&call.call_id) {
            "tool_call_update"
        } else {
            "tool_call"
        };
        let mut update = json!({
            "sessionUpdate": update_kind,
            "toolCallId": call.call_id,
            "title": call.name,
            "_meta": {"claudeCode": {"toolName": call.name}},
            "status": status,
        });
        let fields = detail_fields(&call.detail);
        if let Value::Object(map) = &mut update {
            for (key, value) in fields {
                map.insert(key, value);
            }
            if failed {
                let raw = if call.error.is_null() {
                    json!("Canceled")
                } else {
                    call.error.clone()
                };
                map.insert("rawOutput".into(), raw);
            }
        }
        if running {
            self.open_calls.insert(call.call_id.clone());
        } else {
            self.open_calls.remove(&call.call_id);
        }
        Some(update)
    }

    fn stream_event(&mut self, msg: &Value) -> Vec<Item> {
        let event = &msg["event"];
        match event["type"].as_str().unwrap_or_default() {
            "content_block_start" => {
                self.update_partial_state(event);
                self.block_items(std::slice::from_ref(&event["content_block"]))
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                if delta["type"] == "input_json_delta" {
                    let partial = delta["partial_json"].as_str().map(String::from);
                    return self.tool_input_delta(event["index"].as_u64(), partial);
                }
                vec![]
            }
            "content_block_stop" => {
                self.update_partial_state(event);
                vec![]
            }
            _ => vec![],
        }
    }

    /// Port of `updatePartialEventToolState` for the events that map a tool's start and end.
    fn update_partial_state(&mut self, event: &Value) {
        let index = event["index"].as_u64();
        match event["type"].as_str().unwrap_or_default() {
            "content_block_start" => {
                let block = &event["content_block"];
                if block["type"] == "tool_use"
                    && let (Some(index), Some(id)) = (index, block["id"].as_str())
                {
                    set_index(&mut self.cache.index_to_id, index, id);
                    self.cache.input_buffers.retain(|(k, _)| k != id);
                }
            }
            "content_block_stop" => {
                if let Some(index) = index
                    && let Some(id) = self
                        .cache
                        .index_to_id
                        .iter()
                        .find(|(i, _)| *i == index)
                        .map(|(_, id)| id.clone())
                {
                    self.cache.index_to_id.retain(|(i, _)| *i != index);
                    self.cache.input_buffers.retain(|(k, _)| *k != id);
                }
            }
            _ => {}
        }
    }

    /// Port of `handleToolInputDelta`: the partial JSON so far, as the tool's running call.
    fn tool_input_delta(&mut self, index: Option<u64>, partial: Option<String>) -> Vec<Item> {
        let (Some(index), Some(partial)) = (index, partial) else {
            return vec![];
        };
        let Some(id) = self
            .cache
            .index_to_id
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, id)| id.clone())
        else {
            return vec![];
        };
        let buffer = match self.cache.input_buffers.iter_mut().find(|(k, _)| *k == id) {
            Some((_, b)) => {
                b.push_str(&partial);
                b.clone()
            }
            None => {
                self.cache.input_buffers.push((id.clone(), partial.clone()));
                partial
            }
        };
        let Some(parsed) = parse_partial_json_object(&buffer) else {
            return vec![];
        };
        let (value, complete) = (parsed["value"].clone(), parsed["complete"] == true);
        handle_tool_input_delta(&mut self.cache, &id, &value, complete, &[])
            .map(|call| vec![Item::Tool(Box::new(call))])
            .unwrap_or_default()
    }

    /// Port of `mapBlocksToTimeline` for the blocks the stream and assistant messages carry:
    /// text and thinking are shown by the assembler, so only tool calls and results remain.
    /// A tool result: the settled call, then each image it carried as a markdown image
    /// (`handleToolResult`). Live messages and the history replay both use it.
    fn tool_result(&mut self, block: &Value, result: &Value) -> Vec<Item> {
        let (call, images) = handle_tool_result(&mut self.cache, block, result, &[]);
        let mut items: Vec<Item> = call.into_iter().map(|c| Item::Tool(Box::new(c))).collect();
        let home = self.paseo_home.clone();
        for image in &images {
            let written = home.as_deref().and_then(|home| {
                images::materialize(home, &image.data, image.mime_type.as_deref())
            });
            let text = match written {
                Some(path) => images::markdown(&path),
                None => images::omitted().to_string(),
            };
            items.push(Item::Assistant(text));
        }
        items
    }

    /// Port of `mapSubagentHandbackBlock`: a subagent's handback call is its final message, so
    /// its report is shown as the reply, and the call and its acknowledgement are hidden.
    /// Returns whether the block was one.
    pub(super) fn handback(&mut self, block: &Value, items: &mut Vec<Item>) -> bool {
        if let Some(id) = block["tool_use_id"].as_str()
            && let Some(at) = self.handbacks.iter().position(|h| h == id)
        {
            self.handbacks.remove(at);
            return true;
        }
        let Some(call_id) = handback_call(block) else {
            return false;
        };
        self.handbacks.push(call_id);
        if let Some(report) = block["input"]["message"]
            .as_str()
            .filter(|m| !js_trim(m).is_empty())
        {
            items.push(Item::Assistant(report.to_string()));
        }
        true
    }

    fn block_items(&mut self, blocks: &[Value]) -> Vec<Item> {
        let mut items = vec![];
        for block in blocks {
            if self.handback(block, &mut items) {
                continue;
            }
            match block["type"].as_str().unwrap_or_default() {
                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                    if let Some(call) = handle_tool_use_start(&mut self.cache, block, &[]) {
                        items.push(Item::Tool(Box::new(call)));
                    }
                }
                kind if is_tool_result_kind(kind) => {
                    items.extend(self.tool_result(block, &Value::Null));
                }
                _ => {}
            }
        }
        items
    }

    fn assistant_content(&mut self, msg: &Value) -> Vec<Item> {
        let blocks: Vec<Value> = msg["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        self.block_items(&blocks)
    }

    /// Port of `appendUserMessageEvents`: a user message's text, and its tool results.
    /// Port of `appendTaskNotificationEvents`. A child's own notifications are in its panel.
    fn task_ended(&self, msg: &Value, owned: Owned) -> Vec<Item> {
        let (task, tool) = (msg["task_id"].as_str(), msg["tool_use_id"].as_str());
        // For a Claude Code that announces no tasks, the call says that a child ended.
        let launched_child = tool
            .and_then(|id| self.cache.get(id))
            .is_some_and(|call| matches!(call.name.as_str(), "Task" | "Agent" | "Workflow"));
        if launched_child || owned(task, tool) {
            return vec![];
        }
        notification::from_system_record(msg)
            .map(|e| replay::notice(&e))
            .into_iter()
            .collect()
    }

    fn user(&mut self, msg: &Value, owned: Owned) -> Vec<Item> {
        if is_synthetic_user_entry(msg) || msg["isCompactSummary"] == true {
            return vec![];
        }
        let message_id = non_empty(&msg["uuid"]);
        if let Some(id) = &message_id {
            if self.emitted_user_ids.contains(id) {
                return vec![];
            }
            self.emitted_user_ids.insert(id.clone());
        }
        let content = &msg["message"]["content"];
        if let Some(e) = notification::from_user_content(content, message_id.as_deref(), None) {
            // Port of `appendUserTaskNotificationEvent`.
            let task = e.task_ids.first().map(String::as_str);
            return if task.is_some() && owned(task, e.tool_use_id.as_deref()) {
                vec![]
            } else {
                vec![replay::notice(&e)]
            };
        }
        if let Some(text) = content.as_str().filter(|t| !t.is_empty()) {
            return if is_transcript_noise_text(text) {
                vec![]
            } else {
                vec![Item::UserMessage(text.to_string())]
            };
        }
        let Some(blocks) = content.as_array() else {
            return vec![];
        };
        // Text blocks are one user message, trimmed and joined, shown before the results.
        let mut text_parts: Vec<String> = vec![];
        let mut items = vec![];
        let structured = structured_result_index(blocks, &msg["tool_use_result"]);
        for (index, block) in blocks.iter().enumerate() {
            if self.handback(block, &mut items) {
                continue;
            }
            match block["type"].as_str().unwrap_or_default() {
                "text" => {
                    let text = block["text"].as_str().unwrap_or_default();
                    if !text.is_empty() && !is_transcript_noise_text(text) {
                        let trimmed = js_trim(text);
                        if !trimmed.is_empty() {
                            text_parts.push(trimmed.to_string());
                        }
                    }
                }
                kind if is_tool_result_kind(kind) => {
                    let result = if structured == Some(index) {
                        &msg["tool_use_result"]
                    } else {
                        &Value::Null
                    };
                    items.extend(self.tool_result(block, result));
                }
                _ => {}
            }
        }
        if !text_parts.is_empty() {
            items.insert(0, Item::UserMessage(text_parts.join("\n\n")));
        }
        items
    }
}

/// The message id of `readEventIdentifiers` (agent.ts), for messages the assembler streams.
fn message_id(msg: &Value) -> Option<String> {
    let (event, inner) = (&msg["event"], &msg["message"]);
    let uuid = match msg["type"].as_str() {
        Some("assistant") => &msg["uuid"],
        _ => &Value::Null,
    };
    [
        &msg["message_id"],
        &event["message_id"],
        &event["message"]["id"],
        &event["message"]["message_id"],
        &inner["id"],
        &inner["message_id"],
        uuid,
    ]
    .into_iter()
    .find_map(|v| Some(js_trim(v.as_str()?).to_string()).filter(|s| !s.is_empty()))
}

/// Port of `readClaudeSubagentHandback`: the call id of a `SubagentHandback` tool use.
fn handback_call(block: &Value) -> Option<String> {
    if block["type"] != "tool_use" || block["name"] != "SubagentHandback" {
        return None;
    }
    block["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(String::from)
}

/// `isSyntheticUserEntry`: a row Claude Code wrote for itself, not a prompt.
fn is_synthetic_user_entry(msg: &Value) -> bool {
    msg["isSynthetic"] == true
        || msg["isMeta"] == true
        || msg["noCommandRan"] == true
        || truthy(&msg["toolUseResult"])
}

/// The index of the one tool_result block a structured result belongs to
/// (`findClaudeToolUseResultBlock`).
fn structured_result_index(blocks: &[Value], result: &Value) -> Option<usize> {
    if result.is_null() {
        return None;
    }
    let results: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b["type"] == "tool_result")
        .map(|(i, _)| i)
        .collect();
    (results.len() == 1).then(|| results[0])
}

/// The block types that carry a tool's result.
fn is_tool_result_kind(kind: &str) -> bool {
    matches!(
        kind,
        "tool_result"
            | "mcp_tool_result"
            | "web_fetch_tool_result"
            | "web_search_tool_result"
            | "code_execution_tool_result"
            | "bash_code_execution_tool_result"
            | "text_editor_code_execution_tool_result"
            | "advisor_tool_result"
    )
}

fn non_empty(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn set_index(map: &mut Vec<(u64, String)>, index: u64, id: &str) {
    match map.iter_mut().find(|(i, _)| *i == index) {
        Some(entry) => entry.1 = id.to_string(),
        None => map.push((index, id.to_string())),
    }
}

fn assembled_item(item: AssembledItem) -> Item {
    match item {
        AssembledItem::Assistant { text, .. } => Item::Assistant(text),
        AssembledItem::Reasoning { text } => Item::Reasoning(text),
    }
}

/// `toolFields`: the kind and the raw input and output the worker sends for a detail.
fn detail_fields(detail: &Detail) -> Vec<(String, Value)> {
    let mut out = vec![];
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.push((key.to_string(), value));
        }
    };
    let obj = |pairs: Vec<(&str, Option<Value>)>| {
        let mut m = Map::new();
        for (k, v) in pairs {
            if let Some(v) = v {
                m.insert(k.to_string(), v);
            }
        }
        Value::Object(m)
    };
    match detail {
        Detail::Shell {
            command,
            cwd,
            output,
            exit_code,
        } => {
            put("kind", Some(json!("execute")));
            put(
                "rawInput",
                Some(obj(vec![
                    ("command", Some(json!(command))),
                    ("cwd", cwd.as_ref().map(|c| json!(c))),
                ])),
            );
            put(
                "rawOutput",
                Some(obj(vec![
                    ("output", output.as_ref().map(|o| json!(o))),
                    ("exitCode", exit_code.map(super::tool_detail::js_number)),
                ])),
            );
        }
        Detail::Read {
            file_path,
            content,
            offset,
            limit,
        } => {
            put("kind", Some(json!("read")));
            put(
                "rawInput",
                Some(obj(vec![
                    ("filePath", Some(json!(file_path))),
                    ("offset", offset.map(super::tool_detail::js_number)),
                    ("limit", limit.map(super::tool_detail::js_number)),
                ])),
            );
            put(
                "rawOutput",
                Some(obj(vec![("content", content.as_ref().map(|c| json!(c)))])),
            );
        }
        Detail::Edit { .. } | Detail::Write { .. } => {
            put("kind", Some(json!("edit")));
            put("rawInput", Some(detail.to_value()));
        }
        Detail::Search { query, fields, .. } => {
            put("kind", Some(json!("search")));
            put("rawInput", Some(obj(vec![("query", Some(json!(query)))])));
            let tool_name = match detail {
                Detail::Search { tool_name, .. } => tool_name.map(|t| json!(t)),
                _ => None,
            };
            put(
                "rawOutput",
                Some(obj(vec![
                    ("content", fields.content.as_ref().map(|c| json!(c))),
                    ("toolName", tool_name),
                    ("results", fields.web_results.as_ref().map(|r| json!(r))),
                    ("annotations", fields.annotations.as_ref().map(|a| json!(a))),
                ])),
            );
        }
        Detail::Fetch {
            url,
            prompt,
            result,
            ..
        } => {
            put("kind", Some(json!("fetch")));
            put(
                "rawInput",
                Some(obj(vec![
                    ("url", Some(json!(url))),
                    ("prompt", prompt.as_ref().map(|p| json!(p))),
                ])),
            );
            put(
                "rawOutput",
                Some(obj(vec![("result", result.as_ref().map(|r| json!(r)))])),
            );
        }
        Detail::Plan { text } => {
            put("kind", Some(json!("other")));
            put("rawInput", Some(json!({"plan": text})));
        }
        Detail::Unknown { input, output } => {
            put("kind", Some(json!("other")));
            put("rawInput", Some(input.clone()));
            put("rawOutput", Some(output.clone()));
        }
        Detail::PlainText { text, .. } => {
            put("kind", Some(json!("other")));
            put("rawOutput", text.as_ref().map(|t| json!(t)));
        }
    }
    out
}

/// The kind and raw input the worker sends for a call of `name` with `input`, for the rows
/// that settle a call Paseo denied before it ran. The call is mapped as a running one, so its
/// detail is the one the worker would send for it.
pub(super) fn tool_fields(name: &str, input: &Value, _cwd: &str) -> (&'static str, Value) {
    let Some(call) = mapper::map_running(&mapper::Params {
        call_id: Some("denied"),
        name,
        input,
        output: &Value::Null,
        tool_use_result: &Value::Null,
        mcp_server_names: &[],
    }) else {
        return ("other", Value::Null);
    };
    let fields = detail_fields(&call.detail);
    let kind = match fields
        .iter()
        .find(|(k, _)| k == "kind")
        .and_then(|(_, v)| v.as_str())
    {
        Some("execute") => "execute",
        Some("read") => "read",
        Some("edit") => "edit",
        Some("search") => "search",
        Some("fetch") => "fetch",
        _ => "other",
    };
    let raw_input = fields
        .into_iter()
        .find(|(k, _)| k == "rawInput")
        .map_or(Value::Null, |(_, v)| v);
    (kind, raw_input)
}
