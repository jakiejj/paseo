//! Port of `TimelineAssembler` (`providers/claude/agent.ts`): turns Claude's streamed content
//! blocks and their completed snapshots into assistant text and reasoning, once each.
//!
//! Text lengths are byte offsets here, not UTF-16 units: a block only grows by appending
//! or by a snapshot that extends its text, so the emitted prefix always ends on a character
//! boundary.

use serde_json::Value;

use super::noise::{INTERRUPT_TOOL_USE_PLACEHOLDER, is_transcript_noise_text};

/// A text fragment of one content block: assistant text, or reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Assistant,
    Reasoning,
}

#[derive(Debug, Clone)]
struct Fragment {
    kind: Kind,
    text: String,
    narration: bool,
}

#[derive(Debug, Clone)]
struct Block {
    kind: Kind,
    text: String,
    emitted: usize,
    snapshot_applied: bool,
}

#[derive(Debug, Default)]
struct MessageState {
    id: String,
    /// Insertion order is content order.
    blocks: Vec<(String, Block)>,
    open_stream_block_key: Option<String>,
    applied_snapshot_uuids: Vec<String>,
    synthetic_block_count: u64,
}

impl MessageState {
    fn block(&self, key: &str) -> Option<&Block> {
        self.blocks.iter().find(|(k, _)| k == key).map(|(_, b)| b)
    }

    fn block_mut(&mut self, key: &str) -> Option<&mut Block> {
        self.blocks
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, b)| b)
    }

    fn add_block(&mut self, key: String, kind: Kind) {
        self.blocks.push((
            key,
            Block {
                kind,
                text: String::new(),
                emitted: 0,
                snapshot_applied: false,
            },
        ));
    }
}

/// An item the assembler emits: assistant text or reasoning, with the message it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Item {
    Assistant { text: String, message_id: String },
    Reasoning { text: String },
}

#[derive(Debug, Default)]
pub(super) struct Assembler {
    messages: Vec<MessageState>,
    finalized: Vec<String>,
    active_by_run: Vec<(String, String)>,
    synthetic_counter: u64,
}

impl Assembler {
    /// Port of `consume`: the items one SDK message adds. `run_id` is the turn it belongs to.
    pub(super) fn consume(
        &mut self,
        message: &Value,
        run_id: Option<&str>,
        hint: Option<&str>,
    ) -> Vec<Item> {
        match message["type"].as_str() {
            Some("assistant") => self.consume_assistant(message, run_id, hint),
            Some("stream_event") => self.consume_stream_event(message, run_id, hint),
            _ => vec![],
        }
    }

    /// Port of `finishRun`: the run's open message, flushed when the turn ends.
    pub(super) fn finish_run(&mut self, run_id: &str) -> Vec<Item> {
        match self.active_message(run_id) {
            Some(id) => self.finalize(&id, Some(run_id)),
            None => vec![],
        }
    }

    fn consume_assistant(
        &mut self,
        message: &Value,
        run_id: Option<&str>,
        hint: Option<&str>,
    ) -> Vec<Item> {
        let id = read_message_id_from_assistant(message)
            .or_else(|| hint.map(String::from))
            .or_else(|| self.resolve_message_id(run_id, true, None));
        let Some(id) = id else {
            return vec![];
        };
        if self.finalized.contains(&id) {
            return vec![];
        }
        let index = self.ensure_message(&id, run_id);
        if let Some(uuid) = read_trimmed_string(&message["uuid"]) {
            let state = &mut self.messages[index];
            if state.applied_snapshot_uuids.contains(&uuid) {
                return vec![];
            }
            state.applied_snapshot_uuids.push(uuid);
        }
        let narration: Vec<usize> = message["narration_block_indexes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_u64().map(|n| n as usize))
            .collect();
        let fragments = extract_fragments(&message["message"]["content"], &narration);
        self.apply_block_snapshots(index, fragments)
    }

    fn consume_stream_event(
        &mut self,
        message: &Value,
        run_id: Option<&str>,
        hint: Option<&str>,
    ) -> Vec<Item> {
        let event = &message["event"];
        let event_type = read_trimmed_string(&event["type"]).unwrap_or_default();
        let stream_id = read_message_id_from_stream_event(event).or_else(|| hint.map(String::from));
        match event_type.as_str() {
            "message_start" => {
                if let Some(id) = self.resolve_message_id(run_id, true, stream_id) {
                    self.ensure_message(&id, run_id);
                }
                vec![]
            }
            "message_stop" => match self.resolve_message_id(run_id, false, stream_id) {
                Some(id) => self.finalize(&id, run_id),
                None => vec![],
            },
            "content_block_start" => {
                self.consume_delta(&event["content_block"], &event["index"], run_id, stream_id)
            }
            "content_block_delta" => {
                self.consume_delta(&event["delta"], &event["index"], run_id, stream_id)
            }
            "content_block_stop" => {
                if let Some(id) = self.resolve_message_id(run_id, false, stream_id)
                    && let Some(index) = self.messages.iter().position(|m| m.id == id)
                {
                    self.messages[index].open_stream_block_key = None;
                }
                vec![]
            }
            _ => vec![],
        }
    }

    fn consume_delta(
        &mut self,
        content: &Value,
        block_index: &Value,
        run_id: Option<&str>,
        hint: Option<String>,
    ) -> Vec<Item> {
        let fragments = extract_fragments(content, &[]);
        if fragments.is_empty() {
            return vec![];
        }
        let Some(id) = self.resolve_message_id(run_id, true, hint) else {
            return vec![];
        };
        let index = self.ensure_message(&id, run_id);
        for fragment in fragments {
            let key = self.resolve_stream_block_key(index, block_index, fragment.kind);
            let state = &mut self.messages[index];
            state.open_stream_block_key = Some(key.clone());
            if state.block(&key).is_none() {
                state.add_block(key.clone(), fragment.kind);
            }
            if let Some(block) = state.block_mut(&key) {
                block.text.push_str(&fragment.text);
            }
        }
        self.emit_new_content(index, false)
    }

    fn resolve_stream_block_key(
        &mut self,
        index: usize,
        block_index: &Value,
        kind: Kind,
    ) -> String {
        if let Some(n) = block_index.as_f64() {
            return format!("stream:{}", index_text(n));
        }
        let state = &mut self.messages[index];
        if let Some(open) = state.open_stream_block_key.clone()
            && state.block(&open).is_some_and(|b| b.kind == kind)
        {
            return open;
        }
        state.synthetic_block_count += 1;
        format!("stream:unindexed:{}", state.synthetic_block_count)
    }

    fn apply_block_snapshots(&mut self, index: usize, fragments: Vec<Fragment>) -> Vec<Item> {
        for fragment in fragments {
            let state = &mut self.messages[index];
            let matched = state
                .blocks
                .iter()
                .find(|(_, b)| b.kind == fragment.kind && !b.snapshot_applied)
                .map(|(k, _)| k.clone());
            let Some(key) = matched else {
                state.synthetic_block_count += 1;
                let key = format!("snapshot:{}", state.synthetic_block_count);
                state.add_block(key.clone(), fragment.kind);
                if let Some(block) = state.block_mut(&key) {
                    block.kind = if fragment.narration {
                        Kind::Assistant
                    } else {
                        fragment.kind
                    };
                    block.text = fragment.text.clone();
                    block.snapshot_applied = true;
                }
                continue;
            };
            if let Some(block) = state.block_mut(&key) {
                block.snapshot_applied = true;
                if fragment.narration {
                    block.kind = Kind::Assistant;
                }
            }
            if state.open_stream_block_key.as_deref() == Some(key.as_str()) {
                state.open_stream_block_key = None;
            }
            if let Some(block) = state.block_mut(&key)
                && (block.emitted == 0 || fragment.text.starts_with(&block.text))
            {
                block.text = fragment.text;
            }
        }
        self.emit_new_content(index, false)
    }

    fn finalize(&mut self, id: &str, run_id: Option<&str>) -> Vec<Item> {
        let Some(index) = self.messages.iter().position(|m| m.id == id) else {
            return vec![];
        };
        let items = self.emit_new_content(index, true);
        if let Some(run) = run_id
            && self.active_message(run).as_deref() == Some(id)
        {
            self.active_by_run.retain(|(r, _)| r != run);
        }
        if !self.finalized.iter().any(|f| f == id) {
            self.finalized.push(id.to_string());
        }
        self.messages.remove(index);
        items
    }

    /// Port of `emitNewContent`: the text each block has gained since it last emitted.
    fn emit_new_content(&mut self, index: usize, finalizing: bool) -> Vec<Item> {
        let state = &mut self.messages[index];
        let id = state.id.clone();
        let mut items = vec![];
        for (_, block) in state.blocks.iter_mut() {
            // Thinking waits for its completed snapshot, so a progress update never shows as reasoning.
            if block.kind == Kind::Reasoning && !block.snapshot_applied && !finalizing {
                continue;
            }
            let next = block.text[block.emitted..].to_string();
            if next.is_empty() {
                continue;
            }
            if block.kind == Kind::Reasoning {
                block.emitted = block.text.len();
                items.push(Item::Reasoning { text: next });
                continue;
            }
            if next == INTERRUPT_TOOL_USE_PLACEHOLDER || is_transcript_noise_text(&next) {
                continue;
            }
            block.emitted = block.text.len();
            items.push(Item::Assistant {
                text: next,
                message_id: id.clone(),
            });
        }
        items
    }

    fn ensure_message(&mut self, id: &str, run_id: Option<&str>) -> usize {
        let index = match self.messages.iter().position(|m| m.id == id) {
            Some(index) => index,
            None => {
                self.messages.push(MessageState {
                    id: id.to_string(),
                    ..MessageState::default()
                });
                self.messages.len() - 1
            }
        };
        if let Some(run) = run_id {
            self.set_active(run, id);
        }
        index
    }

    fn active_message(&self, run_id: &str) -> Option<String> {
        self.active_by_run
            .iter()
            .find(|(r, _)| r == run_id)
            .map(|(_, m)| m.clone())
    }

    fn set_active(&mut self, run_id: &str, message_id: &str) {
        match self.active_by_run.iter_mut().find(|(r, _)| r == run_id) {
            Some(entry) => entry.1 = message_id.to_string(),
            None => self
                .active_by_run
                .push((run_id.to_string(), message_id.to_string())),
        }
    }

    /// Port of `resolveMessageId`.
    fn resolve_message_id(
        &mut self,
        run_id: Option<&str>,
        create: bool,
        message_id: Option<String>,
    ) -> Option<String> {
        if let Some(id) = message_id {
            return Some(id);
        }
        if let Some(run) = run_id
            && let Some(active) = self.active_message(run)
        {
            return Some(active);
        }
        if !create {
            return None;
        }
        self.synthetic_counter += 1;
        let synthetic = format!("synthetic-message-{}", self.synthetic_counter);
        if let Some(run) = run_id {
            self.set_active(run, &synthetic);
        }
        Some(synthetic)
    }
}

/// A block index as JS prints it in a key: integers without a fraction.
fn index_text(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `readTrimmedString`: a string, trimmed, when non-empty.
fn read_trimmed_string(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let trimmed = super::super::tool_detail::utils::js_trim(text);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `readMessageIdFromAssistantMessage`: `message_id`, else the message's own `id`.
fn read_message_id_from_assistant(message: &Value) -> Option<String> {
    read_trimmed_string(&message["message_id"])
        .or_else(|| read_trimmed_string(&message["message"]["id"]))
}

/// `readMessageIdFromStreamEvent`: `message_id`, else the event's message `id`.
fn read_message_id_from_stream_event(event: &Value) -> Option<String> {
    read_trimmed_string(&event["message_id"])
        .or_else(|| read_trimmed_string(&event["message"]["id"]))
}

/// Port of `extractFragments`: the non-empty text and thinking blocks, in order.
fn extract_fragments(content: &Value, narration: &[usize]) -> Vec<Fragment> {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return vec![];
        }
        return vec![Fragment {
            kind: Kind::Assistant,
            text: text.to_string(),
            narration: false,
        }];
    }
    let blocks: Vec<&Value> = match content.as_array() {
        Some(items) => items.iter().collect(),
        None => vec![content],
    };
    let mut fragments = vec![];
    for (index, block) in blocks.into_iter().enumerate() {
        if !is_content_chunk(block) {
            continue;
        }
        let kind = block["type"].as_str().unwrap_or_default();
        if (kind == "text" || kind == "text_delta")
            && let Some(text) = block["text"].as_str().filter(|t| !t.is_empty())
        {
            fragments.push(Fragment {
                kind: Kind::Assistant,
                text: text.to_string(),
                narration: false,
            });
        }
        if (kind == "thinking" || kind == "thinking_delta")
            && let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty())
        {
            fragments.push(Fragment {
                kind: Kind::Reasoning,
                text: text.to_string(),
                narration: narration.contains(&index),
            });
        }
    }
    fragments
}

/// `isClaudeContentChunk`: an object whose `type` is a string.
pub(super) fn is_content_chunk(value: &Value) -> bool {
    value.is_object() && value["type"].is_string()
}
