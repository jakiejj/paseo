//! Port of `tool-call-detail-primitives.ts`: the zod input and output schemas of each tool
//! branch, and the `to*ToolDetail` mappers. Each schema returns `Err(())` where zod's
//! `safeParse` would fail, and the caller then falls back the way the TS does.

use serde_json::{Map, Value};

use super::utils::{
    chunk_text, extract_codex_shell_output, js_len, js_trim, non_empty,
    strip_read_line_number_gutter, truncate_diff_text,
};
use super::{Detail, SearchFields};

type Obj = Map<String, Value>;

/// `z.nullable(schema)`: `null` passes as `None`; anything else must pass the schema.
pub(super) fn nullable<T>(
    v: &Value,
    schema: impl Fn(&Value) -> Result<T, ()>,
) -> Result<Option<T>, ()> {
    if v.is_null() {
        return Ok(None);
    }
    schema(v).map(Some)
}

fn object(v: &Value) -> Option<&Obj> {
    v.as_object()
}

/// `z.string().optional()` on a key: absent passes, a string passes, anything else fails.
fn opt_string(o: &Obj, key: &str) -> Result<Option<String>, ()> {
    match o.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

/// `z.number().finite().optional()` on a key.
fn opt_number(o: &Obj, key: &str) -> Result<Option<f64>, ()> {
    match o.get(key) {
        None => Ok(None),
        Some(v) => v.as_f64().filter(|n| n.is_finite()).map(Some).ok_or(()),
    }
}

/// `z.number().int().nonnegative()`.
fn int_nonneg(v: &Value) -> Result<f64, ()> {
    let n = v.as_f64().ok_or(())?;
    (n.is_finite() && n.fract() == 0.0 && n >= 0.0)
        .then_some(n)
        .ok_or(())
}

fn req_string(o: &Obj, key: &str) -> Result<String, ()> {
    o.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or(())
}

/// The first of several strings that is non-empty (`firstNonEmptyString`).
fn first_non_empty<'a>(values: &[Option<&'a Value>]) -> Option<&'a str> {
    values.iter().find_map(|v| non_empty(*v))
}

// ---- path inputs (`ToolPathInputSchema`) --------------------------------------------------

/// `z.union([{path}, {file_path}, {filePath}])`, each string and passthrough.
fn path_input(o: &Obj) -> Result<String, ()> {
    for key in ["path", "file_path", "filePath"] {
        if let Some(Value::String(s)) = o.get(key) {
            return Ok(s.clone());
        }
    }
    Err(())
}

// ---- shell (`ToolShellInputSchema`, `ToolShellOutputSchema`) ------------------------------

pub(super) struct ShellIn {
    pub(super) command: Option<String>,
    pub(super) cwd: Option<String>,
}

/// `CommandValueSchema`: a string, or an array of strings.
fn command_value(v: &Value) -> Result<Value, ()> {
    match v {
        Value::String(_) => Ok(v.clone()),
        Value::Array(items) if items.iter().all(Value::is_string) => Ok(v.clone()),
        _ => Err(()),
    }
}

pub(super) fn shell_input(v: &Value) -> Result<ShellIn, ()> {
    let o = object(v).ok_or(())?;
    // The first variant reads `command`, the second `cmd`; `"command" in value` picks one.
    let value = if o.contains_key("command") {
        command_value(o.get("command").ok_or(())?)?
    } else {
        command_value(o.get("cmd").ok_or(())?)?
    };
    let cwd_value = opt_string(o, "cwd")?;
    let directory = opt_string(o, "directory")?;
    let command = match &value {
        Value::String(s) => non_empty_owned(s),
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(Value::as_str)
                .map(js_trim)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            non_empty_owned(&joined)
        }
        _ => None,
    };
    Ok(ShellIn {
        command,
        cwd: cwd_value
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(directory.as_deref().filter(|s| !s.is_empty()))
            .map(String::from),
    })
}

fn non_empty_owned(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

pub(super) struct ShellOut {
    pub(super) command: Option<String>,
    pub(super) output: Option<String>,
    pub(super) exit_code: Option<f64>,
}

/// The `exitCode` / `exit_code` / `metadata` reads of `resolveShellOutputExitCode`.
fn exit_code_number(v: Option<&Value>) -> Result<Option<f64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(n) => n.as_f64().filter(|x| x.is_finite()).map(Some).ok_or(()),
    }
}

pub(super) fn shell_output(v: &Value) -> Result<ShellOut, ()> {
    if let Some(text) = v.as_str() {
        return Ok(ShellOut {
            command: None,
            output: extract_codex_shell_output(Some(text)),
            exit_code: None,
        });
    }
    let o = object(v).ok_or(())?;
    for key in [
        "command",
        "output",
        "text",
        "content",
        "aggregated_output",
        "aggregatedOutput",
    ] {
        opt_string(o, key)?;
    }
    exit_code_number(o.get("exitCode"))?;
    exit_code_number(o.get("exit_code"))?;
    let metadata = match o.get("metadata") {
        None => None,
        Some(m) => Some(object(m).ok_or(())?),
    };
    if let Some(m) = metadata {
        exit_code_number(m.get("exitCode"))?;
        exit_code_number(m.get("exit_code"))?;
    }
    let structured = nested_text(o, "structuredContent")?;
    let structured_snake = nested_text(o, "structured_content")?;
    let result = nested_text(o, "result")?;
    let result_command = match o.get("result").and_then(Value::as_object) {
        Some(r) => non_empty(r.get("command")).map(String::from),
        None => None,
    };
    if let Some(r) = o.get("result").and_then(Value::as_object) {
        opt_string(r, "command")?;
    }
    let raw = first_non_empty(&[
        o.get("output"),
        o.get("text"),
        o.get("content"),
        o.get("aggregated_output"),
        o.get("aggregatedOutput"),
        structured.output.as_ref(),
        structured.text.as_ref(),
        structured.content.as_ref(),
        structured_snake.output.as_ref(),
        structured_snake.text.as_ref(),
        structured_snake.content.as_ref(),
        result.output.as_ref(),
        result.text.as_ref(),
        result.content.as_ref(),
    ]);
    let command = non_empty(o.get("command"))
        .map(String::from)
        .or(result_command);
    let exit = [
        o.get("exitCode"),
        o.get("exit_code"),
        metadata.and_then(|m| m.get("exitCode")),
        metadata.and_then(|m| m.get("exit_code")),
    ]
    .into_iter()
    .flatten()
    .find(|v| !v.is_null())
    .and_then(Value::as_f64);
    Ok(ShellOut {
        command,
        output: extract_codex_shell_output(raw),
        exit_code: exit,
    })
}

/// The string fields of a `{output, text, content}` object, each `z.string().optional()`.
struct NestedText {
    output: Option<Value>,
    text: Option<Value>,
    content: Option<Value>,
}

fn nested_text(o: &Obj, key: &str) -> Result<NestedText, ()> {
    let Some(v) = o.get(key) else {
        return Ok(NestedText {
            output: None,
            text: None,
            content: None,
        });
    };
    let n = object(v).ok_or(())?;
    for field in ["output", "text", "content"] {
        opt_string(n, field)?;
    }
    Ok(NestedText {
        output: n.get("output").cloned(),
        text: n.get("text").cloned(),
        content: n.get("content").cloned(),
    })
}

pub(super) fn to_shell(input: Option<ShellIn>, output: Option<ShellOut>) -> Option<Detail> {
    let command = input
        .as_ref()
        .and_then(|i| i.command.clone())
        .or_else(|| output.as_ref().and_then(|o| o.command.clone()));
    let Some(command) = command.filter(|c| !c.is_empty()) else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Shell {
            command: String::new(),
            cwd: None,
            output: None,
            exit_code: None,
        });
    };
    Some(Detail::Shell {
        command,
        cwd: input.as_ref().and_then(|i| i.cwd.clone()),
        output: output.as_ref().and_then(|o| o.output.clone()),
        exit_code: output.as_ref().and_then(|o| o.exit_code),
    })
}

/// `isAwaitingArguments(input, output)`: both sides are absent.
fn awaiting(input_absent: bool, output_absent: bool) -> bool {
    input_absent && output_absent
}

// ---- read (`ToolReadInputSchema`, `ToolReadOutputSchema`) ---------------------------------

pub(super) struct ReadIn {
    pub(super) file_path: String,
    pub(super) offset: Option<f64>,
    pub(super) limit: Option<f64>,
}

pub(super) fn read_input(v: &Value) -> Result<ReadIn, ()> {
    let o = object(v).ok_or(())?;
    let file_path = path_key(o, &["path", "file_path", "filePath"])?;
    Ok(ReadIn {
        file_path,
        offset: opt_number(o, "offset")?,
        limit: opt_number(o, "limit")?,
    })
}

/// The first key of `keys` that holds a string, as the variants of a path union try them.
fn path_key(o: &Obj, keys: &[&str]) -> Result<String, ()> {
    for key in keys {
        if let Some(Value::String(s)) = o.get(*key) {
            return Ok(s.clone());
        }
    }
    Err(())
}

pub(super) struct ReadOut {
    pub(super) file_path: Option<String>,
    pub(super) content: Option<String>,
}

/// `ToolReadOutputSchema`: a parsed read output, or `None` where the schema fails.
pub(super) fn read_output(v: &Value) -> Option<ReadOut> {
    if let Some(text) = v.as_str() {
        if let Some(xml) = parse_xml_read_output(text) {
            return Some(xml);
        }
        return Some(ReadOut {
            file_path: None,
            content: non_empty(Some(v)).map(String::from),
        });
    }
    if is_chunk(v) {
        return Some(ReadOut {
            file_path: None,
            content: flatten_chunk(v),
        });
    }
    if let Some(items) = v.as_array() {
        if items.iter().all(is_chunk) {
            return Some(ReadOut {
                file_path: None,
                content: flatten_chunks(items),
            });
        }
        return None;
    }
    if let Some(content) = payload_content(v) {
        return Some(ReadOut {
            file_path: None,
            content,
        });
    }
    for key in ["data", "structuredContent", "structured_content"] {
        if let Some(inner) = v.as_object().and_then(|o| o.get(key))
            && let Some(content) = payload_content(inner)
        {
            return Some(ReadOut {
                file_path: None,
                content,
            });
        }
    }
    None
}

/// `ToolReadChunkSchema`: an object whose text, content and output are strings where present,
/// with at least one present.
fn is_chunk(v: &Value) -> bool {
    let Some(o) = v.as_object() else {
        return false;
    };
    let keys = ["text", "content", "output"];
    keys.iter().all(|k| o.get(*k).is_none_or(Value::is_string))
        && keys.iter().any(|k| o.get(*k).is_some_and(Value::is_string))
}

fn flatten_chunk(v: &Value) -> Option<String> {
    let o = v.as_object()?;
    chunk_text(o.get("text"), o.get("content"), o.get("output"))
}

fn flatten_chunks(items: &[Value]) -> Option<String> {
    let parts: Vec<String> = items.iter().filter_map(flatten_chunk).collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// `ToolReadContentSchema`: a string, a chunk, or an array of chunks.
fn is_content(v: &Value) -> bool {
    v.is_string() || is_chunk(v) || v.as_array().is_some_and(|items| items.iter().all(is_chunk))
}

fn flatten_content(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return non_empty(Some(&Value::String(s.to_string()))).map(String::from);
    }
    if is_chunk(v) {
        return flatten_chunk(v);
    }
    flatten_chunks(v.as_array()?)
}

/// `ToolReadPayloadSchema`, then its flattening: `content ?? text ?? output`. `Some(content)`
/// when the payload passes, where `content` may be absent.
fn payload_content(v: &Value) -> Option<Option<String>> {
    let o = v.as_object()?;
    let keys = ["content", "text", "output"];
    if !keys.iter().any(|k| o.contains_key(*k)) {
        return None;
    }
    if !keys.iter().all(|k| o.get(*k).is_none_or(is_content)) {
        return None;
    }
    let pick = |k: &str| o.get(k).and_then(flatten_content);
    Some(
        pick("content")
            .or_else(|| pick("text"))
            .or_else(|| pick("output")),
    )
}

/// `parseXmlReadOutput`: Claude's `<path>…</path><content>…</content>` read result.
fn parse_xml_read_output(value: &str) -> Option<ReadOut> {
    let trimmed = js_trim(value);
    if !trimmed.starts_with("<path>") || !contains_ci(trimmed, "<content>") {
        return None;
    }
    let file_path = xml_tag(trimmed, "path")
        .map(|p| js_trim(&p).to_string())
        .filter(|p| !p.is_empty())
        .map(decode_xml_text);
    let content = xml_tag(trimmed, "content");
    if file_path.is_none() && content.is_none() {
        return None;
    }
    Some(ReadOut {
        file_path,
        content: content.map(|c| decode_xml_text(trim_outer_line_breaks(c))),
    })
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// The first `<tag>…</tag>` group, matched case-insensitively (`/<tag>([\s\S]*?)<\/tag>/i`).
fn xml_tag(text: &str, tag: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = lower.find(&open)? + open.len();
    let end = lower[start..].find(&close)? + start;
    Some(text[start..end].to_string())
}

fn trim_outer_line_breaks(value: String) -> String {
    let mut s = value.as_str();
    if let Some(rest) = s.strip_prefix("\r\n") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix('\n') {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix("\r\n") {
        s = rest;
    } else if let Some(rest) = s.strip_suffix('\n') {
        s = rest;
    }
    s.to_string()
}

/// `decodeXmlText`: the five named entities and numeric character references.
fn decode_xml_text(value: String) -> String {
    let mut out = String::new();
    let mut rest = value.as_str();
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let entity = &tail[..=end];
        let decoded = match entity {
            "&amp;" => Some("&".to_string()),
            "&lt;" => Some("<".to_string()),
            "&gt;" => Some(">".to_string()),
            "&quot;" => Some("\"".to_string()),
            "&apos;" => Some("'".to_string()),
            _ => numeric_entity(entity),
        };
        match decoded {
            Some(s) => {
                out.push_str(&s);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn numeric_entity(entity: &str) -> Option<String> {
    let body = entity.strip_prefix("&#")?.strip_suffix(';')?;
    let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        body.parse::<u32>().ok()?
    };
    char::from_u32(code)
        .map(String::from)
        .or_else(|| Some("\u{fffd}".into()))
}

pub(super) fn to_read(input: Option<ReadIn>, output: Option<ReadOut>) -> Option<Detail> {
    let raw_path = match &input {
        Some(i) => Some(i.file_path.clone()),
        None => output.as_ref().and_then(|o| o.file_path.clone()),
    };
    let Some(file_path) = raw_path.as_deref().map(js_trim).filter(|p| !p.is_empty()) else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Read {
            file_path: String::new(),
            content: None,
            offset: None,
            limit: None,
        });
    };
    let file_path = file_path.to_string();
    let stripped = output
        .as_ref()
        .and_then(|o| o.content.as_deref())
        .and_then(|c| strip_read_line_number_gutter(Some(c)));
    let content = stripped
        .as_ref()
        .map(|s| s.content.clone())
        .or_else(|| output.as_ref().and_then(|o| o.content.clone()));
    let offset = input
        .as_ref()
        .and_then(|i| i.offset)
        .or_else(|| stripped.as_ref().and_then(|s| s.start_line));
    Some(Detail::Read {
        file_path,
        content: content.filter(|c| !c.is_empty()),
        offset,
        limit: input.as_ref().and_then(|i| i.limit),
    })
}

// ---- write (`ToolWriteInputSchema`, `ToolWriteOutputSchema`) ------------------------------

pub(super) struct WriteIn {
    pub(super) file_path: String,
    pub(super) content: Option<String>,
}

/// `ToolWriteContentSchema`: `content`, `new_content` and `newContent` as optional strings.
fn write_content_fields(o: &Obj) -> Result<Option<String>, ()> {
    let content = opt_string(o, "content")?;
    let new_content = opt_string(o, "new_content")?;
    let new_content_camel = opt_string(o, "newContent")?;
    Ok(non_empty_owned_opt(content)
        .or_else(|| non_empty_owned_opt(new_content))
        .or_else(|| non_empty_owned_opt(new_content_camel)))
}

fn non_empty_owned_opt(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

pub(super) fn write_input(v: &Value) -> Result<WriteIn, ()> {
    let o = object(v).ok_or(())?;
    Ok(WriteIn {
        file_path: path_input(o)?,
        content: write_content_fields(o)?,
    })
}

pub(super) struct WriteOut {
    pub(super) file_path: Option<String>,
    pub(super) content: Option<String>,
}

pub(super) fn write_output(v: &Value) -> Result<WriteOut, ()> {
    if v.is_string() {
        return Ok(WriteOut {
            file_path: None,
            content: None,
        });
    }
    let o = object(v).ok_or(())?;
    // The intersection with the path variant needs a path; the content-only variant takes the rest.
    let file_path = path_input(o).ok();
    Ok(WriteOut {
        file_path,
        content: write_content_fields(o)?,
    })
}

pub(super) fn to_write(input: Option<WriteIn>, output: Option<WriteOut>) -> Option<Detail> {
    let raw_path = match &input {
        Some(i) => Some(i.file_path.clone()),
        None => output.as_ref().and_then(|o| o.file_path.clone()),
    };
    let Some(file_path) = raw_path.as_deref().map(js_trim).filter(|p| !p.is_empty()) else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Write {
            file_path: String::new(),
            content: None,
        });
    };
    let content = input
        .as_ref()
        .and_then(|i| i.content.clone())
        .or_else(|| output.as_ref().and_then(|o| o.content.clone()));
    Some(Detail::Write {
        file_path: file_path.to_string(),
        content: content.filter(|c| !c.is_empty()),
    })
}

// ---- edit (`ToolEditInputSchema`, `ToolEditOutputSchema`) --------------------------------

/// `ToolEditTextSchema`: every text field optional; they are read by name below.
const EDIT_TEXT_KEYS: [&str; 13] = [
    "old_string",
    "old_str",
    "oldContent",
    "old_content",
    "new_string",
    "new_str",
    "newContent",
    "new_content",
    "content",
    "patch",
    "diff",
    "unified_diff",
    "unifiedDiff",
];

fn edit_text_ok(o: &Obj) -> Result<(), ()> {
    for key in EDIT_TEXT_KEYS {
        opt_string(o, key)?;
    }
    Ok(())
}

fn text_of(o: &Obj, key: &str) -> Option<String> {
    o.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn first_text(o: &Obj, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| text_of(o, k))
}

fn diff_of(o: &Obj) -> Option<String> {
    truncate_diff_text(first_text(o, &["patch", "diff", "unified_diff", "unifiedDiff"]).as_deref())
}

pub(super) struct EditIn {
    pub(super) file_path: String,
    pub(super) old_string: Option<String>,
    pub(super) new_string: Option<String>,
    pub(super) unified_diff: Option<String>,
}

pub(super) fn edit_input(v: &Value) -> Result<EditIn, ()> {
    let o = object(v).ok_or(())?;
    let file_path = path_input(o)?;
    edit_text_ok(o)?;
    Ok(EditIn {
        file_path,
        old_string: first_text(o, &["old_string", "old_str", "oldContent", "old_content"]),
        new_string: first_text(
            o,
            &[
                "new_string",
                "new_str",
                "newContent",
                "new_content",
                "content",
            ],
        ),
        unified_diff: diff_of(o),
    })
}

pub(super) struct EditOut {
    pub(super) file_path: Option<String>,
    pub(super) new_string: Option<String>,
    pub(super) unified_diff: Option<String>,
}

pub(super) fn edit_output(v: &Value) -> Result<EditOut, ()> {
    let o = object(v).ok_or(())?;
    // Variant 1: a path with the edit text.
    if let Ok(file_path) = path_input(o)
        && edit_text_ok(o).is_ok()
    {
        return Ok(EditOut {
            file_path: Some(file_path),
            new_string: first_text(o, &["newContent", "new_content", "content"]),
            unified_diff: diff_of(o),
        });
    }
    // Variant 2: a non-empty `files`, read from its first entry.
    if let Some(files) = o.get("files").and_then(Value::as_array)
        && !files.is_empty()
        && files.iter().all(|f| edit_file_entry(f).is_ok())
    {
        let (file_path, unified_diff) = edit_file_entry(&files[0])?;
        return Ok(EditOut {
            file_path,
            new_string: None,
            unified_diff,
        });
    }
    // Variant 3: the edit text alone.
    edit_text_ok(o)?;
    Ok(EditOut {
        file_path: None,
        new_string: first_text(o, &["newContent", "new_content", "content"]),
        unified_diff: diff_of(o),
    })
}

/// `ToolEditOutputFileSchema`: a path, and the optional diff strings.
fn edit_file_entry(v: &Value) -> Result<(Option<String>, Option<String>), ()> {
    let o = object(v).ok_or(())?;
    let file_path = path_input(o)?;
    for key in ["patch", "diff", "unified_diff", "unifiedDiff"] {
        opt_string(o, key)?;
    }
    Ok((Some(file_path), diff_of(o)))
}

pub(super) fn to_edit(input: Option<EditIn>, output: Option<EditOut>) -> Option<Detail> {
    let raw_path = match &input {
        Some(i) => Some(i.file_path.clone()),
        None => output.as_ref().and_then(|o| o.file_path.clone()),
    };
    let Some(file_path) = raw_path.as_deref().map(js_trim).filter(|p| !p.is_empty()) else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Edit {
            file_path: String::new(),
            old_string: None,
            new_string: None,
            unified_diff: None,
        });
    };
    let new_string = input
        .as_ref()
        .and_then(|i| i.new_string.clone())
        .or_else(|| output.as_ref().and_then(|o| o.new_string.clone()));
    let unified_diff = input
        .as_ref()
        .and_then(|i| i.unified_diff.clone())
        .or_else(|| output.as_ref().and_then(|o| o.unified_diff.clone()));
    Some(Detail::Edit {
        file_path: file_path.to_string(),
        old_string: input.as_ref().and_then(|i| i.old_string.clone()),
        new_string: new_string.filter(|s| !s.is_empty()),
        unified_diff: unified_diff.filter(|s| !s.is_empty()),
    })
}

// ---- search (`ToolSearchInputSchema` and the output schemas) -----------------------------

pub(super) struct SearchIn {
    pub(super) query: String,
}

pub(super) fn search_input(v: &Value) -> Result<SearchIn, ()> {
    let o = object(v).ok_or(())?;
    Ok(SearchIn {
        query: path_key(o, &["query", "q", "pattern"])?,
    })
}

pub(super) fn glob_output(v: &Value) -> Result<Obj, ()> {
    let o = object(v).ok_or(())?;
    o.get("durationMs")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .ok_or(())?;
    int_nonneg(o.get("numFiles").ok_or(())?)?;
    string_array(o.get("filenames").ok_or(())?)?;
    o.get("truncated").and_then(Value::as_bool).ok_or(())?;
    Ok(o.clone())
}

fn string_array(v: &Value) -> Result<Vec<String>, ()> {
    v.as_array()
        .ok_or(())?
        .iter()
        .map(|s| s.as_str().map(String::from).ok_or(()))
        .collect()
}

/// `ToolGrepOutputSchema`, or the `{output}` string wrapper, which becomes `{numFiles: 0, …}`.
pub(super) fn claude_grep_output(v: &Value) -> Result<Obj, ()> {
    let o = object(v).ok_or(())?;
    if let Ok(map) = grep_output(o) {
        return Ok(map);
    }
    let output = o.get("output").and_then(Value::as_str).ok_or(())?;
    let mut map = Obj::new();
    map.insert("numFiles".into(), Value::from(0));
    map.insert("filenames".into(), Value::Array(vec![]));
    map.insert("content".into(), Value::String(output.to_string()));
    Ok(map)
}

fn grep_output(o: &Obj) -> Result<Obj, ()> {
    if let Some(mode) = o.get("mode") {
        match mode.as_str() {
            Some("content") | Some("files_with_matches") | Some("count") => {}
            _ => return Err(()),
        }
    }
    int_nonneg(o.get("numFiles").ok_or(())?)?;
    string_array(o.get("filenames").ok_or(())?)?;
    opt_string(o, "content")?;
    for key in ["numLines", "numMatches", "appliedLimit", "appliedOffset"] {
        if let Some(v) = o.get(key) {
            int_nonneg(v)?;
        }
    }
    Ok(o.clone())
}

pub(super) fn web_search_output(v: &Value) -> Result<Obj, ()> {
    let o = object(v).ok_or(())?;
    o.get("query").and_then(Value::as_str).ok_or(())?;
    let results = o.get("results").and_then(Value::as_array).ok_or(())?;
    for entry in results {
        if entry.is_string() {
            continue;
        }
        let e = object(entry).ok_or(())?;
        e.get("tool_use_id").and_then(Value::as_str).ok_or(())?;
        let hits = e.get("content").and_then(Value::as_array).ok_or(())?;
        for hit in hits {
            let h = object(hit).ok_or(())?;
            h.get("title").and_then(Value::as_str).ok_or(())?;
            h.get("url").and_then(Value::as_str).ok_or(())?;
        }
    }
    o.get("durationSeconds")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .ok_or(())?;
    Ok(o.clone())
}

fn search_fields(output: Option<&Obj>) -> SearchFields {
    let Some(map) = output else {
        return SearchFields::default();
    };
    let num = |k: &str| map.get(k).and_then(Value::as_f64);
    let strings = |k: &str| {
        map.get(k).and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect::<Vec<_>>()
        })
    };
    if map.contains_key("filenames") && !map.contains_key("truncated") {
        let file_paths = strings("filenames").filter(|f| !f.is_empty());
        return SearchFields {
            content: non_empty(map.get("content")).map(String::from),
            file_paths,
            num_files: num("numFiles"),
            num_matches: num("numMatches"),
            mode: map.get("mode").and_then(Value::as_str).map(String::from),
            ..SearchFields::default()
        };
    }
    if map.contains_key("truncated") {
        return SearchFields {
            file_paths: strings("filenames").filter(|f| !f.is_empty()),
            num_files: num("numFiles"),
            duration_ms: num("durationMs"),
            truncated: map.get("truncated").and_then(Value::as_bool),
            ..SearchFields::default()
        };
    }
    if map.contains_key("results") {
        let results = map
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let web_results: Vec<Value> = results
            .iter()
            .filter_map(|entry| entry.get("content").and_then(Value::as_array))
            .flatten()
            .cloned()
            .collect();
        let annotations: Vec<String> = results
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        return SearchFields {
            web_results: (!web_results.is_empty()).then_some(web_results),
            annotations: (!annotations.is_empty()).then_some(annotations),
            duration_seconds: num("durationSeconds"),
            ..SearchFields::default()
        };
    }
    SearchFields::default()
}

pub(super) fn to_search(
    input: Option<SearchIn>,
    output: Option<Obj>,
    tool_name: Option<&'static str>,
) -> Option<Detail> {
    let query = input
        .as_ref()
        .map(|i| i.query.clone())
        .filter(|q| !q.is_empty());
    let Some(query) = query else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Search {
            query: String::new(),
            tool_name,
            fields: SearchFields::default(),
        });
    };
    Some(Detail::Search {
        query,
        tool_name,
        fields: search_fields(output.as_ref()),
    })
}

// ---- fetch (`ToolWebFetchInputSchema`, `ToolWebFetchOutputSchema`) -----------------------

pub(super) struct FetchIn {
    pub(super) url: String,
    pub(super) prompt: Option<String>,
}

pub(super) fn fetch_input(v: &Value) -> Result<FetchIn, ()> {
    let o = object(v).ok_or(())?;
    Ok(FetchIn {
        url: req_string(o, "url")?,
        prompt: opt_string(o, "prompt")?,
    })
}

pub(super) struct FetchOut {
    pub(super) url: String,
    pub(super) result: String,
    pub(super) code: f64,
    pub(super) code_text: String,
    pub(super) bytes: f64,
    pub(super) duration_ms: f64,
}

pub(super) fn fetch_output(v: &Value) -> Result<FetchOut, ()> {
    let o = object(v).ok_or(())?;
    let bytes = int_nonneg(o.get("bytes").ok_or(())?)?;
    let code = o
        .get("code")
        .and_then(Value::as_f64)
        .filter(|n| n.fract() == 0.0)
        .ok_or(())?;
    let code_text = req_string(o, "codeText")?;
    let result = req_string(o, "result")?;
    let duration_ms = o
        .get("durationMs")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .ok_or(())?;
    let url = req_string(o, "url")?;
    Ok(FetchOut {
        url,
        result,
        code,
        code_text,
        bytes,
        duration_ms,
    })
}

pub(super) fn to_fetch(input: Option<FetchIn>, output: Option<FetchOut>) -> Option<Detail> {
    let url = input
        .as_ref()
        .map(|i| i.url.clone())
        .or_else(|| output.as_ref().map(|o| o.url.clone()))
        .filter(|u| !u.is_empty());
    let Some(url) = url else {
        return awaiting(input.is_none(), output.is_none()).then(|| Detail::Fetch {
            url: String::new(),
            prompt: None,
            result: None,
            code: None,
            code_text: None,
            bytes: None,
            duration_ms: None,
        });
    };
    Some(Detail::Fetch {
        url,
        prompt: input
            .as_ref()
            .and_then(|i| i.prompt.clone())
            .filter(|p| !p.is_empty()),
        result: output
            .as_ref()
            .map(|o| o.result.clone())
            .filter(|r| !r.is_empty()),
        code: output.as_ref().map(|o| o.code),
        code_text: output
            .as_ref()
            .map(|o| o.code_text.clone())
            .filter(|c| !c.is_empty()),
        bytes: output.as_ref().map(|o| o.bytes),
        duration_ms: output.as_ref().map(|o| o.duration_ms),
    })
}

// ---- skill (`toolDetailBranchByName("Skill", …)`) ----------------------------------------

pub(super) fn skill_input(v: &Value) -> Result<String, ()> {
    let o = object(v).ok_or(())?;
    req_string(o, "skill")
}

/// `z.union([{output: string}, string])`, read as the output text.
pub(super) fn skill_output(v: &Value) -> Result<String, ()> {
    if let Some(s) = v.as_str() {
        return Ok(s.to_string());
    }
    let o = object(v).ok_or(())?;
    req_string(o, "output")
}

pub(super) fn to_skill(input: Option<String>, output: Option<String>) -> Option<Detail> {
    let skill = input.filter(|s| !s.is_empty())?;
    Some(Detail::PlainText {
        label: skill,
        icon: Some("sparkles"),
        text: output.filter(|s| !s.is_empty()),
    })
}

/// `ClaudeSpeakToolDetailSchema`'s input: a string, or an object with `text`, trimmed.
pub(super) fn speak_input(v: &Value) -> Result<String, ()> {
    if let Some(s) = v.as_str() {
        return Ok(js_trim(s).to_string());
    }
    let o = object(v).ok_or(())?;
    Ok(js_trim(o.get("text").and_then(Value::as_str).ok_or(())?).to_string())
}

/// The UTF-16 length of a Rust string, for the diff cut-off messages.
#[allow(dead_code)]
pub(super) fn units_len(text: &str) -> usize {
    js_len(text)
}
