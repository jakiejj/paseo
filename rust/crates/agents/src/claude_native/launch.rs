//! The CLI's arguments, environment and `initialize` request.
//! The daemon's Paseo MCP server, served to the CLI in process (`mcp_message`).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{STOP_HOOK, Session};

/// The append the worker launches with: RS sends the system prompt itself.
pub(super) const APPEND_SYSTEM_PROMPT: &str = "";

pub(super) fn append_hash() -> String {
    format!("{:x}", Sha256::digest(APPEND_SYSTEM_PROMPT.as_bytes()))
}

/// The worker's `pairs`: `[{name, value}]` to an object.
fn pairs(v: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for p in v.as_array().into_iter().flatten() {
        if let (Some(n), Some(val)) = (p["name"].as_str(), p["value"].as_str()) {
            out.insert(n.into(), json!(val));
        }
    }
    Value::Object(out)
}

/// The session's MCP servers as `--mcp-config` names them. The Paseo server
/// goes as plain HTTP: an in-process SDK server needs the TypeScript SDK.
pub(super) fn mcp_config(servers: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for s in servers.as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str() else {
            continue;
        };
        let server = if s["type"] == "http" {
            json!({"type": "http", "url": s["url"], "headers": pairs(&s["headers"])})
        } else {
            json!({"type": "stdio", "command": s["command"], "args": s.get("args").cloned().unwrap_or(json!([])), "env": pairs(&s["env"])})
        };
        out.insert(name.into(), server);
    }
    Value::Object(out)
}

/// The CLI's arguments for this session, after the launch's own.
pub(super) fn args(s: &Session) -> Vec<String> {
    let mut args: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ]
    .map(String::from)
    .into();
    match s.effort.as_str() {
        "default" => {}
        "off" => args.push("--thinking=disabled".into()),
        effort => args.extend([
            "--thinking=adaptive".into(),
            "--thinking-display=summarized".into(),
            format!("--effort={effort}"),
        ]),
    }
    if let Some(m) = &s.model {
        args.push(format!("--model={m}"));
    }
    args.push("--permission-prompt-tool=stdio".into());
    if s.resume {
        args.push(format!("--resume={}", s.id));
    }
    if s.mcp.as_object().is_some_and(|m| !m.is_empty()) {
        args.push("--mcp-config".into());
        args.push(json!({"mcpServers": s.mcp}).to_string());
    }
    args.push("--setting-sources=user,project,local".into());
    args.push(format!("--permission-mode={}", s.mode));
    args.push("--allow-dangerously-skip-permissions".into());
    args.push("--include-partial-messages".into());
    if !s.resume {
        args.push(format!("--session-id={}", s.id));
    }
    args
}

/// The environment variables the worker's SDK launch adds for every CLI process.
pub(super) fn env() -> Vec<(String, String)> {
    [
        ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
        // Its "idle" closes an autonomous turn, as in TypeScript.
        ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
        ("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into()
}

/// The control request that opens the CLI's stream-json session.
pub(super) fn initialize(keep_snapshot: bool) -> Value {
    let mut init = json!({
        "subtype": "initialize",
        "hooks": {"Stop": [{"hookCallbackIds": [STOP_HOOK]}]},
        "appendSystemPrompt": APPEND_SYSTEM_PROMPT,
        "forwardSubagentText": true,
        "perTaskStopAffordance": true,
    });
    if !keep_snapshot {
        init["systemPromptSnapshot"] = json!(false);
    }
    init
}
