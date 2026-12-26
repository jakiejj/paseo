//! A session's conversation from its transcript, as `session/load` replays it: port of
//! `ingestPersistedHistoryEntry` and `convertClaudeHistoryEntry` (agent.ts).

use super::super::history::Replay;
use super::super::notification::{self, Envelope};
use super::super::tool_detail::Detail;
use super::*;
use crate::sessions::user_prompt_text;
use paseo_provider::limit;

impl Timeline {
    /// The updates for one transcript record. A subagent's records, and the notifications that
    /// belong to one, are in its panel.
    pub(in crate::claude_native) fn replay(
        &mut self,
        entry: &Value,
        history: &Replay,
    ) -> Vec<Value> {
        if truthy(&entry["isSidechain"]) {
            return vec![];
        }
        let task = notification::from_history_record(entry).and_then(|e| e.tool_use_id);
        if task.is_some_and(|id| history.owns(&id)) {
            return vec![];
        }
        let plan = self.tasks.observe(entry).map(Item::Todo);
        let mut out = self.frames(plan.into_iter().collect());
        for item in self.history_items(entry) {
            let launch = match &item {
                Item::Tool(call) => history.launches.get(&call.call_id),
                _ => None,
            };
            let id = message_id(entry).filter(|_| {
                // An image in a tool result has no id.
                entry["type"] != "user" || matches!(item, Item::UserMessage(_))
            });
            let item = limited(item, id);
            let Some(mut update) = self.frame(item) else {
                continue;
            };
            // Port of `labelReplayedSubagentCard`: live, the task protocol names the card.
            if let Some(launch) = launch {
                let mut input = Map::new();
                for (key, value) in [
                    ("subagent_type", &launch.title),
                    ("description", &launch.description),
                ] {
                    if let Some(value) = value {
                        input.insert(key.into(), json!(value));
                    }
                }
                update["kind"] = json!("other");
                update["rawInput"] = Value::Object(input);
                if update["status"] != "failed"
                    && let Some(update) = update.as_object_mut()
                {
                    update.remove("rawOutput");
                }
            }
            out.push(update);
        }
        out
    }

    /// Port of `convertClaudeHistoryEntry` and its preamble. A compaction has no update.
    fn history_items(&mut self, entry: &Value) -> Vec<Item> {
        let kind = entry["type"].as_str().unwrap_or_default();
        if kind == "system" && entry["subtype"] == "compact_boundary" {
            return vec![];
        }
        if let Some(e) = notification::from_system_record(entry) {
            return vec![notice(&e)];
        }
        let results = content_has(entry, "tool_result");
        if truthy(&entry["isCompactSummary"])
            || (kind == "user" && is_synthetic_user_entry(entry) && !results)
        {
            return vec![];
        }
        // Port of `readSteeredPromptHistoryItem`: a message steered into a running turn has no
        // user entry. Other command modes carry task notifications.
        let attachment = &entry["attachment"];
        if kind == "attachment"
            && attachment["type"] == "queued_command"
            && attachment["commandMode"] == "prompt"
        {
            return user_text(&attachment["prompt"])
                .map(Item::UserMessage)
                .into_iter()
                .collect();
        }
        if let Some(text) = goal_acknowledgement(entry) {
            return vec![Item::Assistant(text)];
        }
        // Claude Code also journals each API request, whose message replays the system context.
        if kind != "user" && kind != "assistant" {
            return vec![];
        }
        let content = &entry["message"]["content"];
        if is_noise(content) {
            return vec![];
        }
        // `toolUseResult ?? tool_use_result`
        let structured = [&entry["toolUseResult"], &entry["tool_use_result"]]
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(&Value::Null);
        if kind == "user" {
            let id = entry["notificationId"].as_str();
            if let Some(e) = notification::from_user_content(content, entry["uuid"].as_str(), id) {
                return vec![notice(&e)];
            }
            let mut items: Vec<_> = user_text(content)
                .map(Item::UserMessage)
                .into_iter()
                .collect();
            let blocks = chunks(content);
            let at = structured_result_index(&blocks, structured);
            for (i, block) in blocks.iter().enumerate() {
                // The acknowledgement of a subagent handback is hidden (`mapBlocksToTimeline`).
                if self.handback(block, &mut items) {
                    continue;
                }
                if is_tool_result_kind(block["type"].as_str().unwrap_or_default()) {
                    let result = if at == Some(i) {
                        structured
                    } else {
                        &Value::Null
                    };
                    items.extend(self.tool_result(block, result));
                }
            }
            return items;
        }
        if let Some(text) = content.as_str() {
            return shown(text).into_iter().collect();
        }
        let mut items = vec![];
        for block in chunks(content) {
            match block["type"].as_str().unwrap_or_default() {
                "text" | "text_delta" => {
                    items.extend(shown(block["text"].as_str().unwrap_or_default()));
                }
                "thinking" | "thinking_delta" => {
                    let text = block["thinking"].as_str().filter(|t| !t.is_empty());
                    items.extend(text.map(|t| Item::Reasoning(t.into())));
                }
                _ => items.extend(self.block_items(std::slice::from_ref(&block))),
            }
        }
        items
    }
}

/// The id the worker's item carries beside its text, which counts towards the size limit.
fn message_id(entry: &Value) -> Option<&str> {
    match entry["type"].as_str()? {
        "attachment" => entry["attachment"]["source_uuid"].as_str().map(js_trim),
        "system" => entry["uuid"].as_str().map(js_trim),
        // Text beside a tool call has no id.
        "assistant"
            if chunks(&entry["message"]["content"]).iter().any(|b| {
                let kind = b["type"].as_str().unwrap_or_default();
                kind.to_lowercase().contains("tool")
            }) =>
        {
            None
        }
        _ => entry["uuid"].as_str(),
    }
    .filter(|t| !t.is_empty())
}

/// An item within the size limit: its longest strings are cut when it is over.
fn limited(item: Item, id: Option<&str>) -> Item {
    let text = |kind: &str, text: &str, id: Option<&str>| {
        let mut item = json!({"type": kind, "text": text});
        if let Some(id) = id {
            item["messageId"] = json!(id);
        }
        limit::limit(&item)?["text"].as_str().map(String::from)
    };
    match item {
        Item::Todo(_) => item,
        Item::UserMessage(t) => Item::UserMessage(text("user_message", &t, id).unwrap_or(t)),
        Item::Assistant(t) => Item::Assistant(text("assistant_message", &t, id).unwrap_or(t)),
        Item::Reasoning(t) => Item::Reasoning(text("reasoning", &t, None).unwrap_or(t)),
        Item::Tool(mut call) => {
            if let Some(cut) = limit::limit(&call.to_value()) {
                call.detail.replace_values(&cut["detail"]);
                call.error = cut["error"].clone();
            }
            Item::Tool(call)
        }
    }
}

/// Assistant text, unless it is a placeholder Claude Code wrote.
fn shown(text: &str) -> Option<Item> {
    (!text.is_empty() && !is_transcript_noise_text(text)).then(|| Item::Assistant(text.into()))
}

fn content_has(entry: &Value, kind: &str) -> bool {
    entry["message"]["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == kind))
}

/// Port of `normalizeHistoryBlocks`.
fn chunks(content: &Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"].is_string())
            .cloned()
            .collect(),
        block if block["type"].is_string() => vec![block.clone()],
        _ => vec![],
    }
}

/// `block.text`, else `block.input`: the first that is not blank, trimmed.
fn block_text(block: &Value) -> Option<&str> {
    [&block["text"], &block["input"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(js_trim)
        .find(|t| !t.is_empty())
}

/// Port of `isClaudeTranscriptNoiseContent`.
fn is_noise(content: &Value) -> bool {
    let parts: Vec<&str> = match content {
        Value::String(s) => Some(js_trim(s))
            .filter(|s| !s.is_empty())
            .into_iter()
            .collect(),
        Value::Array(blocks) => blocks.iter().filter_map(block_text).collect(),
        _ => vec![],
    };
    !parts.is_empty() && parts.iter().all(|p| is_transcript_noise_text(p))
}

/// Port of `extractUserMessageText`.
fn user_text(content: &Value) -> Option<String> {
    let read = |text: &str| {
        (!text.is_empty() && !is_transcript_noise_text(text))
            .then(|| user_prompt_text(text))
            .flatten()
    };
    let parts: Vec<String> = match content {
        Value::String(s) => return read(js_trim(s)),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(block_text)
            .filter_map(read)
            .collect(),
        _ => return None,
    };
    Some(js_trim(&parts.join("\n\n")).to_string()).filter(|t| !t.is_empty())
}

/// Port of `readGoalAcknowledgement`.
fn goal_acknowledgement(entry: &Value) -> Option<String> {
    if entry["type"] != "system"
        || entry["subtype"] != "local_command"
        || entry["commandRun"]["command"] != "goal"
    {
        return None;
    }
    let text = entry["content"]
        .as_str()?
        .strip_prefix("<local-command-stdout>")?
        .strip_suffix("</local-command-stdout>")?;
    // `Goal set: [\s\S]+`
    (text.len() > "Goal set: ".len() && text.starts_with("Goal set: "))
        .then(|| js_trim(text).to_string())
}

/// A task notification's row (`toTaskNotificationToolCall`).
pub(super) fn notice(e: &Envelope) -> Item {
    let row = notification::tool_call(e);
    let text = |v: &Value| v.as_str().map(String::from);
    Item::Tool(Box::new(ToolCall {
        call_id: text(&row["callId"]).unwrap_or_default(),
        name: "task_notification".into(),
        mcp: None,
        detail: Detail::PlainText {
            label: text(&row["detail"]["label"]).unwrap_or_default(),
            icon: Some("wrench"),
            text: text(&row["detail"]["text"]),
        },
        metadata: row["metadata"].as_object().cloned(),
        status: match row["status"].as_str() {
            Some("failed") => mapper::Status::Failed,
            Some("canceled") => mapper::Status::Canceled,
            _ => mapper::Status::Completed,
        },
        error: row["error"].clone(),
    }))
}
