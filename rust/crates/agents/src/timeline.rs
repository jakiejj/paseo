//! ACP `session/update` -> our timeline items (D3). Pure state: callers apply
//! the returned effects (emit a delta, write a row).
//!
//! Streaming text is one item upserted in place. It is emitted at most every
//! [`EMIT_EVERY`] and written to SQLite when done or every [`PERSIST_EVERY`].
//! Only written versions go to the change log; the ones in between are
//! live-only (see `runtime::AgentRt::apply`), so the log grows with the number
//! of checkpoints, not with every 60ms of text. A crash loses at most a second.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_core::ids::{new_id, now_ms};
use paseo_plugin::{
    McpToolIdentity, ProviderPlugin, ToolCall, ToolCallContext, parse_mcp_tool_name,
};
use paseo_protocol::types::{TimelineItem, TimelineKind};
use paseo_provider::limit;
use serde_json::{Map, Value, json};

/// The 60ms assistant-text window of spec 2.2 (`docs/agent-stream-performance.md`).
pub const EMIT_EVERY: Duration = Duration::from_millis(60);
pub const PERSIST_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq)]
pub struct Effect {
    pub item: TimelineItem,
    pub emit: bool,
    pub persist: bool,
}

impl Effect {
    pub fn both(item: TimelineItem) -> Self {
        Self {
            item,
            emit: true,
            persist: true,
        }
    }
}

/// The binary block (an image) of a tool result, by its MIME field.
fn is_binary(block: &Map<String, Value>) -> bool {
    ["mimeType", "mime_type", "media_type"]
        .iter()
        .any(|key| block.get(*key).is_some_and(Value::is_string))
        && block.get("data").is_some_and(Value::is_string)
}

/// Part of an image is useless to every reader, so it goes whole when its item is cut.
fn drop_binaries(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(drop_binaries),
        Value::Object(map) if is_binary(map) => {
            map.insert("data".into(), json!("…[truncated]"));
        }
        Value::Object(map) => map.values_mut().for_each(drop_binaries),
        _ => {}
    }
}

/// `item` small enough to send and store, as TS bounds what enters its timeline
/// (`limitAgentTimelineItemContent`). A tool call has two parts, each with TS's budget for a tool
/// call: the `detail` clients show, and the adapter's own fields it was read from.
pub fn bounded(mut item: TimelineItem) -> TimelineItem {
    if item.kind == TimelineKind::ToolCall {
        if limit::limit_to(&item.data, limit::TOOL_CALL_BUDGET).is_none() {
            return item;
        }
        drop_binaries(&mut item.data);
        let detail = item.data.as_object_mut().and_then(|d| d.remove("detail"));
        let fit = |v: Value| limit::limit_to(&v, limit::TOOL_CALL_BUDGET).unwrap_or(v);
        item.data = fit(item.data);
        if let Some(detail) = detail {
            item.data["detail"] = fit(detail);
        }
    } else if matches!(
        item.kind,
        TimelineKind::AssistantMessage | TimelineKind::Thought
    ) {
        // Room for the item's other fields, which are short.
        let budget = limit::ITEM_BUDGET - 1024;
        let text = item.data["text"].as_str();
        if let Some(cut) = text.and_then(|text| limit::limit_streamed(text, budget)) {
            item.data["text"] = json!(cut);
        }
    } else if let Some(data) = limit::limit_to(&item.data, limit::ITEM_BUDGET) {
        item.data = data;
    }
    item
}

#[derive(Debug)]
struct Open {
    item: TimelineItem,
    last_emit: Instant,
    last_persist: Instant,
    /// Text appended since the last emit.
    dirty: bool,
}

#[derive(Debug)]
pub struct Timeline {
    agent_id: String,
    next_index: u64,
    open: Option<Open>,
    /// Tool calls of the current turn, by ACP `toolCallId`.
    tools: HashMap<String, TimelineItem>,
    /// The current turn's plan item; ACP resends the whole plan each time.
    plan: Option<TimelineItem>,
    /// The adapter's own name of each tool call in `tools` (its non-standard
    /// `name` field), for the plugin.
    names: HashMap<String, String>,
    /// The provider's plugin: maps tool calls, decides which keep a turn open.
    plugin: Option<Arc<dyn ProviderPlugin>>,
    /// The session's MCP server names, for the plugin.
    mcp_servers: Vec<String>,
    /// Tool calls a subagent made (see [`subagent_update`]). Kept across
    /// turns: a background subagent outlives the turn that launched it.
    subagent_tools: HashSet<String>,
    /// Tool calls the provider reports as outliving their turn (`outlivesTurn`): a running
    /// shell the turn started. `end_turn` leaves them open, so their completion updates the
    /// same row. Forgotten once the call completes or fails.
    outliving_tools: HashSet<String>,
    /// Tool calls the plugin keeps out of the timeline
    /// (`ProviderPlugin::include_tool_call`). Kept across turns, so a late
    /// update of one cannot add a row.
    excluded_tools: HashSet<String>,
    /// The merged data of excluded calls still running, for the permission
    /// requests they back ([`Self::tool_data`]).
    excluded_data: HashMap<String, Value>,
}

impl Timeline {
    #[cfg(test)]
    pub fn new(agent_id: &str, next_index: u64) -> Self {
        Self::with_plugin(agent_id, next_index, None)
    }

    pub fn with_plugin(
        agent_id: &str,
        next_index: u64,
        plugin: Option<Arc<dyn ProviderPlugin>>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            next_index,
            open: None,
            tools: HashMap::new(),
            plan: None,
            names: HashMap::new(),
            plugin,
            mcp_servers: vec![],
            subagent_tools: HashSet::new(),
            outliving_tools: HashSet::new(),
            excluded_tools: HashSet::new(),
            excluded_data: HashMap::new(),
        }
    }

    /// The names of the MCP servers the session was opened with.
    pub fn set_mcp_servers(&mut self, names: Vec<String>) {
        self.mcp_servers = names;
    }

    /// The agent moved to another provider (`agent.provider.switch`).
    pub fn set_plugin(&mut self, plugin: Option<Arc<dyn ProviderPlugin>>) {
        self.plugin = plugin;
    }

    /// An open tool call the plugin says keeps the turn running (see
    /// `ProviderPlugin::keeps_turn_open`). Always false without a plugin.
    pub fn keeps_turn_open(&self) -> bool {
        let Some(plugin) = &self.plugin else {
            return false;
        };
        self.tools.iter().any(|(id, t)| {
            if t.done || t.kind != TimelineKind::ToolCall {
                return false;
            }
            let locations = locations(&t.data);
            plugin.keeps_turn_open(&call_view(id, self.names.get(id), &t.data, &locations))
        })
    }

    /// The error the plugin finds in the message the turn is ending on (see
    /// `ProviderPlugin::turn_error`). A tool call after the message means it was not the last word.
    pub fn turn_error(&self) -> Option<String> {
        let last = &self.open.as_ref()?.item;
        if last.kind != TimelineKind::AssistantMessage {
            return None;
        }
        self.plugin
            .as_ref()?
            .turn_error(last.data["text"].as_str()?)
    }

    fn new_item(&mut self, kind: TimelineKind, data: Value, done: bool) -> TimelineItem {
        let item = TimelineItem {
            id: new_id("itm"),
            agent_id: self.agent_id.clone(),
            index: self.next_index,
            kind,
            data,
            done,
            created_at: now_ms(),
            rev: None,
        };
        self.next_index += 1;
        item
    }

    /// Append a complete daemon-owned item (user message, system, error, turn end, permission).
    pub fn push(&mut self, kind: TimelineKind, data: Value, done: bool) -> Vec<Effect> {
        let mut out = self.close_open();
        let item = self.new_item(kind, data, done);
        out.push(Effect::both(item));
        out
    }

    /// Items not yet written in full (for snapshots).
    pub fn open_item(&self) -> Option<&TimelineItem> {
        self.open.as_ref().map(|o| &o.item)
    }

    pub fn has_dirty(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.dirty)
    }

    /// Emit held-back text (called from the coalescing timer).
    pub fn flush(&mut self, now: Instant) -> Vec<Effect> {
        let Some(o) = self.open.as_mut() else {
            return vec![];
        };
        if !o.dirty {
            return vec![];
        }
        o.dirty = false;
        o.last_emit = now;
        let persist = now.duration_since(o.last_persist) >= PERSIST_EVERY;
        if persist {
            o.last_persist = now;
        }
        vec![Effect {
            item: o.item.clone(),
            emit: true,
            persist,
        }]
    }

    /// Finish the streaming text item, if any: text that arrived outside a
    /// turn, or text the next prompt or steer must not be appended to.
    pub fn finish_open(&mut self) -> Vec<Effect> {
        self.close_open()
    }

    fn close_open(&mut self) -> Vec<Effect> {
        match self.open.take() {
            Some(mut o) => {
                o.item.done = true;
                vec![Effect::both(o.item)]
            }
            None => vec![],
        }
    }

    /// Turn ended: close streaming text and any tool call left open.
    pub fn end_turn(&mut self) -> Vec<Effect> {
        let mut out = self.close_open();
        self.names.clear();
        let (outliving, closing): (Vec<_>, Vec<_>) = self
            .tools
            .drain()
            .partition(|(id, _)| self.outliving_tools.contains(id));
        self.tools.extend(outliving);
        let mut tools: Vec<_> = closing
            .into_iter()
            .map(|(_, t)| t)
            .filter(|t| !t.done)
            .collect();
        tools.sort_by_key(|t| t.index);
        for mut t in tools {
            t.done = true;
            if t.kind == TimelineKind::System {
                // A compaction the adapter never reported the end of.
                t.data = text("Context compaction did not finish");
            }
            out.push(Effect::both(t));
        }
        if let Some(mut p) = self.plan.take()
            && !p.done
        {
            p.done = true;
            out.push(Effect::both(p));
        }
        out
    }

    /// The data of an open tool call item (`{title, kind, input?, content?, ...}`).
    pub fn tool_data(&self, tool_call_id: &str) -> Option<&Value> {
        self.tools
            .get(tool_call_id)
            .map(|t| &t.data)
            .or_else(|| self.excluded_data.get(tool_call_id))
    }

    /// The tool name of call `tool_call_id`: the one the timeline shows (`tool_name`), else the
    /// adapter's own `name`.
    pub fn tool_name(&self, tool_call_id: &str) -> Option<&str> {
        self.tool_data(tool_call_id)
            .and_then(|d| d["tool_name"].as_str())
            .or_else(|| self.names.get(tool_call_id).map(String::as_str))
            .filter(|n| !n.is_empty())
    }

    /// Names of the MCP servers the session was opened with.
    pub fn mcp_servers(&self) -> &[String] {
        &self.mcp_servers
    }

    pub fn observe_completed_tool(&self, session: &str, id: &str) {
        if let Some(plugin) = &self.plugin
            && let Some(item) = self.tools.get(id)
            && item.data["status"] == "completed"
        {
            plugin.session_tool_completed(
                session,
                &call_view(id, self.names.get(id), &item.data, &locations(&item.data)),
            );
        }
    }

    /// Apply one ACP `update` object (the `update` field of `session/update`).
    pub fn apply(&mut self, update: &Value, now: Instant) -> Vec<Effect> {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self.subagent_update(kind, update) {
            return vec![];
        }
        match kind {
            "agent_message_chunk" => self.chunk(TimelineKind::AssistantMessage, update, now),
            "agent_thought_chunk" => self.chunk(TimelineKind::Thought, update, now),
            // A prompt the provider sent itself (a reminder, a synthetic follow-up) and marks
            // hidden stays out of the timeline, live and in `session/load` replay alike. It
            // still ends the open message, so the text around it does not merge.
            "user_message_chunk" if update["_meta"]["hideFromScrollback"] == true => {
                self.close_open()
            }
            "user_message_chunk" => self.chunk(TimelineKind::UserMessage, update, now),
            "tool_call" | "tool_call_update" => self.tool(update),
            "plan" => self.plan(update),
            // An adapter can report an error without ending the running turn.
            "paseo_error" => self.push(
                TimelineKind::Error,
                json!({"message": update["message"]}),
                true,
            ),
            _ => vec![],
        }
    }

    /// Whether `update` is a subagent's, which stays out of this timeline.
    /// claude-agent-acp sends a subagent's messages and tool calls to the
    /// root session when the client has no subagent sessions, each stamped
    /// with the Agent call it runs under (`_meta.claudeCode.parentToolUseId`).
    /// Shown here they would split the parent's reply; the subagent's own
    /// timeline (`agent.subagent.timeline`) shows them. A later update of a
    /// subagent's tool call can lose the stamp, so its id is remembered.
    /// Plans pass: the Task tools share one checklist between all agents.
    fn subagent_update(&mut self, kind: &str, update: &Value) -> bool {
        let stamped = update["_meta"]["claudeCode"]["parentToolUseId"]
            .as_str()
            .is_some_and(|p| !p.is_empty());
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => stamped,
            "tool_call" | "tool_call_update" => {
                let Some(id) = update["toolCallId"].as_str() else {
                    return stamped;
                };
                if stamped && !self.tools.contains_key(id) {
                    self.subagent_tools.insert(id.to_string());
                }
                self.subagent_tools.contains(id)
            }
            _ => false,
        }
    }

    fn chunk(&mut self, kind: TimelineKind, update: &Value, now: Instant) -> Vec<Effect> {
        let text = content_text(update.get("content").unwrap_or(&Value::Null));
        if text.is_empty() {
            return vec![];
        }
        let mut out = vec![];
        let answers = update["answerToSteers"]
            .as_array()
            .filter(|ids| !ids.is_empty());
        if answers.is_some() || self.open.as_ref().is_some_and(|o| o.item.kind != kind) {
            out.extend(self.close_open());
        }
        match self.open.as_mut() {
            Some(o) => {
                match o.item.data.get_mut("text") {
                    Some(Value::String(cur)) => cur.push_str(&text),
                    _ => o.item.data["text"] = Value::String(text),
                }
                let emit = now.duration_since(o.last_emit) >= EMIT_EVERY;
                let persist = now.duration_since(o.last_persist) >= PERSIST_EVERY;
                if emit {
                    o.last_emit = now;
                    o.dirty = false;
                } else {
                    o.dirty = true;
                }
                if persist {
                    o.last_persist = now;
                }
                if emit || persist {
                    out.push(Effect {
                        item: o.item.clone(),
                        emit,
                        persist,
                    });
                }
            }
            None => {
                let mut data = json!({ "text": text });
                if let Some(ids) = answers {
                    data["answer_to_steers"] = json!(ids);
                }
                let item = self.new_item(kind, data, false);
                out.push(Effect::both(item.clone()));
                self.open = Some(Open {
                    item,
                    last_emit: now,
                    last_persist: now,
                    dirty: false,
                });
            }
        }
        out
    }

    fn tool(&mut self, u: &Value) -> Vec<Effect> {
        let Some(id) = u
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            return vec![];
        };
        if self.excluded(&id, u) {
            return vec![];
        }
        match (u["outlivesTurn"].as_bool(), u["status"].as_str()) {
            (Some(true), _) => {
                self.outliving_tools.insert(id.clone());
            }
            (_, Some("completed" | "failed")) => {
                self.outliving_tools.remove(&id);
            }
            _ => {}
        }
        let seen = self.tools.get(&id).map(|t| t.kind);
        if seen == Some(TimelineKind::System) || (seen.is_none() && is_compaction(u)) {
            return self.compaction(id, u);
        }
        let mut out = vec![];
        let mut item = match self.tools.remove(&id) {
            Some(t) => t,
            None => {
                out.extend(self.close_open());
                self.new_item(
                    TimelineKind::ToolCall,
                    json!({ "tool_call_id": id, "status": "pending" }),
                    false,
                )
            }
        };
        item.done = merge_tool_update(&mut item.data, u);
        if let Some(name) = acp_tool_name(u) {
            self.names.insert(id.clone(), name.to_string());
        }
        // Recomputed from the merged data on every update, so a call
        // announced before its input arrived gets its detail when it does.
        self.set_detail(&id, &mut item);
        out.push(Effect::both(item.clone()));
        self.tools.insert(id, item);
        out
    }

    /// Whether tool call `id` stays out of the timeline
    /// (`ProviderPlugin::include_tool_call`), merging `u` into its kept data
    /// when it does. The plugin is asked once, on the call's first update;
    /// the call's data stays readable through [`Self::tool_data`] for
    /// permission requests until it ends.
    fn excluded(&mut self, id: &str, u: &Value) -> bool {
        if let Some(data) = self.excluded_data.get_mut(id) {
            if merge_tool_update(data, u) {
                self.excluded_data.remove(id);
            }
            return true;
        }
        if self.excluded_tools.contains(id) {
            return true;
        }
        let Some(plugin) = &self.plugin else {
            return false;
        };
        if self.tools.contains_key(id) {
            return false;
        }
        let mut data = json!({ "tool_call_id": id, "status": "pending" });
        let done = merge_tool_update(&mut data, u);
        let name = acp_tool_name(u).map(String::from);
        let locations = locations(&data);
        if plugin.include_tool_call(&call_view(id, name.as_ref(), &data, &locations)) {
            return false;
        }
        self.excluded_tools.insert(id.to_string());
        if !done {
            self.excluded_data.insert(id.to_string(), data);
        }
        true
    }

    /// Recompute the `detail` of tool call `id` from its merged data, as the
    /// plugin maps it when it does.
    fn set_detail(&self, id: &str, item: &mut TimelineItem) {
        let mut detail = tool_detail(&item.data);
        let mut mcp = None;
        if let Some(plugin) = &self.plugin {
            let locations = locations(&item.data);
            let call = call_view(id, self.names.get(id), &item.data, &locations);
            let cx = ToolCallContext {
                mcp_servers: &self.mcp_servers,
            };
            if let Some(patch) = plugin.tool_call(&call, &cx) {
                if let Some(name) = patch.name {
                    item.data["tool_name"] = json!(name);
                }
                if let Some(d) = patch.detail {
                    detail = d;
                }
                mcp = patch.mcp;
            }
        }
        let mcp = mcp
            .or_else(|| mcp_identity(&item.data["mcp"]))
            .or_else(|| self.read_mcp_name(self.names.get(id).map(String::as_str)));
        if let Some(mcp) = mcp {
            item.data["mcp"] = json!(mcp);
        }
        item.data["detail"] = detail;
    }

    /// The adapter's own tool name (`name`) read against the session's MCP servers (TS
    /// `parseMcpToolName`, which the ACP connection runs on every call).
    fn read_mcp_name(&self, name: Option<&str>) -> Option<McpToolIdentity> {
        parse_mcp_tool_name(name?, &self.mcp_servers)
    }

    /// The MCP server and tool a `session/request_permission` is for (`toolCall`): its own
    /// `mcp`, the call's when the timeline already knows it, else what the plugin or the
    /// adapter's name says about the request's tool call merged over the known one.
    pub fn permission_mcp(&self, tool: &Value) -> Option<Value> {
        if let Some(mcp) = mcp_identity(&tool["mcp"]) {
            return Some(json!(mcp));
        }
        let id = tool["toolCallId"].as_str().unwrap_or_default();
        let known = self.tool_data(id);
        if let Some(mcp) = known.and_then(|k| mcp_identity(&k["mcp"])) {
            return Some(json!(mcp));
        }
        let mut data = known.cloned().unwrap_or_else(|| json!({}));
        merge_tool_update(&mut data, tool);
        if let Some(name) = tool["tool_name"].as_str() {
            data["tool_name"] = json!(name);
        }
        let name = acp_tool_name(tool)
            .map(String::from)
            .or_else(|| self.names.get(id).cloned());
        let mut mcp = None;
        if let Some(plugin) = &self.plugin {
            let locations = locations(&data);
            let call = call_view(id, name.as_ref(), &data, &locations);
            let cx = ToolCallContext {
                mcp_servers: &self.mcp_servers,
            };
            mcp = plugin.tool_call(&call, &cx).and_then(|p| p.mcp);
        }
        mcp.or_else(|| self.read_mcp_name(name.as_deref()))
            .map(|m| json!(m))
    }

    /// The user answered the questions of tool call `id`: `answers` holds
    /// one entry per question, in order (`None` when left blank). Kept on
    /// the call (`data.answers`) so its history shows what was chosen.
    /// `None` when the turn has no such call.
    pub fn record_answers(&mut self, id: &str, answers: Vec<Option<String>>) -> Option<Effect> {
        let mut item = self.tools.remove(id)?;
        item.data["answers"] = json!(answers);
        self.set_detail(id, &mut item);
        self.tools.insert(id.to_string(), item.clone());
        Some(Effect::both(item))
    }

    /// A context compaction, reported as a tool call: one `system` item,
    /// "Compacting context..." until the call ends.
    fn compaction(&mut self, id: String, u: &Value) -> Vec<Effect> {
        let mut out = vec![];
        let (mut item, fresh) = match self.tools.remove(&id) {
            Some(t) => (t, false),
            None => {
                out.extend(self.close_open());
                let item =
                    self.new_item(TimelineKind::System, text("Compacting context..."), false);
                (item, true)
            }
        };
        let end = match u.get("status").and_then(Value::as_str) {
            Some("completed") => Some(text("Context compacted")),
            // claude-agent-acp's content is "Compaction failed: <error>".
            Some("failed") => Some(text(
                tool_text(u.get("content")).unwrap_or_else(|| "Context compaction failed".into()),
            )),
            _ => None,
        };
        match end {
            Some(data) if !item.done => {
                item.data = data;
                item.done = true;
                out.push(Effect::both(item.clone()));
            }
            None if fresh => out.push(Effect::both(item.clone())),
            // Heartbeats and repeated terminal reports change nothing.
            _ => {}
        }
        self.tools.insert(id, item);
        out
    }

    fn plan(&mut self, u: &Value) -> Vec<Effect> {
        let entries = u.get("entries").cloned().unwrap_or(json!([]));
        let mut out = vec![];
        let item = match self.plan.take() {
            Some(mut p) => {
                p.data = json!({ "entries": entries });
                p
            }
            None => {
                out.extend(self.close_open());
                self.new_item(TimelineKind::Plan, json!({ "entries": entries }), false)
            }
        };
        out.push(Effect::both(item.clone()));
        self.plan = Some(item);
        out
    }
}

/// Text of an ACP content block. Non-text blocks become a short marker so the
/// timeline still shows something happened.
pub fn content_text(c: &Value) -> String {
    match c.get("type").and_then(Value::as_str) {
        Some("text") => c
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Some("image") => "[image]".into(),
        Some("audio") => "[audio]".into(),
        Some("resource_link") => c
            .get("uri")
            .and_then(Value::as_str)
            .map(|u| format!("[{u}]"))
            .unwrap_or_default(),
        Some("resource") => c
            .get("resource")
            .and_then(|r| r.get("text").or_else(|| r.get("uri")))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

// ------------------------------------------------------- tool call details
//
// A port of the TS ACP provider's `mapToolDetail` / `readErrorMessage`
// (packages/server/.../providers/acp-agent.ts), plus what its Claude
// provider shows for ExitPlanMode (the plan) and AskUserQuestion (the
// questions and their options).

/// The synthetic tool call claude-agent-acp 0.113 and codex-acp 2.12 report a
/// context compaction as, to a client that does not advertise ACP's
/// `compaction_update` (`clientCapabilities.session.compaction`; we don't).
/// claude-agent-acp also names the tool `compact`.
fn is_compaction(u: &Value) -> bool {
    u["_meta"]["claudeCode"]["toolName"] == "compact" || u["title"] == "Compact conversation"
}

/// The first of `keys` holding a non-blank string.
fn read_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| {
        v.get(*k)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    })
}

/// The first of `keys` holding a number.
fn read_num(v: &Value, keys: &[&str]) -> Option<Value> {
    keys.iter()
        .find_map(|k| v.get(*k).filter(|n| n.is_number()).cloned())
}

/// `command` plus its string `args`; an argv array is joined.
fn shell_command(input: &Value) -> Option<String> {
    let words = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    };
    let mut parts = match input.get("command") {
        Some(Value::String(c)) if !c.trim().is_empty() => vec![c.clone()],
        Some(argv @ Value::Array(_)) => match words(argv).as_slice() {
            // `bash -lc "<script>"` shows as the script.
            [_, flag, script] if flag == "-c" || flag == "-lc" => vec![script.clone()],
            w => w.to_vec(),
        },
        _ => vec![],
    };
    if parts.is_empty() {
        return None;
    }
    parts.extend(input.get("args").map(words).unwrap_or_default());
    Some(parts.join(" "))
}

/// The text of a tool call's `content` blocks, joined.
fn tool_text(content: Option<&Value>) -> Option<String> {
    let parts: Vec<String> = content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| c["type"] == "content")
        .filter_map(|c| {
            let block = &c["content"];
            let t = match block["type"].as_str() {
                Some("resource_link") => block["title"]
                    .as_str()
                    .or_else(|| block["uri"].as_str())
                    .unwrap_or_default()
                    .to_string(),
                Some("resource") => match block["resource"]["text"].as_str() {
                    Some(t) => t.to_string(),
                    None => {
                        let mime = block["resource"]["mimeType"].as_str().unwrap_or("binary");
                        format!("[resource:{mime}]")
                    }
                },
                _ => content_text(block),
            };
            (!t.is_empty()).then_some(t)
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// A raw value as display text: strings as they are, the rest as JSON.
fn stringify(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(v.to_string()),
    }
}

/// `readErrorMessage`: a failed call's raw output as one message.
pub fn error_message(output: Option<&Value>) -> String {
    match output {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(o) => read_str(o, &["message", "error"])
            .unwrap_or("Tool call failed")
            .to_string(),
        None => "Tool call failed".into(),
    }
}

/// AskUserQuestion's `questions`: `[{question, header?, multi_select,
/// options: [{label, description?}]}]`.
fn questions(input: &Value) -> Option<Vec<Value>> {
    let list: Vec<Value> = input
        .get("questions")?
        .as_array()?
        .iter()
        .filter_map(|q| {
            let question = read_str(q, &["question"])?;
            let options: Vec<Value> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    let label = o.as_str().or_else(|| read_str(o, &["label"]))?;
                    let mut opt = json!({"label": label});
                    if let Some(d) = read_str(o, &["description"]) {
                        opt["description"] = json!(d);
                    }
                    Some(opt)
                })
                .collect();
            let mut out = json!({
                "question": question,
                "options": options,
                "multi_select": q["multiSelect"] == true,
            });
            if let Some(h) = read_str(q, &["header"]) {
                out["header"] = json!(h);
            }
            Some(out)
        })
        .collect();
    (!list.is_empty()).then_some(list)
}

/// The questions as text: each question, then one `- label: description`
/// line per option, or `→ answer` once it has one.
pub(crate) fn questions_text(list: &[Value]) -> String {
    let mut blocks = vec![];
    for q in list {
        let mut lines = vec![q["question"].as_str().unwrap_or_default().to_string()];
        if let Some(answer) = q["answer"].as_str() {
            lines.push(format!("→ {answer}"));
            blocks.push(lines.join("\n"));
            continue;
        }
        for o in q["options"].as_array().into_iter().flatten() {
            let label = o["label"].as_str().unwrap_or_default();
            lines.push(match o["description"].as_str() {
                Some(d) => format!("- {label}: {d}"),
                None => format!("- {label}"),
            });
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

/// `{type: plain_text, label, icon, text?}`.
fn plain_text(label: &str, icon: &str, text: Option<String>) -> Value {
    let mut d = json!({"type": "plain_text", "label": label, "icon": icon});
    if let Some(t) = text {
        d["text"] = json!(t);
    }
    d
}

/// The OpenAI Responses `web_search_call.action` some ACP agents (Grok) report as
/// `rawOutput.action`: `{type: "search", query, sources}` or `{type: "open_page", url}`.
fn web_search_action(output: &Value) -> Option<&Value> {
    let action = output.get("action").filter(|a| a.is_object())?;
    matches!(
        action["type"].as_str(),
        Some("search" | "open_page" | "find_in_page")
    )
    .then_some(action)
}

/// A web search's results (`{title, url}`), deduplicated by URL and limited to http(s): the
/// action's sources, `rawOutput.sources` / `rawOutput.results`, `resource_link` content and
/// the page an `open_page` action opened. A result without a title is titled by its URL.
fn web_search_results(
    output: &Value,
    action: Option<&Value>,
    content: Option<&Value>,
) -> Vec<Value> {
    let mut results: Vec<Value> = vec![];
    let mut add = |url: &Value, title: Option<&Value>| {
        let Some(url) = url.as_str() else { return };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || results.iter().any(|r| r["url"] == url)
        {
            return;
        }
        let title = title
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(url);
        results.push(json!({"title": title, "url": url}));
    };
    let null = Value::Null;
    let lists = [
        action.map_or(&null, |a| &a["sources"]),
        &output["sources"],
        &output["results"],
    ];
    for entry in lists.into_iter().filter_map(Value::as_array).flatten() {
        add(&entry["url"], entry.get("title"));
    }
    for item in content.and_then(Value::as_array).into_iter().flatten() {
        let block = &item["content"];
        if item["type"] == "content" && block["type"] == "resource_link" {
            add(
                &block["uri"],
                block.get("title").or_else(|| block.get("name")),
            );
        }
    }
    if let Some(a) = action.filter(|a| a["type"] == "open_page") {
        add(&a["url"], None);
    }
    results
}

/// Drop `null` fields so optional ones are omitted.
fn compact(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
    }
    v
}

/// The typed detail of a tool call item's data (`{title, kind, input?,
/// output?, content?, locations?, tool_name?}`), in the shape of the app's
/// `ToolCallDetail` with snake_case keys: `shell`, `read`, `edit`, `write`,
/// `search`, `fetch`, `plan`, `plain_text` or `unknown`.
pub fn tool_detail(data: &Value) -> Value {
    let null = Value::Null;
    let input = data.get("input").unwrap_or(&null);
    let output = data.get("output").unwrap_or(&null);
    let content = data.get("content");
    let tool_name = data.get("tool_name").and_then(Value::as_str);
    let kind = data.get("kind").and_then(Value::as_str).unwrap_or("other");
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .or_else(|| data.get("tool_call_id").and_then(Value::as_str))
        .unwrap_or_default();
    let text = tool_text(content);
    let diff = content
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find(|i| i["type"] == "diff"));
    let first_location = data["locations"][0]["path"]
        .as_str()
        .filter(|p| !p.is_empty());
    let file_path = || {
        diff.and_then(|d| d["path"].as_str())
            .filter(|p| !p.is_empty())
            .or(first_location)
            .or_else(|| read_str(input, &["path", "file_path", "filePath", "file"]))
            .unwrap_or(title)
            .to_string()
    };
    let text_or = |keys: &[&str]| {
        text.clone()
            .or_else(|| read_str(output, keys).map(String::from))
    };

    if let Some(mut list) = questions(input) {
        for (q, a) in list
            .iter_mut()
            .zip(data["answers"].as_array().into_iter().flatten())
        {
            if let Some(a) = a.as_str() {
                q["answer"] = json!(a);
            }
        }
        let mut d = plain_text(title, "wrench", Some(questions_text(&list)));
        d["questions"] = Value::Array(list);
        return d;
    }
    // A call that launched a typed subagent is the subagent's card, as TS's: a launch marker
    // labeled with its type and task. The child's activity lives in the subagents track.
    if let Some(agent_type) = read_str(input, &["subagent_type"]) {
        return compact(json!({
            "type": "sub_agent",
            "sub_agent_type": agent_type,
            "description": read_str(input, &["description"]),
            // COMPAT(subagent-log): apps before v0.14.1 require `log`; remove after 2027-04-30.
            "log": "",
        }));
    }
    if (kind == "switch_mode" || tool_name == Some("ExitPlanMode"))
        && let Some(plan) = read_str(input, &["plan"])
    {
        return json!({"type": "plan", "text": plan});
    }
    match kind {
        "read" => compact(json!({
            "type": "read",
            "file_path": file_path(),
            "content": text_or(&["content", "text"]).or_else(|| output.as_str().map(String::from)),
            "offset": read_num(input, &["offset", "line"]),
            "limit": read_num(input, &["limit"]),
        })),
        "edit" | "delete" | "move" => {
            // A diff without old text, or a Claude Write input, makes a file.
            let new_file = match diff {
                Some(d) => d["oldText"].is_null() && kind == "edit",
                None => {
                    kind == "edit"
                        && input.get("content").is_some_and(Value::is_string)
                        && read_str(input, &["oldText", "oldString", "old_string"]).is_none()
                }
            };
            if new_file {
                let body = diff
                    .and_then(|d| d["newText"].as_str())
                    .or_else(|| input["content"].as_str());
                return compact(
                    json!({"type": "write", "file_path": file_path(), "content": body}),
                );
            }
            let old = diff
                .and_then(|d| d["oldText"].as_str())
                .or_else(|| read_str(input, &["oldText", "oldString", "old_string"]));
            let new = if kind == "delete" {
                Some("")
            } else {
                diff.and_then(|d| d["newText"].as_str())
                    .or_else(|| read_str(input, &["newText", "newString", "new_string"]))
            };
            compact(json!({
                "type": "edit",
                "file_path": file_path(),
                "old_string": old,
                "new_string": new,
                "unified_diff": text,
            }))
        }
        "search" => {
            let files: Option<Vec<&str>> = data["locations"]
                .as_array()
                .map(|l| l.iter().filter_map(|l| l["path"].as_str()).collect());
            let action = web_search_action(output);
            let results = web_search_results(output, action, content);
            // The native Claude and Codex clients name the search tool (`rawOutput.toolName`);
            // Claude's also sends the model's notes on its results (`rawOutput.annotations`).
            let named = output["toolName"]
                .as_str()
                .filter(|n| matches!(*n, "search" | "grep" | "glob" | "web_search"));
            // A named web search keeps an empty query, as TS's does (Codex opening a page by
            // reference).
            let query = read_str(input, &["query", "pattern"])
                .or_else(|| action.and_then(|a| read_str(a, &["query"])))
                .or_else(|| action.and_then(|a| read_str(a, &["url"])))
                .or_else(|| {
                    named
                        .filter(|n| *n == "web_search")
                        .and_then(|_| input["query"].as_str())
                })
                .unwrap_or(title);
            let web = action.is_some() || !results.is_empty();
            let annotations: Vec<&str> = output["annotations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            compact(json!({
                "type": "search",
                "query": query,
                "tool_name": named.unwrap_or(if web { "web_search" } else { "search" }),
                "content": text_or(&["content", "text"]),
                "file_paths": files,
                "web_results": (!results.is_empty()).then_some(results),
                "annotations": (!annotations.is_empty()).then_some(annotations),
            }))
        }
        "execute" => compact(json!({
            "type": "shell",
            "command": shell_command(input).unwrap_or_else(|| title.to_string()),
            "cwd": read_str(input, &["cwd"]),
            "output": text_or(&["output", "formatted_output", "stdout", "text"])
                .or_else(|| output.as_str().map(String::from)),
            "exit_code": read_num(output, &["exitCode", "exit_code"]),
        })),
        "fetch" => compact(json!({
            "type": "fetch",
            "url": read_str(input, &["url"]).unwrap_or(title),
            "prompt": read_str(input, &["prompt"]),
            "result": text_or(&["result", "text", "content"]),
            "code": read_num(output, &["status", "code"]),
        })),
        "think" => plain_text(
            title,
            "brain",
            text.or_else(|| read_str(input, &["prompt"]).map(String::from))
                .or_else(|| stringify(data.get("output"))),
        ),
        "switch_mode" => plain_text(
            title,
            "sparkles",
            text.or_else(|| stringify(data.get("input"))),
        ),
        _ => match text {
            Some(t) => plain_text(title, "wrench", Some(t)),
            None => json!({"type": "unknown", "input": input, "output": output}),
        },
    }
}

// Older ACP adapters put the name in Zed's metadata field.
fn acp_tool_name(update: &Value) -> Option<&str> {
    [&update["name"], &update["_meta"]["tool_name"]]
        .into_iter()
        .find_map(|v| v.as_str().filter(|name| !name.is_empty()))
}

static NULL: Value = Value::Null;

/// Merge one ACP `tool_call` or `tool_call_update` into a tool call's data
/// (`{title, kind, status, input?, output?, ...}`). True once the call is
/// done (`completed` or `failed`).
fn merge_tool_update(data: &mut Value, u: &Value) -> bool {
    let Value::Object(data) = data else {
        return false;
    };
    for (from, to) in [
        ("title", "title"),
        ("kind", "kind"),
        ("status", "status"),
        ("rawInput", "input"),
        ("rawOutput", "output"),
        ("content", "content"),
        ("locations", "locations"),
    ] {
        if let Some(v) = u.get(from).filter(|v| !v.is_null()) {
            data.insert(to.into(), v.clone());
        }
    }
    // A transport that knows the MCP server and tool names them (non-standard, like `name`).
    if let Some(mcp) = mcp_identity(&u["mcp"]) {
        data.insert("mcp".into(), json!(mcp));
    }
    if let Some(name) = u["_meta"]["claudeCode"]["toolName"].as_str() {
        data.insert("tool_name".into(), json!(name));
    }
    if !data.contains_key("kind") {
        data.insert("kind".into(), json!("other"));
    }
    if !data.contains_key("title") {
        data.insert("title".into(), json!(""));
    }
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if status == "failed" {
        let error = error_message(data.get("output"));
        data.insert("error".into(), json!(error));
    } else {
        data.remove("error");
    }
    matches!(status.as_str(), "completed" | "failed")
}

/// `locations[].path` of a tool call item's data.
fn locations(data: &Value) -> Vec<String> {
    data["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["path"].as_str().map(String::from))
        .collect()
}

/// A tool call item's data as a plugin sees it.
fn call_view<'a>(
    id: &'a str,
    name: Option<&'a String>,
    data: &'a Value,
    locations: &'a [String],
) -> ToolCall<'a> {
    ToolCall {
        id,
        name: name.map(String::as_str),
        kind: data.get("kind").and_then(Value::as_str).unwrap_or("other"),
        title: data
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        status: data
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        input: data.get("input").unwrap_or(&NULL),
        output: data.get("output").unwrap_or(&NULL),
        locations,
        tool_name: data.get("tool_name").and_then(Value::as_str),
    }
}

/// An `{server, tool}` MCP identity, both named.
fn mcp_identity(v: &Value) -> Option<McpToolIdentity> {
    let server = v["server"].as_str().filter(|s| !s.is_empty())?;
    let tool = v["tool"].as_str().filter(|t| !t.is_empty())?;
    Some(McpToolIdentity {
        server: server.into(),
        tool: tool.into(),
    })
}

/// Plain `{text}` payload helper.
pub fn text(t: impl Into<String>) -> Value {
    let mut m = Map::new();
    m.insert("text".into(), Value::String(t.into()));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &str, t: &str) -> Value {
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": t}})
    }

    /// Keeps calls whose id starts with `relayed:` out of the timeline.
    #[derive(Debug)]
    struct ExcludesRelayed;

    impl ProviderPlugin for ExcludesRelayed {
        fn id(&self) -> &str {
            "test"
        }
        fn name(&self) -> &str {
            "Test"
        }
        fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
            vec![]
        }
        fn include_tool_call(&self, call: &ToolCall<'_>) -> bool {
            !call.id.starts_with("relayed:")
        }
    }

    #[test]
    fn a_large_tool_call_keeps_what_clients_show_and_drops_images_whole() {
        let mut tl = Timeline::new("a", 0);
        let output = "中".repeat(100_000);
        let update = json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "cat x",
            "kind": "execute", "status": "completed", "rawInput": {"command": "cat x"},
            "rawOutput": [{"type": "image", "source": {"type": "base64",
                "media_type": "image/png", "data": "A".repeat(200_000)}}],
            "content": [{"type": "content", "content": {"type": "text", "text": output}}]});
        let whole = tl.apply(&update, Instant::now()).pop().unwrap().item;
        assert_eq!(whole.data["detail"]["output"], output);
        let item = bounded(whole.clone());
        let size = |v: &Value| v.to_string().len();
        assert!(size(&item.data) < 129 * 1024, "{}", size(&item.data));
        let detail = &item.data["detail"];
        assert_eq!(detail["command"], "cat x");
        let shown = detail["output"].as_str().unwrap();
        assert!(shown.len() > 60 * 1024 && shown.contains("…[truncated "));
        assert_eq!(item.data["output"][0]["source"]["data"], "…[truncated]");
        assert_eq!(item.data["tool_call_id"], "t");
        assert_eq!(bounded(item.clone()), item);

        let small = tl.push(TimelineKind::Thought, text("hm"), true).pop();
        let small = small.unwrap().item;
        assert_eq!(bounded(small.clone()), small);
    }

    #[test]
    fn a_long_reply_stops_growing_at_its_limit() {
        let mut tl = Timeline::new("a", 0);
        let mut seen = vec![];
        for _ in 0..4 {
            let chunk = json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "é".repeat(50_000)}});
            tl.apply(&chunk, Instant::now());
            seen.push(bounded(tl.open_item().unwrap().clone()).data["text"].clone());
        }
        let last = seen[3].as_str().unwrap();
        assert!(last.ends_with("…[truncated]") && last.len() <= 256 * 1024);
        assert!(last.starts_with(seen[1].as_str().unwrap()) && seen[2] == seen[3]);
    }

    #[test]
    fn excluded_tool_calls_back_permissions_but_add_no_item() {
        let mut tl = Timeline::with_plugin("agt", 0, Some(Arc::new(ExcludesRelayed)));
        let now = Instant::now();
        let first = tl.apply(&chunk("agent_message_chunk", "Compare "), now);
        let message = first[0].item.id.clone();
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "relayed:1",
                          "title": "Run ls", "kind": "execute", "status": "pending",
                          "rawInput": {"CommandLine": "ls"}});
        assert!(tl.apply(&call, now).is_empty());
        // The streaming message stays open across the excluded call.
        assert_eq!(tl.open_item().map(|i| i.id.clone()), Some(message.clone()));
        let data = tl.tool_data("relayed:1").cloned().unwrap_or_default();
        assert_eq!(data["title"], "Run ls");
        assert_eq!(data["input"]["CommandLine"], "ls");
        let later = now + EMIT_EVERY;
        let out = tl.apply(&chunk("agent_message_chunk", "notes"), later);
        assert_eq!(out[0].item.id, message);
        assert_eq!(out[0].item.data["text"], "Compare notes");
        // Done: its data goes, and later updates still add nothing.
        let done = json!({"sessionUpdate": "tool_call_update", "toolCallId": "relayed:1",
                          "status": "completed"});
        assert!(tl.apply(&done, later).is_empty());
        assert!(tl.tool_data("relayed:1").is_none());
        assert!(
            tl.end_turn()
                .iter()
                .all(|e| e.item.kind != TimelineKind::ToolCall)
        );
        assert!(tl.apply(&done, later).is_empty());
        // The parent's own calls still show.
        let own =
            json!({"sessionUpdate": "tool_call", "toolCallId": "call_1", "status": "pending"});
        assert_eq!(tl.apply(&own, later).len(), 1);
    }

    /// TS `acp.test.ts`: an adapter's own `name` spelled for a configured server names the MCP
    /// server and tool; an unconfigured one stays unread.
    #[test]
    fn tool_calls_name_their_mcp_server_and_tool() {
        let mut tl = Timeline::new("agt", 0);
        tl.set_mcp_servers(vec!["test_mcp".into(), "paseo".into()]);
        let now = Instant::now();
        let call = |id: &str, name: &str| {
            json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": name,
                   "title": "echo", "kind": "other", "status": "pending"})
        };
        let out = tl.apply(&call("a", "mcp__test_mcp__echo_ping"), now);
        assert_eq!(
            out[0].item.data["mcp"],
            json!({"server": "test_mcp", "tool": "echo_ping"})
        );
        let mut legacy = call("legacy", "");
        legacy["_meta"] = json!({"tool_name":"test_mcp.echo_ping"});
        assert_eq!(
            tl.permission_mcp(&legacy),
            Some(json!({"server":"test_mcp","tool":"echo_ping"}))
        );
        assert_eq!(
            tl.apply(&legacy, now)[0].item.data["mcp"]["server"],
            "test_mcp"
        );
        // Later updates without the name keep it.
        let done = json!({"sessionUpdate": "tool_call_update", "toolCallId": "a",
                          "status": "completed"});
        let out = tl.apply(&done, now);
        assert_eq!(out[0].item.data["mcp"]["tool"], "echo_ping");
        let out = tl.apply(&call("b", "mcp__other__echo_ping"), now);
        assert!(out[0].item.data.get("mcp").is_none());
        // A transport that knows the server names it.
        let named = json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "x.y",
                           "kind": "other", "status": "pending",
                           "mcp": {"server": "x", "tool": "y"}});
        let out = tl.apply(&named, now);
        assert_eq!(out[0].item.data["mcp"], json!({"server": "x", "tool": "y"}));
    }

    /// TS `acp-agent.test.ts`: an approval for an MCP tool names its server and tool, from the
    /// request's own tool call or from the call the timeline already holds.
    #[test]
    fn permission_requests_name_their_mcp_server_and_tool() {
        let mut tl = Timeline::new("agt", 0);
        tl.set_mcp_servers(vec!["test_mcp".into()]);
        let echo = json!({"server": "test_mcp", "tool": "echo_ping"});
        let request = json!({"toolCallId": "r1", "name": "test_mcp.echo_ping", "title": "echo"});
        assert_eq!(tl.permission_mcp(&request), Some(echo.clone()));
        tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "r2",
                    "name": "mcp_test_mcp_echo_ping", "status": "pending"}),
            Instant::now(),
        );
        assert_eq!(tl.permission_mcp(&json!({"toolCallId": "r2"})), Some(echo));
        let builtin = json!({"toolCallId": "r3", "name": "read_file", "title": "Read"});
        assert_eq!(tl.permission_mcp(&builtin), None);
    }

    /// The final state of each item `updates` produce, in timeline order.
    fn replay(updates: &[Value]) -> Vec<TimelineItem> {
        let mut tl = Timeline::new("agt", 0);
        let now = Instant::now();
        let mut effects: Vec<Effect> = updates.iter().flat_map(|u| tl.apply(u, now)).collect();
        effects.extend(tl.end_turn());
        let mut items: Vec<TimelineItem> = vec![];
        for e in effects {
            match items.iter_mut().find(|i| i.id == e.item.id) {
                Some(i) => *i = e.item,
                None => items.push(e.item),
            }
        }
        items
    }

    fn hidden(t: &str) -> Value {
        let mut u = chunk("user_message_chunk", t);
        u["_meta"] = json!({"hideFromScrollback": true, "syntheticPrompt": true});
        u
    }

    fn kinds_and_texts(items: &[TimelineItem]) -> Vec<(TimelineKind, String)> {
        items
            .iter()
            .map(|i| (i.kind, i.data["text"].as_str().unwrap_or_default().into()))
            .collect()
    }

    /// TS: "hides provider-marked prompts while preserving adjacent user messages".
    #[test]
    fn hides_provider_marked_prompts_and_keeps_adjacent_user_messages() {
        let mut shown = chunk("user_message_chunk", "Last");
        shown["_meta"] = json!({"hideFromScrollback": false});
        let items = replay(&[
            chunk("user_message_chunk", "First"),
            hidden("hidden"),
            shown,
            chunk("agent_message_chunk", "Response"),
        ]);
        assert_eq!(
            kinds_and_texts(&items),
            vec![
                (TimelineKind::UserMessage, "First".into()),
                (TimelineKind::UserMessage, "Last".into()),
                (TimelineKind::AssistantMessage, "Response".into()),
            ]
        );
        assert!(items.iter().all(|i| i.done));
    }

    /// TS: "omits hidden provider prompts during loadSession replay". Replay goes through
    /// the same `apply`.
    #[test]
    fn omits_hidden_prompts_from_replay() {
        let items = replay(&[
            chunk("user_message_chunk", "Hello"),
            hidden("reminder"),
            chunk("agent_message_chunk", "Done"),
        ]);
        assert_eq!(
            kinds_and_texts(&items),
            vec![
                (TimelineKind::UserMessage, "Hello".into()),
                (TimelineKind::AssistantMessage, "Done".into()),
            ]
        );
    }

    /// TS: "separates ID-less assistant replies around hidden prompts".
    #[test]
    fn hidden_prompt_separates_the_replies_around_it() {
        let items = replay(&[
            chunk("agent_message_chunk", "First"),
            hidden("reminder"),
            chunk("agent_message_chunk", "Second"),
        ]);
        assert_eq!(
            kinds_and_texts(&items),
            vec![
                (TimelineKind::AssistantMessage, "First".into()),
                (TimelineKind::AssistantMessage, "Second".into()),
            ]
        );
        assert_ne!(items[0].id, items[1].id);
    }

    /// TS: "reads the newest assistant message across notifications for same message IDs" and
    /// "keeps an assistant message whole across a plugin row between chunks" (#13453). The
    /// status and notice updates a provider sends mid-stream add no row here, so the reply
    /// stays one item.
    #[test]
    fn notices_between_chunks_keep_one_assistant_item() {
        let items = replay(&[
            chunk("agent_message_chunk", "First half"),
            json!({"sessionUpdate": "session_info_update", "title": "Working"}),
            json!({"sessionUpdate": "usage_update", "used": 10, "size": 100}),
            json!({"sessionUpdate": "paseo_codex_usage", "usage": {}}),
            json!({"sessionUpdate": "paseo_background_tasks", "tasks": []}),
            json!({"sessionUpdate": "current_mode_update", "currentModeId": "default"}),
            json!({"sessionUpdate": "available_commands_update", "availableCommands": []}),
            chunk("agent_message_chunk", " and second half"),
        ]);
        assert_eq!(
            kinds_and_texts(&items),
            vec![(
                TimelineKind::AssistantMessage,
                "First half and second half".into()
            )]
        );
    }

    /// TS: "does not join assistant chunks across a reasoning row".
    #[test]
    fn reasoning_between_chunks_splits_the_reply() {
        let items = replay(&[
            chunk("agent_message_chunk", "A"),
            chunk("agent_thought_chunk", "thinking"),
            chunk("agent_message_chunk", "B"),
        ]);
        assert_eq!(
            kinds_and_texts(&items),
            vec![
                (TimelineKind::AssistantMessage, "A".into()),
                (TimelineKind::Thought, "thinking".into()),
                (TimelineKind::AssistantMessage, "B".into()),
            ]
        );
    }

    #[test]
    fn streams_text_into_one_item_and_coalesces() {
        let mut tl = Timeline::new("agt_1", 0);
        let t0 = Instant::now();
        let e = tl.apply(&chunk("agent_message_chunk", "Hel"), t0);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].item.data["text"], "Hel");
        // Within the window: held back, nothing emitted.
        let e = tl.apply(
            &chunk("agent_message_chunk", "l"),
            t0 + Duration::from_millis(10),
        );
        assert!(e.is_empty());
        assert!(tl.has_dirty());
        // Still inside the 60ms window at 55ms.
        let e = tl.apply(
            &chunk("agent_message_chunk", "o"),
            t0 + Duration::from_millis(55),
        );
        assert!(e.is_empty());
        let e = tl.flush(t0 + Duration::from_millis(60));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].item.data["text"], "Hello");
        assert!(e[0].emit && !e[0].persist);
        // A chunk after a second is persisted as a checkpoint.
        let e = tl.apply(
            &chunk("agent_message_chunk", "!"),
            t0 + Duration::from_millis(1100),
        );
        assert!(e[0].persist && !e[0].item.done);
        // A different kind closes the message.
        let e = tl.apply(
            &chunk("agent_thought_chunk", "hmm"),
            t0 + Duration::from_millis(1200),
        );
        assert_eq!(e.len(), 2);
        assert!(e[0].item.done && e[0].item.kind == TimelineKind::AssistantMessage);
        assert_eq!(e[0].item.data["text"], "Hello!");
        assert_eq!(e[1].item.kind, TimelineKind::Thought);
        assert_eq!(e[1].item.index, 1);
    }

    /// A shell the provider reports as outliving its turn keeps its row: the turn ends while
    /// the command runs, and the command's completion updates that row, not a new one.
    #[test]
    fn shell_outliving_its_turn_updates_its_own_row() {
        let mut tl = Timeline::new("agt_1", 5);
        let now = Instant::now();
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "sh1", "title": "sleep 30", "kind": "execute", "status": "in_progress", "outlivesTurn": true, "rawInput": {"command": "sleep 30"}}),
            now,
        );
        let row = e[0].item.id.clone();
        assert!(
            tl.end_turn().is_empty(),
            "the running shell is not closed at turn end"
        );
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "sh1", "status": "completed", "rawOutput": {"exitCode": 0}}),
            now,
        );
        assert_eq!(e[0].item.id, row, "the completion updates the same row");
        assert!(e[0].item.done);
        assert!(
            tl.end_turn().is_empty(),
            "a finished shell is not reopened or closed again"
        );
    }

    /// A shell that was not reported as outliving its turn closes at turn end, as before.
    #[test]
    fn running_tool_closes_at_turn_end_unless_it_outlives_the_turn() {
        let mut tl = Timeline::new("agt_1", 5);
        let now = Instant::now();
        tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read a.rs", "kind": "read", "status": "in_progress"}),
            now,
        );
        let e = tl.end_turn();
        assert_eq!(e.len(), 1);
        assert!(e[0].item.done);
    }

    #[test]
    fn tool_calls_upsert_by_id_and_close_at_turn_end() {
        let mut tl = Timeline::new("agt_1", 5);
        let now = Instant::now();
        tl.apply(&chunk("agent_message_chunk", "reading"), now);
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read a.rs", "kind": "read", "status": "pending", "rawInput": {"path": "a.rs"}}),
            now,
        );
        assert_eq!(e.len(), 2, "closes the text, opens the tool");
        let tool_id = e[1].item.id.clone();
        assert_eq!(e[1].item.data["input"]["path"], "a.rs");
        let e = tl.apply(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"}), now);
        assert_eq!(e[0].item.id, tool_id);
        assert!(!e[0].item.done);
        assert_eq!(e[0].item.data["title"], "Read a.rs");
        let e = tl.apply(&json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "title": "Edit", "status": "pending"}), now);
        assert_eq!(e[0].item.index, 7);
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "rawOutput": "ok"}),
            now,
        );
        assert!(e[0].item.done);
        assert_eq!(e[0].item.data["output"], "ok");
        let e = tl.end_turn();
        assert_eq!(e.len(), 1, "only the unfinished t2");
        assert_eq!(e[0].item.data["tool_call_id"], "t2");
        assert!(e[0].item.done);
    }

    /// claude-agent-acp's synthetic compaction tool call (we don't advertise
    /// `compaction_update`) becomes one `system` item.
    #[test]
    fn claude_compaction_is_one_system_item() {
        let mut tl = Timeline::new("a", 0);
        let now = Instant::now();
        tl.apply(&chunk("agent_message_chunk", "working"), now);
        let meta = json!({"claudeCode": {"toolName": "compact"}});
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Compact conversation",
                    "kind": "think", "status": "in_progress", "_meta": meta}),
            now,
        );
        assert_eq!(e.len(), 2, "closes the text, opens the note");
        assert_eq!(e[1].item.kind, TimelineKind::System);
        assert_eq!(e[1].item.data, json!({"text": "Compacting context..."}));
        assert!(!e[1].item.done);
        let id = e[1].item.id.clone();
        // The heartbeat changes nothing.
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress", "_meta": meta}),
            now,
        );
        assert!(e.is_empty());
        let done = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
                          "rawOutput": {"trigger": "automatic", "preTokens": 150_000}, "_meta": meta});
        let e = tl.apply(&done, now);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].item.id, id);
        assert_eq!(e[0].item.data, json!({"text": "Context compacted"}));
        assert!(e[0].item.done);
        // A duplicate terminal report is dropped.
        assert!(tl.apply(&done, now).is_empty());
        assert!(tl.end_turn().is_empty());
    }

    /// codex-acp's (no tool name), first seen already ended as on a replay,
    /// and a failure.
    #[test]
    fn codex_and_failed_compactions() {
        let mut tl = Timeline::new("a", 0);
        let now = Instant::now();
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "x1", "title": "Compact conversation",
                    "kind": "think", "status": "completed"}),
            now,
        );
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].item.kind, TimelineKind::System);
        assert_eq!(e[0].item.data, json!({"text": "Context compacted"}));
        assert!(e[0].item.done);
        tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "x2", "title": "Compact conversation",
                    "kind": "think", "status": "in_progress"}),
            now,
        );
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "x2", "status": "failed",
                    "content": [{"type": "content", "content": {"type": "text", "text": "Compaction failed: too short"}}]}),
            now,
        );
        assert_eq!(
            e[0].item.data,
            json!({"text": "Compaction failed: too short"})
        );
        assert!(e[0].item.done);
        // One left open when the turn ends is closed as unfinished.
        tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "x3", "title": "Compact conversation",
                    "kind": "think", "status": "in_progress"}),
            now,
        );
        let e = tl.end_turn();
        assert_eq!(e.len(), 1);
        assert_eq!(
            e[0].item.data,
            json!({"text": "Context compaction did not finish"})
        );
        assert!(e[0].item.done);
        // Other tool calls are untouched.
        let e = tl.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read a.rs", "kind": "read", "status": "pending"}),
            now,
        );
        assert_eq!(e[0].item.kind, TimelineKind::ToolCall);
    }

    /// The tool call item's data after `updates`.
    fn tool_after(updates: &[Value]) -> Value {
        let mut tl = Timeline::new("a", 0);
        let mut last = Value::Null;
        for u in updates {
            let mut u = u.clone();
            if u.get("sessionUpdate").is_none() {
                u["sessionUpdate"] = json!("tool_call_update");
            }
            if let Some(e) = tl.apply(&u, Instant::now()).pop() {
                last = e.item.data;
            }
        }
        last
    }

    fn detail_of(updates: &[Value]) -> Value {
        tool_after(updates)["detail"].clone()
    }

    // Shapes from claude-agent-acp 0.113.0, Codex and Gemini, as recorded
    // against the TS ACP provider (`mapToolDetail`).

    #[test]
    fn question_tool_shows_its_questions_and_options() {
        let d = detail_of(&[json!({
            "toolCallId": "toolu_q", "sessionUpdate": "tool_call", "title": "AskUserQuestion",
            "kind": "other", "status": "pending",
            "_meta": {"claudeCode": {"toolName": "AskUserQuestion"}},
            "rawInput": {"questions": [{
                "question": "Which path should Paseo take?", "header": "Path", "multiSelect": false,
                "options": [
                    {"label": "Narrow fix", "description": "Touch one file"},
                    {"label": "Protocol fix"},
                ],
            }]},
        })]);
        assert_eq!(d["type"], "plain_text");
        assert_eq!(
            d["text"],
            "Which path should Paseo take?\n- Narrow fix: Touch one file\n- Protocol fix"
        );
        assert_eq!(d["questions"][0]["header"], "Path");
        assert_eq!(
            d["questions"][0]["options"][1],
            json!({"label": "Protocol fix"})
        );
    }

    #[test]
    fn answered_question_shows_its_answer() {
        let mut tl = Timeline::new("a", 0);
        let ask = json!({
            "toolCallId": "toolu_q", "sessionUpdate": "tool_call", "title": "AskUserQuestion",
            "kind": "other", "status": "pending",
            "rawInput": {"questions": [
                {"question": "Which path?", "options": [{"label": "Narrow"}, {"label": "Wide"}]},
                {"question": "Tests?", "options": [{"label": "Yes"}]},
            ]},
        });
        tl.apply(&ask, Instant::now());
        assert!(tl.record_answers("toolu_other", vec![None]).is_none());
        let e = tl
            .record_answers("toolu_q", vec![Some("Wide".into()), None])
            .expect("the question's tool call");
        let d = &e.item.data["detail"];
        assert_eq!(d["text"], "Which path?\n→ Wide\n\nTests?\n- Yes");
        assert_eq!(d["questions"][0]["answer"], "Wide");
        assert!(d["questions"][1].get("answer").is_none());
        // The call's own completion keeps the answer.
        let done = json!({"toolCallId": "toolu_q", "sessionUpdate": "tool_call_update",
            "status": "completed", "rawOutput": "Your questions have been answered"});
        let item = tl.apply(&done, Instant::now()).pop().expect("update").item;
        assert_eq!(item.data["detail"]["questions"][0]["answer"], "Wide");
    }

    #[test]
    fn plan_think_and_mode_tools_keep_their_text() {
        let plan = detail_of(&[json!({
            "toolCallId": "toolu_plan", "sessionUpdate": "tool_call", "title": "Approve Plan",
            "kind": "switch_mode", "status": "pending",
            "_meta": {"claudeCode": {"toolName": "ExitPlanMode"}},
            "rawInput": {"plan": "1. do x\n2. do y"},
            "content": [{"type": "content", "content": {"type": "text", "text": "1. do x\n2. do y"}}],
        })]);
        assert_eq!(plan, json!({"type": "plan", "text": "1. do x\n2. do y"}));

        let task = detail_of(&[json!({
            "toolCallId": "toolu_task", "sessionUpdate": "tool_call", "title": "Explore",
            "kind": "think", "status": "pending",
            "rawInput": {"description": "Explore", "prompt": "find x", "subagent_type": "Explore"},
            "content": [{"type": "content", "content": {"type": "text", "text": "find x"}}],
        })]);
        assert_eq!(
            task,
            json!({"type": "sub_agent", "sub_agent_type": "Explore", "description": "Explore", "log": ""})
        );

        let thinking = detail_of(&[
            json!({"toolCallId": "c4", "title": "Thinking", "kind": "think",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "pondering"}}]}),
        ]);
        assert_eq!(thinking["text"], "pondering");

        let mode = detail_of(&[json!({"toolCallId": "c5", "title": "Switch to code",
            "kind": "switch_mode", "status": "pending", "rawInput": {"mode": "code"}})]);
        assert_eq!(
            mode,
            json!({"type": "plain_text", "label": "Switch to code", "icon": "sparkles", "text": "{\"mode\":\"code\"}"})
        );

        let link = detail_of(&[
            json!({"toolCallId": "c6", "title": "Open docs", "kind": "other",
            "status": "completed", "content": [{"type": "content",
            "content": {"type": "resource_link", "uri": "file:///p/README.md", "name": "README.md"}}]}),
        ]);
        assert_eq!(
            link,
            json!({"type": "plain_text", "label": "Open docs", "icon": "wrench", "text": "file:///p/README.md"})
        );
    }

    #[test]
    fn edit_announced_before_its_input_gets_the_diff() {
        let announce = json!({
            "toolCallId": "toolu_edit", "sessionUpdate": "tool_call", "title": "Edit",
            "kind": "edit", "status": "pending", "rawInput": {}, "content": [], "locations": [],
        });
        assert_eq!(
            detail_of(std::slice::from_ref(&announce)),
            json!({"type": "edit", "file_path": "Edit"})
        );
        let d = detail_of(&[
            announce,
            json!({
                "toolCallId": "toolu_edit", "title": "Edit src/a.ts", "kind": "edit",
                "rawInput": {"file_path": "/p/src/a.ts", "old_string": "const a = 1;", "new_string": "const a = 2;"},
                "content": [{"type": "diff", "path": "/p/src/a.ts", "oldText": "const a = 1;", "newText": "const a = 2;"}],
                "locations": [{"path": "/p/src/a.ts"}],
            }),
        ]);
        assert_eq!(
            d,
            json!({"type": "edit", "file_path": "/p/src/a.ts", "old_string": "const a = 1;", "new_string": "const a = 2;"})
        );
    }

    #[test]
    fn edits_writes_and_deletes() {
        // Gemini/Zed: the edit is only in the input.
        let generic = detail_of(&[
            json!({"toolCallId": "c2", "title": "Edit file", "kind": "edit",
            "status": "pending", "rawInput": {"path": "/p/x.ts", "oldText": "a", "newText": "b"}}),
        ]);
        assert_eq!(
            generic,
            json!({"type": "edit", "file_path": "/p/x.ts", "old_string": "a", "new_string": "b"})
        );
        let write = detail_of(&[
            json!({"toolCallId": "toolu_write", "sessionUpdate": "tool_call",
            "title": "Write NEW.md", "kind": "edit", "status": "pending",
            "rawInput": {"file_path": "/p/NEW.md", "content": "# Hi\n"},
            "content": [{"type": "diff", "path": "/p/NEW.md", "oldText": null, "newText": "# Hi\n"}]}),
        ]);
        assert_eq!(
            write,
            json!({"type": "write", "file_path": "/p/NEW.md", "content": "# Hi\n"})
        );
        let delete = detail_of(&[
            json!({"toolCallId": "c3", "title": "Delete old.ts", "kind": "delete",
            "status": "completed", "locations": [{"path": "/p/old.ts"}],
            "content": [{"type": "diff", "path": "/p/old.ts", "oldText": "gone", "newText": ""}]}),
        ]);
        assert_eq!(
            delete,
            json!({"type": "edit", "file_path": "/p/old.ts", "old_string": "gone", "new_string": ""})
        );
    }

    #[test]
    fn shell_calls_keep_command_cwd_and_exit_code() {
        let make = detail_of(&[
            json!({"toolCallId": "c7", "title": "Run", "kind": "execute",
            "status": "in_progress", "content": [{"type": "terminal", "terminalId": "term-1"}],
            "rawInput": {"command": "make", "args": ["build", "-j4"], "cwd": "/p"}}),
        ]);
        assert_eq!(
            make,
            json!({"type": "shell", "command": "make build -j4", "cwd": "/p"})
        );

        let codex = detail_of(&[
            json!({"toolCallId": "c1", "sessionUpdate": "tool_call", "title": "ls -la",
                "kind": "execute", "status": "in_progress",
                "rawInput": {"command": ["bash", "-lc", "ls -la"], "cwd": "/home/u/proj"}}),
            json!({"toolCallId": "c1", "status": "completed",
                "rawOutput": {"exit_code": 0, "stdout": "a\nb", "formatted_output": "a\nb"}}),
        ]);
        assert_eq!(
            codex,
            json!({"type": "shell", "command": "ls -la", "cwd": "/home/u/proj", "output": "a\nb", "exit_code": 0})
        );
    }

    #[test]
    fn search_keeps_the_file_list() {
        let d = detail_of(&[
            json!({"toolCallId": "c10", "title": "Search", "kind": "search",
            "status": "completed", "rawInput": {"query": "foo"},
            "locations": [{"path": "/p/1.ts", "line": 3}, {"path": "/p/2.ts"}]}),
        ]);
        assert_eq!(
            d,
            json!({"type": "search", "query": "foo", "tool_name": "search", "file_paths": ["/p/1.ts", "/p/2.ts"]})
        );
    }

    /// TS "ACP search tool details": a search tool call's start and completion.
    fn completed_search(start: Value, end: Value) -> Value {
        let mut first = json!({"sessionUpdate": "tool_call", "toolCallId": "ws-1",
            "kind": "search", "status": "in_progress", "title": "Web search:"});
        let mut last = json!({"sessionUpdate": "tool_call_update", "toolCallId": "ws-1",
            "status": "completed"});
        for (into, from) in [(&mut first, start), (&mut last, end)] {
            for (k, v) in from.as_object().into_iter().flatten() {
                into[k] = v.clone();
            }
        }
        detail_of(&[first, last])
    }

    /// TS: "reads a Grok web search query and its sources".
    #[test]
    fn web_search_reads_the_action_query_and_sources() {
        let d = completed_search(
            json!({"rawInput": {"variant": "WebSearch", "backend": true}}),
            json!({"title": "Web search:", "rawOutput": {
                "action": {"type": "search", "query": "react native onLayout nativeEvent",
                    "sources": [
                        {"type": "url", "url": "https://reactnative.dev/docs/layoutevent"},
                        {"type": "url", "url": "https://stackoverflow.com/questions/56738500"},
                        {"type": "url", "url": "https://reactnative.dev/docs/layoutevent"}]},
                "id": "ws-1", "status": "completed"}}),
        );
        assert_eq!(
            d,
            json!({"type": "search", "query": "react native onLayout nativeEvent",
                "tool_name": "web_search", "web_results": [
                    {"title": "https://reactnative.dev/docs/layoutevent",
                     "url": "https://reactnative.dev/docs/layoutevent"},
                    {"title": "https://stackoverflow.com/questions/56738500",
                     "url": "https://stackoverflow.com/questions/56738500"}]})
        );
    }

    /// TS: "shows the page a Grok open_page action opened".
    #[test]
    fn web_search_shows_the_opened_page() {
        let d = completed_search(
            json!({"rawInput": {"variant": "WebSearch", "backend": true}}),
            json!({"rawOutput": {
                "action": {"type": "open_page", "url": "https://reactnative.dev/docs/view"},
                "id": "ws-1", "status": "completed"}}),
        );
        assert_eq!(
            d,
            json!({"type": "search", "query": "https://reactnative.dev/docs/view",
                "tool_name": "web_search", "web_results": [
                    {"title": "https://reactnative.dev/docs/view",
                     "url": "https://reactnative.dev/docs/view"}]})
        );
    }

    /// TS: "lists web resource_link content blocks as results".
    #[test]
    fn web_resource_links_are_results() {
        let d = completed_search(
            json!({"title": "Search the web", "rawInput": {"query": "acp spec"}}),
            json!({"content": [
                {"type": "content", "content": {"type": "resource_link",
                    "uri": "https://agentclientprotocol.com/", "name": "ACP"}},
                {"type": "content", "content": {"type": "resource_link",
                    "uri": "https://github.com/agentclientprotocol", "name": "repo",
                    "title": "ACP on GitHub"}}]}),
        );
        assert_eq!(
            d,
            json!({"type": "search", "query": "acp spec", "tool_name": "web_search",
                "content": "https://agentclientprotocol.com/\nACP on GitHub",
                "web_results": [
                    {"title": "ACP", "url": "https://agentclientprotocol.com/"},
                    {"title": "ACP on GitHub", "url": "https://github.com/agentclientprotocol"}]})
        );
    }

    /// TS claude/agent.test.ts: "maps a WebSearch result from the structured Output on
    /// the SDK user message", as the native Claude client forwards it.
    #[test]
    fn claude_web_search_keeps_results_annotations_and_tool_name() {
        let d = completed_search(
            json!({"title": "WebSearch",
                "rawInput": {"query": "react native onLayout nativeEvent"}}),
            json!({"rawOutput": {"toolName": "web_search",
                "results": [{"title": "Improved width measurement",
                    "url": "https://example.com/onlayout"}],
                "annotations": ["Here's what the search found."]}}),
        );
        assert_eq!(
            d,
            json!({"type": "search", "query": "react native onLayout nativeEvent",
                "tool_name": "web_search", "web_results": [
                    {"title": "Improved width measurement", "url": "https://example.com/onlayout"}],
                "annotations": ["Here's what the search found."]})
        );
        let empty = completed_search(
            json!({"title": "WebSearch", "rawInput": {"query": "nothing"}}),
            json!({"rawOutput": {"toolName": "web_search"}}),
        );
        assert_eq!(
            empty,
            json!({"type": "search", "query": "nothing", "tool_name": "web_search"})
        );
    }

    /// TS: "keeps a file search as a plain search".
    #[test]
    fn file_search_stays_a_plain_search() {
        let d = completed_search(
            json!({"title": "Find a.ts", "rawInput": {"pattern": "*.ts"}}),
            json!({"content": [
                {"type": "content", "content": {"type": "resource_link",
                    "uri": "file:///repo/a.ts", "name": "a.ts"}},
                {"type": "content", "content": {"type": "text", "text": "a.ts:1"}}],
                "locations": [{"path": "/repo/a.ts"}]}),
        );
        assert_eq!(
            d,
            json!({"type": "search", "query": "*.ts", "tool_name": "search",
                "content": "file:///repo/a.ts\na.ts:1", "file_paths": ["/repo/a.ts"]})
        );
    }

    #[test]
    fn failed_calls_carry_an_error_message() {
        let data = tool_after(&[json!({"toolCallId": "c8", "sessionUpdate": "tool_call",
            "kind": "read", "status": "failed", "rawOutput": {"error": "ENOENT"}})]);
        assert_eq!(data["error"], "ENOENT");
        assert_eq!(
            data["output"],
            json!({"error": "ENOENT"}),
            "raw output kept"
        );
        assert_eq!(data["detail"], json!({"type": "read", "file_path": "c8"}));
        let bash = tool_after(&[
            json!({"toolCallId": "b", "sessionUpdate": "tool_call", "title": "npm test",
                "kind": "execute", "status": "pending", "rawInput": {"command": "npm test"}}),
            json!({"toolCallId": "b", "status": "failed", "rawOutput": "Exit code 1\nboom"}),
        ]);
        assert_eq!(bash["error"], "Exit code 1\nboom");
        assert_eq!(error_message(Some(&json!({"message": "bad"}))), "bad");
        assert_eq!(error_message(Some(&json!({"code": 3}))), "Tool call failed");
        assert_eq!(error_message(None), "Tool call failed");
        let ok = tool_after(&[json!({"toolCallId": "x", "sessionUpdate": "tool_call",
            "kind": "read", "status": "completed"})]);
        assert!(ok.get("error").is_none());
    }

    #[test]
    fn other_tools_without_text_stay_unknown() {
        let d = detail_of(&[
            json!({"toolCallId": "toolu_mcp", "sessionUpdate": "tool_call",
            "title": "paseo: list_agents", "kind": "other", "status": "pending", "rawInput": {"all": true}}),
        ]);
        assert_eq!(
            d,
            json!({"type": "unknown", "input": {"all": true}, "output": null})
        );
        let read = detail_of(&[
            json!({"toolCallId": "toolu_read", "sessionUpdate": "tool_call",
            "title": "Read src/a.ts (10 - 29)", "kind": "read", "status": "pending",
            "rawInput": {"file_path": "/p/src/a.ts", "offset": 10, "limit": 20},
            "locations": [{"path": "/p/src/a.ts", "line": 10}]}),
        ]);
        assert_eq!(
            read,
            json!({"type": "read", "file_path": "/p/src/a.ts", "offset": 10, "limit": 20})
        );
        let fetch = detail_of(&[
            json!({"toolCallId": "toolu_fetch", "sessionUpdate": "tool_call",
            "title": "Fetch https://example.com", "kind": "fetch", "status": "pending",
            "rawInput": {"url": "https://example.com", "prompt": "summarize"}}),
        ]);
        assert_eq!(
            fetch,
            json!({"type": "fetch", "url": "https://example.com", "prompt": "summarize"})
        );
    }

    #[test]
    fn plan_is_one_item_per_turn() {
        let mut tl = Timeline::new("a", 0);
        let e1 = tl.apply(
            &json!({"sessionUpdate": "plan", "entries": [{"content": "x", "status": "pending"}]}),
            Instant::now(),
        );
        let e2 = tl.apply(
            &json!({"sessionUpdate": "plan", "entries": [{"content": "x", "status": "completed"}]}),
            Instant::now(),
        );
        assert_eq!(e1[0].item.id, e2[0].item.id);
        assert_eq!(e2[0].item.data["entries"][0]["status"], "completed");
        assert_eq!(tl.end_turn().len(), 1);
        let e3 = tl.apply(
            &json!({"sessionUpdate": "plan", "entries": []}),
            Instant::now(),
        );
        assert_ne!(e3[0].item.id, e1[0].item.id);
    }

    #[test]
    fn content_blocks() {
        assert_eq!(
            content_text(&json!({"type": "image", "data": "x"})),
            "[image]"
        );
        assert_eq!(
            content_text(&json!({"type": "resource_link", "uri": "file:///a"})),
            "[file:///a]"
        );
        assert_eq!(content_text(&json!({"type": "weird"})), "");
    }
}
