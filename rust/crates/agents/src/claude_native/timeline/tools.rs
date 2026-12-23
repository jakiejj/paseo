//! Port of the tool-call half of `ClaudeAgentSession` (`providers/claude/agent.ts`): the
//! tool-use cache, the running and settled tool calls it makes, the output each settled call
//! carries, and the image blocks split out of a result.

use serde_json::{Map, Value, json};

use super::super::tool_detail::utils::js_trim;
use super::super::tool_mapper::{self as mapper, Params, ToolCall};

/// One tool use the stream announced and no result has settled yet (`ToolUseCacheEntry`).
#[derive(Debug, Clone, Default)]
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) server: String,
    pub(super) started: bool,
    /// The arguments the call has so far, as an object.
    pub(super) input: Option<Value>,
    /// The files its arguments name (`entry.files`), for a result without a structured output.
    pub(super) files: Vec<(String, String)>,
}

/// Tool uses by id, in the order they were announced, plus the stream's index → id map and the
/// partial JSON each tool's input has streamed so far.
#[derive(Debug, Default)]
pub(super) struct Cache {
    pub(super) entries: Vec<Entry>,
    pub(super) index_to_id: Vec<(u64, String)>,
    pub(super) input_buffers: Vec<(String, String)>,
}

impl Cache {
    fn position(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    pub(super) fn get(&self, id: &str) -> Option<&Entry> {
        self.position(id).map(|i| &self.entries[i])
    }

    fn remove(&mut self, id: &str) {
        if let Some(i) = self.position(id) {
            self.entries.remove(i);
        }
    }
}

/// `isMetadata`: a non-null object, arrays included.
fn is_metadata(value: &Value) -> bool {
    value.is_object()
}

/// `readTrimmedString`-free string check used by the tool fields: a string, non-empty.
fn non_empty_str(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

/// Port of `createDefaultToolUseCacheEntry`.
fn default_entry(id: &str, block: &Value) -> Entry {
    let name = non_empty_str(&block["name"]).unwrap_or("tool").to_string();
    let server = non_empty_str(&block["server"])
        .or_else(|| non_empty_str(&block["name"]))
        .unwrap_or("tool")
        .to_string();
    Entry {
        id: id.to_string(),
        name,
        server,
        ..Entry::default()
    }
}

/// Port of `upsertToolUseEntry`: returns the cache index of the block's entry, if it has an id.
fn upsert(cache: &mut Cache, block: &Value) -> Option<usize> {
    let id = non_empty_str(&block["id"])?.to_string();
    let index = match cache.position(&id) {
        Some(index) => index,
        None => {
            cache.entries.push(default_entry(&id, block));
            cache.entries.len() - 1
        }
    };
    let entry = &mut cache.entries[index];
    if let Some(name) = non_empty_str(&block["name"]) {
        entry.name = name.to_string();
    }
    if let Some(server) = non_empty_str(&block["server"]) {
        entry.server = server.to_string();
    } else if entry.server.is_empty() {
        entry.server = entry.name.clone();
    }
    let streams_input = matches!(
        block["type"].as_str(),
        Some("tool_use" | "mcp_tool_use" | "server_tool_use")
    );
    if streams_input && is_metadata(&block["input"]) {
        apply_tool_input(entry, block["input"].clone());
    }
    Some(index)
}

/// Port of `applyToolInput`: the arguments, and the files they name.
fn apply_tool_input(entry: &mut Entry, input: Value) {
    entry.files = if is_command_tool(&entry.name, &input) {
        vec![]
    } else {
        extract_file_changes(&input).unwrap_or_default()
    };
    entry.input = Some(input);
}

/// Port of `isCommandTool`.
fn is_command_tool(name: &str, input: &Value) -> bool {
    let lower = name.to_lowercase();
    ["bash", "shell", "terminal", "command"]
        .iter()
        .any(|word| lower.contains(word))
        || input["command"].is_string()
        || input["command"].is_array()
}

/// Port of `extractFileChanges`.
fn extract_file_changes(input: &Value) -> Option<Vec<(String, String)>> {
    if let Some(file) = non_empty_str(&input["file_path"]) {
        return Some(vec![(relativize(file), detect_file_kind(file))]);
    }
    if let Some(patch) = non_empty_str(&input["patch"]) {
        let files = parse_patch_file_list(patch);
        if !files.is_empty() {
            return Some(
                files
                    .into_iter()
                    .map(|(kind, path)| (relativize(&path), kind))
                    .collect(),
            );
        }
    }
    if let Some(items) = input["files"].as_array() {
        let files: Vec<(String, String)> = items
            .iter()
            .filter_map(non_empty_str)
            .map(|file| (relativize(file), detect_file_kind(file)))
            .collect();
        if !files.is_empty() {
            return Some(files);
        }
    }
    None
}

/// Port of `detectFileKind` for a live session: an existing file was updated, else added.
fn detect_file_kind(path: &str) -> String {
    if std::path::Path::new(path).exists() {
        "update".into()
    } else {
        "add".into()
    }
}

/// Port of `relativizePath` with no session cwd: paths are kept as given.
fn relativize(target: &str) -> String {
    target.to_string()
}

/// Port of `parsePatchFileList`.
fn parse_patch_file_list(patch: &str) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = vec![];
    for line in patch.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = js_trim(line);
        let parsed = [
            ("*** Add File:", "add"),
            ("*** Delete File:", "delete"),
            ("*** Update File:", "update"),
        ]
        .iter()
        .find_map(|(prefix, kind)| {
            trimmed
                .strip_prefix(prefix)
                .map(|rest| (kind.to_string(), js_trim(rest).to_string()))
        });
        if let Some((kind, path)) = parsed
            && !path.is_empty()
            && !files.iter().any(|(k, p)| *k == kind && *p == path)
        {
            files.push((kind, path));
        }
    }
    files
}

/// Port of `ClaudeAgentSession.handleToolUseStart`: the running call, once per tool use.
pub(super) fn handle_tool_use_start(
    cache: &mut Cache,
    block: &Value,
    server_names: &[String],
) -> Option<ToolCall> {
    let index = upsert(cache, block)?;
    let entry = &mut cache.entries[index];
    if entry.started {
        return None;
    }
    entry.started = true;
    let input = entry
        .input
        .clone()
        .or_else(|| is_metadata(&block["input"]).then_some(block["input"].clone()))
        .unwrap_or(Value::Null);
    mapper::map_running(&Params {
        call_id: Some(&entry.id),
        name: &entry.name,
        input: &input,
        output: &Value::Null,
        tool_use_result: &Value::Null,
        mcp_server_names: server_names,
    })
}

/// Port of `handleToolInputDelta` after the partial JSON is read: the running call as the
/// arguments stream in. `None` when nothing changed.
pub(super) fn handle_tool_input_delta(
    cache: &mut Cache,
    tool_id: &str,
    parsed: &Value,
    complete: bool,
    server_names: &[String],
) -> Option<ToolCall> {
    let entry = cache.entries.iter_mut().find(|e| e.id == tool_id)?;
    let normalized = parsed.clone();
    if !complete && normalized.as_object().is_some_and(Map::is_empty) {
        return None;
    }
    if are_tool_inputs_equal(entry.input.as_ref(), &normalized) {
        return None;
    }
    apply_tool_input(entry, normalized.clone());
    mapper::map_running(&Params {
        call_id: Some(tool_id),
        name: &entry.name,
        input: &normalized,
        output: &Value::Null,
        tool_use_result: &Value::Null,
        mcp_server_names: server_names,
    })
}

/// Port of `areToolInputsEqual`: same keys, and each value `===` the other. Objects and arrays
/// never compare equal (they are new values each time).
fn are_tool_inputs_equal(left: Option<&Value>, right: &Value) -> bool {
    let (Some(left), Some(right)) = (left.and_then(Value::as_object), right.as_object()) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    right.iter().all(|(key, value)| {
        left.get(key)
            .is_some_and(|l| !l.is_object() && !l.is_array() && l == value)
    })
}

/// Port of `flushPendingToolCalls`: every started call is cancelled, in announcement order.
pub(super) fn flush_pending(cache: &mut Cache, server_names: &[String]) -> Vec<ToolCall> {
    let calls = cache
        .entries
        .iter()
        .filter(|e| e.started)
        .filter_map(|entry| {
            let input = entry.input.clone().unwrap_or(Value::Null);
            mapper::map_canceled(&Params {
                call_id: Some(&entry.id),
                name: &entry.name,
                input: &input,
                output: &Value::Null,
                tool_use_result: &Value::Null,
                mcp_server_names: server_names,
            })
        })
        .collect();
    cache.entries.clear();
    calls
}

/// An image a tool result carried, as Claude sent it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ImageOut {
    pub(super) data: String,
    pub(super) mime_type: Option<String>,
}

/// Port of `handleToolResult`'s settled call. `tool_use_result` is the structured result the
/// message carried, when this block is its only tool result.
pub(super) fn handle_tool_result(
    cache: &mut Cache,
    block: &Value,
    tool_use_result: &Value,
    server_names: &[String],
) -> (Option<ToolCall>, Vec<ImageOut>) {
    let entry = block["tool_use_id"]
        .as_str()
        .and_then(|id| cache.get(id))
        .cloned();
    let block_tool_name = non_empty_or_any_str(&block["tool_name"]);
    let tool_name = entry
        .as_ref()
        .map(|e| e.name.clone())
        .or(block_tool_name)
        .unwrap_or_else(|| "tool".into());
    let call_id = match non_empty_str(&block["tool_use_id"]) {
        Some(id) => Some(id.to_string()),
        None => entry.as_ref().map(|e| e.id.clone()),
    };
    let normalized = normalize_advisor_block(block);
    let (images, text) = split_images(&normalized["content"]);
    let output = build_tool_output(&text, &normalized, entry.as_ref());
    let is_error = truthy(&normalized["is_error"]);
    let input = entry
        .as_ref()
        .and_then(|e| e.input.clone())
        .unwrap_or(Value::Null);
    let output = output.unwrap_or(Value::Null);
    let params = Params {
        call_id: call_id.as_deref(),
        name: &tool_name,
        input: &input,
        output: &output,
        tool_use_result,
        mcp_server_names: server_names,
    };
    let settled = if is_error {
        let mut error = normalized.as_object().cloned().unwrap_or_default();
        error.insert("content".into(), text.clone());
        mapper::map_failed(&params, &Value::Object(error))
    } else {
        mapper::map_completed(&params)
    };
    if let Some(id) = block["tool_use_id"].as_str() {
        cache.remove(id);
    }
    let images = images
        .into_iter()
        .map(|(data, mime_type)| ImageOut { data, mime_type })
        .collect();
    (settled, images)
}

/// `name` or any non-empty string, as `blockToolName` reads it.
fn non_empty_or_any_str(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

/// JS truthiness of a JSON value.
pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// Port of `normalizeClaudeAdvisorToolResultBlock`.
fn normalize_advisor_block(block: &Value) -> Value {
    if block["type"] != "advisor_tool_result" {
        return block.clone();
    }
    let Some(record) = block["content"].as_object() else {
        return block.clone();
    };
    let mut out = block.as_object().cloned().unwrap_or_default();
    match record.get("type").and_then(Value::as_str) {
        Some("advisor_redacted_result") => {
            out.insert("content".into(), json!(""));
        }
        Some("advisor_result") => match record.get("text").and_then(Value::as_str) {
            Some(text) => {
                out.insert("content".into(), json!(text));
            }
            None => return block.clone(),
        },
        Some("advisor_tool_result_error") => {
            out.insert("is_error".into(), json!(true));
        }
        _ => return block.clone(),
    }
    Value::Object(out)
}

/// Port of `splitClaudeToolResultImages`: the image blocks, and the content with each replaced
/// by a `[image]` text block.
fn split_images(content: &Value) -> (Vec<(String, Option<String>)>, Value) {
    let Some(blocks) = content.as_array() else {
        return (vec![], content.clone());
    };
    let mut images = vec![];
    let text = blocks
        .iter()
        .map(|block| {
            if let Some(image) = base64_image(block) {
                images.push(image);
                json!({"type": "text", "text": "[image]"})
            } else {
                block.clone()
            }
        })
        .collect();
    (images, Value::Array(text))
}

/// Port of `toBase64ImageOutput`.
fn base64_image(block: &Value) -> Option<(String, Option<String>)> {
    if block["type"] != "image" {
        return None;
    }
    let source = block["source"].as_object()?;
    if source.get("type")? != "base64" {
        return None;
    }
    let data = source.get("data")?.as_str()?.to_string();
    let mime = source
        .get("media_type")
        .and_then(Value::as_str)
        .map(String::from);
    Some((data, mime))
}

/// Port of `coerceToolResultContentToString`.
pub(super) fn coerce_to_string(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(blocks) = content.as_array()
        && blocks.iter().all(is_text_block)
    {
        return blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<String>();
    }
    deterministic_string(content)
}

/// `isToolResultTextBlock`.
fn is_text_block(value: &Value) -> bool {
    value["type"] == "text" && value["text"].is_string()
}

/// Port of `deterministicStringify`: JSON with object keys in JS sort order.
fn deterministic_string(value: &Value) -> String {
    let normalized = normalize_for_deterministic(value);
    match normalized {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

/// Port of `normalizeForDeterministicString`: sorted keys; `undefined` cannot occur in JSON.
fn normalize_for_deterministic(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.iter().map(normalize_for_deterministic).collect())
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            // JS sorts keys by UTF-16 code units, not by UTF-8 bytes.
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), normalize_for_deterministic(&map[key]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Port of `buildToolOutput`: the structured output of a settled call, or the plain text.
fn build_tool_output(content: &Value, block: &Value, entry: Option<&Entry>) -> Option<Value> {
    if truthy(&block["is_error"]) {
        return None;
    }
    let server = entry
        .map(|e| e.server.clone())
        .or_else(|| non_empty_or_any_str(&block["server"]))
        .unwrap_or_else(|| "tool".into());
    let tool = entry
        .map(|e| e.name.clone())
        .or_else(|| non_empty_or_any_str(&block["tool_name"]))
        .unwrap_or_else(|| "tool".into());
    let coerced = coerce_to_string(content);
    let input = entry.and_then(|e| e.input.as_ref());
    if let Some(structured) = build_structured_tool_result(&server, &tool, &coerced, input) {
        return Some(structured);
    }
    let mut result = Map::new();
    if !coerced.is_empty() {
        let output = serde_json::from_str::<Value>(&coerced).unwrap_or_else(|_| json!(coerced));
        result.insert("output".into(), output);
    }
    if let Some(entry) = entry
        && !entry.files.is_empty()
    {
        let files: Vec<Value> = entry
            .files
            .iter()
            .map(|(kind, path)| json!({"path": path, "kind": kind}))
            .collect();
        result.insert("files".into(), Value::Array(files));
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

/// Port of `buildStructuredToolResult`.
fn build_structured_tool_result(
    server: &str,
    tool: &str,
    output: &str,
    input: Option<&Value>,
) -> Option<Value> {
    let server = server.to_lowercase();
    let tool = tool.to_lowercase();
    if is_command_execution_tool(&server, &tool, input) {
        let command = input
            .and_then(extract_command_text)
            .unwrap_or_else(|| "command".into());
        let mut o = Map::new();
        o.insert("type".into(), json!("command"));
        o.insert("command".into(), json!(command));
        o.insert("output".into(), json!(output));
        if let Some(cwd) = input.and_then(|i| i["cwd"].as_str()) {
            o.insert("cwd".into(), json!(cwd));
        }
        return Some(Value::Object(o));
    }
    let file_path = input.and_then(|i| i["file_path"].as_str());
    if is_file_write_tool(&tool)
        && let Some(file_path) = file_path
    {
        let new_content = input.and_then(|i| i["content"].as_str()).unwrap_or(output);
        return Some(
            json!({"type": "file_write", "filePath": file_path, "oldContent": "", "newContent": new_content}),
        );
    }
    if is_file_edit_tool(&tool)
        && let (Some(file_path), Some(input)) = (file_path, input)
    {
        let mut o = Map::new();
        o.insert("type".into(), json!("file_edit"));
        o.insert("filePath".into(), json!(file_path));
        if let Some(diff) = first_string_field(input, "patch", "diff") {
            o.insert("diff".into(), json!(diff));
        }
        if let Some(old) = first_string_field(input, "old_str", "old_string") {
            o.insert("oldContent".into(), json!(old));
        }
        if let Some(new) = first_string_field(input, "new_str", "new_string") {
            o.insert("newContent".into(), json!(new));
        }
        return Some(Value::Object(o));
    }
    if is_file_read_tool(&tool)
        && let Some(file_path) = file_path
    {
        return Some(json!({"type": "file_read", "filePath": file_path, "content": output}));
    }
    None
}

fn first_string_field(input: &Value, primary: &str, secondary: &str) -> Option<String> {
    input[primary]
        .as_str()
        .or_else(|| input[secondary].as_str())
        .map(String::from)
}

fn is_command_execution_tool(server: &str, tool: &str, input: Option<&Value>) -> bool {
    let words = ["bash", "shell", "command"];
    if words.iter().any(|w| server.contains(w)) || words.iter().any(|w| tool.contains(w)) {
        return true;
    }
    input.is_some_and(|i| i["command"].is_string() || i["command"].is_array())
}

fn is_file_write_tool(tool: &str) -> bool {
    tool.contains("write") || tool == "write_file" || tool == "create_file"
}

fn is_file_edit_tool(tool: &str) -> bool {
    tool.contains("edit") || tool.contains("patch") || tool == "apply_patch" || tool == "apply_diff"
}

fn is_file_read_tool(tool: &str) -> bool {
    tool.contains("read") || tool == "read_file" || tool == "view_file"
}

/// Port of `extractCommandText`.
fn extract_command_text(input: &Value) -> Option<String> {
    if let Some(command) = non_empty_str(&input["command"]) {
        return Some(command.to_string());
    }
    if let Some(items) = input["command"].as_array() {
        let tokens: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
        if !tokens.is_empty() {
            return Some(tokens.join(" "));
        }
    }
    non_empty_str(&input["description"]).map(String::from)
}
