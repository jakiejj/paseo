//! Port of `tool-call-mapper.ts`: the Claude tool call a tool_use or tool_result becomes, with
//! its detail. Pure: the caller decides which status and output each message carries.

use serde_json::{Map, Value, json};

use super::tool_detail::utils::js_trim;
use super::tool_detail::{self, Detail};

/// A status of `ClaudeToolCallStatusSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Completed,
    Failed,
    Canceled,
}

impl Status {
    /// The status word the worker's item carries.
    fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Canceled => "canceled",
        }
    }
}

/// The MCP identity a `mcp__server__tool` name reads as (`McpToolIdentity`).
#[derive(Debug, Clone, PartialEq)]
pub struct Mcp {
    pub server: String,
    pub tool: String,
}

/// A `ToolCallTimelineItem` for a Claude tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub mcp: Option<Mcp>,
    pub detail: Detail,
    /// Set for an `ExitPlanMode` proposal, which carries its approval as metadata.
    pub metadata: Option<Map<String, Value>>,
    pub status: Status,
    pub error: Value,
}

impl ToolCall {
    /// The item as the worker's `tool_call` shape (`ToolCallTimelineItem`). The rust-anything
    /// port of the mapper returns this shape, so the crate built from it uses it.
    #[allow(dead_code)]
    pub fn to_value(&self) -> Value {
        let mut o = Map::new();
        o.insert("type".into(), json!("tool_call"));
        o.insert("callId".into(), json!(self.call_id));
        o.insert("name".into(), json!(self.name));
        // A plan proposal is written with its status and error before its detail, as the
        // mapper's literal lists them. Key order is part of the byte-exact recording check.
        if let Detail::Plan { .. } = self.detail {
            o.insert("status".into(), json!(self.status.as_str()));
            o.insert("error".into(), self.error.clone());
            o.insert("detail".into(), self.detail.to_value());
            if let Some(metadata) = &self.metadata {
                o.insert("metadata".into(), Value::Object(metadata.clone()));
            }
            return Value::Object(o);
        }
        if let Some(mcp) = &self.mcp {
            o.insert(
                "mcp".into(),
                json!({"server": mcp.server, "tool": mcp.tool}),
            );
        }
        o.insert("detail".into(), self.detail.to_value());
        if let Some(metadata) = &self.metadata {
            o.insert("metadata".into(), Value::Object(metadata.clone()));
        }
        o.insert("status".into(), json!(self.status.as_str()));
        o.insert("error".into(), self.error.clone());
        Value::Object(o)
    }
}

/// Port of `readClaudeMcpTool`: reads Claude's `mcp__<server>__<tool>` wire name.
pub fn read_claude_mcp_tool(tool_name: &str, server_names: &[String]) -> Option<Mcp> {
    let qualified = tool_name.strip_prefix("mcp__")?;
    // Claude writes characters outside [a-zA-Z0-9_-] as "_", one per UTF-16 code unit. The
    // longest matching configured server wins.
    let mut configured: Vec<(&String, String)> = server_names
        .iter()
        .map(|server| (server, format!("{}__", sanitize_server(server))))
        .filter(|(_, prefix)| qualified.starts_with(prefix.as_str()))
        .collect();
    configured.sort_by_key(|a| std::cmp::Reverse(a.1.len()));
    if let Some((server, prefix)) = configured.first() {
        let tool = &qualified[prefix.len()..];
        return (!tool.is_empty()).then(|| Mcp {
            server: (*server).clone(),
            tool: tool.to_string(),
        });
    }
    // Claude also loads its own servers, which the session config does not list: split at the first separator.
    let separator = qualified.find("__")?;
    let tool = &qualified[separator + 2..];
    (separator > 0 && !tool.is_empty()).then(|| Mcp {
        server: qualified[..separator].to_string(),
        tool: tool.to_string(),
    })
}

fn sanitize_server(server: &str) -> String {
    server
        .encode_utf16()
        .map(|u| match u8::try_from(u) {
            Ok(b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => char::from(b),
            _ => '_',
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Shell,
    Read,
    Write,
    Edit,
    Search,
    Fetch,
    Speak,
    Unknown,
}

const SHELL_NAMES: [&str; 4] = ["Bash", "bash", "shell", "exec_command"];
const READ_NAMES: [&str; 4] = ["Read", "read", "read_file", "view_file"];
const WRITE_NAMES: [&str; 4] = ["Write", "write", "write_file", "create_file"];
const EDIT_NAMES: [&str; 7] = [
    "Edit",
    "MultiEdit",
    "multi_edit",
    "edit",
    "apply_patch",
    "apply_diff",
    "str_replace_editor",
];
const SEARCH_NAMES: [&str; 7] = [
    "WebSearch",
    "web_search",
    "search",
    "Grep",
    "grep",
    "Glob",
    "glob",
];
const FETCH_NAMES: [&str; 5] = [
    "WebFetch",
    "web_fetch",
    "WebFetchTool",
    "web_fetch_tool",
    "webfetch",
];

/// `isSpeakToolName`: the last alphanumeric token of the lowercased name is `speak`.
fn is_speak_tool_name(name: &str) -> bool {
    let lower = js_trim(name).to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .rfind(|t| !t.is_empty())
        == Some("speak")
}

/// Port of `resolveClaudeToolKind`.
fn resolve_kind(name: &str) -> Kind {
    if SHELL_NAMES.contains(&name) {
        Kind::Shell
    } else if READ_NAMES.contains(&name) {
        Kind::Read
    } else if WRITE_NAMES.contains(&name) {
        Kind::Write
    } else if EDIT_NAMES.contains(&name) {
        Kind::Edit
    } else if SEARCH_NAMES.contains(&name) {
        Kind::Search
    } else if FETCH_NAMES.contains(&name) {
        Kind::Fetch
    } else if is_speak_tool_name(name) {
        Kind::Speak
    } else {
        Kind::Unknown
    }
}

/// Port of `resolveDetailName`.
fn detail_name(kind: Kind, name: &str) -> String {
    match kind {
        Kind::Shell => "shell".into(),
        Kind::Read => "read_file".into(),
        Kind::Write => "write_file".into(),
        Kind::Edit => "apply_patch".into(),
        Kind::Speak => "speak".into(),
        Kind::Search | Kind::Fetch | Kind::Unknown => name.into(),
    }
}

/// A mapper call's arguments (`MapperParams`): what the message carried for this call.
pub struct Params<'a> {
    pub call_id: Option<&'a str>,
    pub name: &'a str,
    pub input: &'a Value,
    pub output: &'a Value,
    pub tool_use_result: &'a Value,
    pub mcp_server_names: &'a [String],
}

/// Port of `mapClaudeToolCall`. `error` is the failure's error, for a failed status.
fn map(params: &Params, status: Status, error: &Value) -> Option<ToolCall> {
    // `ClaudeRawToolCallSchema`: the name is at least one code unit long.
    if params.name.is_empty() {
        return None;
    }
    let call_id = params.call_id.filter(|c| !js_trim(c).is_empty())?;
    let trimmed_name = js_trim(params.name);
    let input = params.input;
    let output = params.output;
    let plan = input
        .as_object()
        .and_then(|o| o.get("plan"))
        .and_then(Value::as_str);
    if let Some(plan) = plan.filter(|_| trimmed_name == "ExitPlanMode") {
        // The permission callback and the transcript tool_result describe the same call, so it
        // keeps its native identity. Older clients hide the pending call behind its approval card.
        let mut metadata = Map::new();
        if matches!(status, Status::Completed | Status::Failed) {
            metadata.insert("approved".into(), json!(status == Status::Completed));
        }
        return Some(ToolCall {
            call_id: call_id.to_string(),
            name: if status == Status::Running {
                trimmed_name.to_string()
            } else {
                "plan_approval".into()
            },
            mcp: None,
            detail: Detail::Plan {
                text: plan.to_string(),
            },
            metadata: Some(metadata),
            status: if status == Status::Failed {
                Status::Completed
            } else {
                status
            },
            error: Value::Null,
        });
    }
    let mcp = read_claude_mcp_tool(trimmed_name, params.mcp_server_names);
    let kind = resolve_kind(trimmed_name);
    let name = if kind == Kind::Speak {
        "speak".to_string()
    } else {
        trimmed_name.to_string()
    };
    let detail = tool_detail::derive_detail(
        &detail_name(kind, &name),
        input,
        output,
        if status == Status::Completed {
            params.tool_use_result
        } else {
            &Value::Null
        },
    );
    let error = if status == Status::Failed {
        if error.is_null() {
            json!({"message": "Tool call failed"})
        } else {
            error.clone()
        }
    } else {
        Value::Null
    };
    Some(ToolCall {
        call_id: call_id.to_string(),
        name,
        mcp,
        detail,
        metadata: None,
        status,
        error,
    })
}

/// Port of `mapClaudeRunningToolCall`.
pub fn map_running(params: &Params) -> Option<ToolCall> {
    map(params, Status::Running, &Value::Null)
}

/// Port of `mapClaudeCompletedToolCall`.
pub fn map_completed(params: &Params) -> Option<ToolCall> {
    map(params, Status::Completed, &Value::Null)
}

/// Port of `mapClaudeFailedToolCall`.
pub fn map_failed(params: &Params, error: &Value) -> Option<ToolCall> {
    map(params, Status::Failed, error)
}

/// Port of `mapClaudeCanceledToolCall`.
pub fn map_canceled(params: &Params) -> Option<ToolCall> {
    map(params, Status::Canceled, &Value::Null)
}
