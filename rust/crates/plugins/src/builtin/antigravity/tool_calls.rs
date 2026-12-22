//! agy's tool calls as timeline details: `run_command` is a shell, `write_file` a write,
//! `search_web` a web search, reads keep their line range, and `mcp_<server>_<tool>` or a
//! `call_mcp_tool` wrapper names the MCP server and tool.

use paseo_plugin::{
    McpToolIdentity, ToolCall, ToolCallContext, ToolCallPatch, parse_mcp_tool_name,
};
use serde_json::{Map, Value, json};

pub fn map(call: &ToolCall<'_>, cx: &ToolCallContext<'_>) -> Option<ToolCallPatch> {
    if call.name == Some("call_mcp_tool")
        && let Some(patch) = wrapped_mcp(call)
    {
        return Some(patch);
    }
    if let Some(name) = call.name
        && name.starts_with("mcp_")
    {
        return Some(mcp(call, name, cx.mcp_servers));
    }
    native_detail(call).map(|detail| ToolCallPatch {
        detail: Some(detail),
        ..ToolCallPatch::default()
    })
}

/// agy 1.5.16 wraps an MCP call as `call_mcp_tool {ServerName, ToolName, Arguments?}`.
fn wrapped_mcp(call: &ToolCall<'_>) -> Option<ToolCallPatch> {
    let named = |k: &str| call.input[k].as_str().filter(|v| !v.is_empty());
    let (server, tool) = (named("ServerName")?, named("ToolName")?);
    Some(ToolCallPatch {
        name: Some(format!("{server}.{tool}")),
        detail: Some(json!({
            "type": "unknown",
            "input": call.input.get("Arguments").cloned().unwrap_or(Value::Null),
            "output": call.output,
        })),
        mcp: Some(McpToolIdentity {
            server: server.into(),
            tool: tool.into(),
        }),
    })
}

fn object(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
}

/// An optional field that, when present, must pass `check` (zod's `.optional()` on an object
/// field: a wrong type fails the whole object).
fn optional<'a, T>(
    o: &'a Map<String, Value>,
    key: &str,
    check: impl Fn(&'a Value) -> Option<T>,
) -> Result<Option<T>, ()> {
    match o.get(key) {
        None => Ok(None),
        Some(v) => check(v).map(Some).ok_or(()),
    }
}

fn positive_int(v: &Value) -> Option<u64> {
    v.as_u64().filter(|n| *n > 0)
}

fn drop_nulls(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
    }
    v
}

fn native_detail(call: &ToolCall<'_>) -> Option<Value> {
    match call.name {
        Some("run_command") => {
            if let Some(command) = object(call.input)
                .and_then(|i| i.get("CommandLine"))
                .and_then(Value::as_str)
            {
                let output = object(call.output).and_then(|o| {
                    let text = optional(o, "output", |v| v.as_str()).ok()?;
                    let code = optional(o, "exit_code", |v| {
                        (v.is_null() || v.is_number()).then_some(v)
                    })
                    .ok()?;
                    Some((text, code))
                });
                let (text, code) = output.unwrap_or_default();
                return Some(drop_nulls(json!({
                    "type": "shell",
                    "command": command,
                    "output": text,
                    "exit_code": code,
                })));
            }
        }
        Some("write_file") => {
            if let Some(i) = object(call.input)
                && let Some(path) = i.get("Path").and_then(Value::as_str)
                && let Ok(content) = optional(i, "Content", |v| v.as_str())
            {
                return Some(drop_nulls(
                    json!({"type": "write", "file_path": path, "content": content}),
                ));
            }
        }
        Some("search_web") => {
            if let Some(query) = object(call.input)
                .and_then(|i| i.get("query"))
                .and_then(Value::as_str)
            {
                return Some(json!({"type": "search", "tool_name": "web_search", "query": query}));
            }
        }
        _ => {}
    }
    if call.kind != "read" {
        return None;
    }
    let input = object(call.input).and_then(|i| {
        let path = optional(i, "Path", |v| v.as_str()).ok()?;
        let start = optional(i, "StartLine", positive_int).ok()?;
        let end = optional(i, "EndLine", positive_int).ok()?;
        Some((path, start, end))
    });
    let (path, offset, end) = input.unwrap_or_default();
    let file_path = call.locations.first().map(String::as_str).or(path)?;
    let limit = match (offset, end) {
        (Some(o), Some(e)) if e >= o => Some(e - o + 1),
        _ => None,
    };
    Some(drop_nulls(json!({
        "type": "read",
        "file_path": file_path,
        "offset": offset,
        "limit": limit,
    })))
}

fn mcp(call: &ToolCall<'_>, wire: &str, servers: &[String]) -> ToolCallPatch {
    // Paseo's own server can also appear when replaying with MCP disabled.
    let mut names = servers.to_vec();
    names.push("paseo".into());
    let mcp = parse_mcp_tool_name(wire, &names);
    let name = match &mcp {
        Some(m) => format!("{}.{}", m.server, m.tool),
        None => wire.to_string(),
    };
    let mut input = call.input.clone();
    if let Value::Object(m) = &mut input {
        m.remove("toolSummary");
    }
    ToolCallPatch {
        name: Some(name),
        detail: Some(json!({"type": "unknown", "input": input, "output": call.output})),
        mcp,
    }
}
