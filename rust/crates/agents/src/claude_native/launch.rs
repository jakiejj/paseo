//! What the worker's SDK launch starts Claude Code with: the CLI's arguments (`argv.rs`,
//! a port of sdk.mjs), its environment, and the `initialize` request. The option values
//! follow agent.ts `buildOptions` and query.ts.

mod argv;
pub(super) mod warnings;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::mcp::SERVER_NAME;
use super::{EFFORT_HOOKS, STOP_HOOK, Session};

/// The append the worker launches with: RS sends the system prompt itself.
pub(super) const APPEND_SYSTEM_PROMPT: &str = "";

/// The SDK version the worker's bundled SDK reports (`CLAUDE_AGENT_SDK_VERSION`).
const SDK_VERSION: &str = "0.3.354";

/// `CLAUDE_DISABLED_THINKING_OPTION_ID` and `CLAUDE_ULTRACODE_THINKING_OPTION_ID`
/// (model-manifest.ts).
const DISABLED_THINKING: &str = "off";
const ULTRACODE_THINKING: &str = "ultracode";

/// Inherited variables the worker's environment does not pass on: query.ts clears the
/// entrypoint, so the CLI sees none (the SDK's `sdk-ts` default is overridden by that).
pub(super) const UNSET_ENV: [&str; 1] = ["CLAUDE_CODE_ENTRYPOINT"];

/// `probeClaudeLaunchVersion` (query.ts) with `parseReportedClaudeVersion` (agent.ts): the
/// CLI's own version, trusted only when its output names itself Claude Code. Five seconds at
/// most, as the probe's `execCommand` allows.
pub(super) async fn probe_version(launch: &crate::acp::Launch, cwd: &Path) -> Option<String> {
    let mut cmd = tokio::process::Command::new(&launch.command);
    cmd.arg("--version")
        .current_dir(cwd)
        .envs(&launch.env)
        .kill_on_drop(true);
    for name in UNSET_ENV {
        cmd.env_remove(name);
    }
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !identifies_as_claude_code(&raw) {
        return None;
    }
    warnings::parse_claude_code_version(&raw).map(|[a, b, c]| format!("{a}.{b}.{c}"))
}

/// `/\d+\.\d+\.\d+\s+\(Claude Code\)/i`: a version directly before the name, ASCII digits only.
fn identifies_as_claude_code(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.match_indices("(claude code)").any(|(at, _)| {
        let head = &raw[..at];
        let before = head.trim_end_matches(char::is_whitespace);
        before.len() < head.len() && ends_with_semver(before)
    })
}

fn ends_with_semver(text: &str) -> bool {
    let tail: String = text
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let parts: Vec<&str> = tail.split('.').collect();
    parts.len() >= 3
        && parts[parts.len() - 3..]
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// The SDK's message when the CLI does not read MCP servers from `initialize` (sdk.mjs,
/// `mcp_servers_applied` not a boolean). agent.ts matches it to launch without them.
pub(super) fn too_old_error(reported: &Value) -> String {
    let suffix = reported
        .as_str()
        .map(|v| format!(" (version {v})"))
        .unwrap_or_default();
    format!(
        "This Claude Code{suffix} is too old to read MCP servers over stdin, which is how this SDK sends them by default, so the session was ended and no further prompt was sent. Update the Claude Code you start through pathToClaudeCodeExecutable or spawnClaudeCodeProcess to 2.1.326 or newer, stop setting those options to use the bundled one, or set mcpServersDelivery: 'argv', which puts the servers' env and headers on Claude Code's command line, where other users of the machine can read them."
    )
}

pub(super) fn append_hash() -> String {
    format!("{:x}", Sha256::digest(APPEND_SYSTEM_PROMPT.as_bytes()))
}

/// Port of `planPromptSnapshot` (agent.ts): the receipt a launch leaves, and whether
/// Claude Code keeps the system prompt it recorded for the conversation.
pub(super) fn plan_prompt_snapshot(s: &Session) -> (Value, bool) {
    if let Some(id) = &s.fresh_id {
        return (json!({"sessionId": id, "appendHash": append_hash()}), true);
    }
    let id = s.claude_id.as_deref().unwrap_or_default();
    match &s.prompt_snapshot {
        Some(r) if r["sessionId"] == id && r["appendHash"] == append_hash().as_str() => {
            (r.clone(), true)
        }
        _ => (json!({"sessionId": id, "detached": true}), false),
    }
}

/// The environment variables the worker's SDK launch adds for every CLI process
/// (sdk.mjs `initialize`, agent.ts `buildSdkEnv`).
pub(super) fn env() -> Vec<(String, String)> {
    [
        ("CLAUDE_AGENT_SDK_VERSION", SDK_VERSION),
        // Its "idle" closes an autonomous turn, as in TypeScript.
        ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
        ("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true"),
        ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into()
}

/// An external MCP server as the SDK's `mcpServers` option holds it (agent.ts
/// `toClaudeSdkMcpConfig`): its name and its fields in order. Headers and environment are
/// `[name, value]` pairs.
pub(super) type Server = (String, Vec<(String, Value)>);

/// `pairs` in rs-worker.ts as ordered `[name, value]` pairs. A repeated name keeps its
/// first place and takes the later value (`Object.fromEntries`).
fn pair_list(v: &Value) -> Value {
    let mut out: Vec<Value> = vec![];
    for p in v.as_array().into_iter().flatten() {
        let (Some(name), Some(value)) = (p["name"].as_str(), p["value"].as_str()) else {
            continue;
        };
        match out.iter_mut().find(|e| e[0] == name) {
            Some(entry) => entry[1] = json!(value),
            None => out.push(json!([name, value])),
        }
    }
    Value::Array(out)
}

/// The same pairs as a JSON object, for the `initialize` request.
fn pair_object(list: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for e in list.as_array().into_iter().flatten() {
        out.insert(e[0].as_str().unwrap_or_default().into(), e[1].clone());
    }
    Value::Object(out)
}

/// The external servers of `session/new` in request order. The builtin Paseo server is
/// not one: it is served in process (`mcp.rs`). Field order is `toClaudeSdkMcpConfig`'s.
pub(super) fn external_servers(servers: &Value) -> Vec<Server> {
    let mut out = vec![];
    for s in servers.as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str() else {
            continue;
        };
        if name == SERVER_NAME && s["type"] == "http" && s["paseoBuiltin"] == true {
            continue;
        }
        let fields = if s["type"] == "http" {
            vec![
                ("type".to_string(), json!("http")),
                ("url".into(), s["url"].clone()),
                ("headers".into(), pair_list(&s["headers"])),
            ]
        } else {
            let mut fields = vec![
                ("type".to_string(), json!("stdio")),
                ("command".into(), s["command"].clone()),
            ];
            // An absent `args` stays absent: JSON.stringify drops the undefined field.
            if s.get("args").is_some_and(|a| !a.is_null()) {
                fields.push(("args".into(), s["args"].clone()));
            }
            fields.push(("env".into(), pair_list(&s["env"])));
            fields
        };
        out.push((name.to_string(), fields));
    }
    out
}

/// The `mcpServers` option as argv.rs reads it: each server with its fields in order.
fn servers_option(servers: &[Server]) -> Value {
    Value::Array(
        servers
            .iter()
            .map(|(name, fields)| {
                let fields: Vec<Value> = fields.iter().map(|(k, v)| json!([k, v])).collect();
                json!([name, fields])
            })
            .collect(),
    )
}

/// The SDK options of this launch, as sdk.mjs reads them for the CLI's arguments. The
/// thinking option maps as `resolveThinkingConfig` does (agent.ts).
pub(super) fn options(s: &Session, mode: &str, external: &[Server], via_initialize: bool) -> Value {
    let mut options = json!({
        "pathToClaudeCodeExecutable": "claude",
        "permissionMode": mode,
        "allowDangerouslySkipPermissions": true,
        "includePartialMessages": true,
        "settingSources": ["user", "project", "local"],
        // buildCliOptions' extraArgs: the SDK renders them last.
        "extraArgs": [["replay-user-messages", null]],
        "mcpServers": servers_option(external),
        "mcpServersViaInitialize": via_initialize,
    });
    match s.effort.as_str() {
        "default" => {}
        DISABLED_THINKING => options["thinking"] = json!({"type": "disabled"}),
        ULTRACODE_THINKING => {
            options["thinking"] = json!({"type": "adaptive", "display": "summarized"});
            options["effort"] = json!("xhigh");
        }
        effort => {
            options["thinking"] = json!({"type": "adaptive", "display": "summarized"});
            options["effort"] = json!(effort);
        }
    }
    if let Some(model) = &s.model {
        options["model"] = json!(model);
    }
    if let Some(id) = &s.fresh_id {
        options["sessionId"] = json!(id);
    } else if let Some(id) = &s.claude_id {
        options["resume"] = json!(id);
    }
    options
}

/// The CLI's arguments for this session.
pub(super) fn args(
    s: &Session,
    mode: &str,
    external: &[Server],
    via_initialize: bool,
) -> Vec<String> {
    argv::cli_args(&options(s, mode, external, via_initialize))
}

/// The control request that opens the CLI's stream-json session. The hook callbacks are
/// numbered as TypeScript numbers them: the subagent effort hooks, then Stop (agent.ts
/// buildOptions).
pub(super) fn initialize(
    keep_snapshot: bool,
    sdk_server: bool,
    manifest: Option<Value>,
    external: &[Server],
) -> Value {
    let mut init = json!({
        "subtype": "initialize",
        "hooks": {
            "PreToolUse": [{"hookCallbackIds": [EFFORT_HOOKS[0]]}],
            "PostToolUse": [{"hookCallbackIds": [EFFORT_HOOKS[1]]}],
            "SubagentStop": [{"hookCallbackIds": [EFFORT_HOOKS[2]]}],
            "Stop": [{"hookCallbackIds": [STOP_HOOK]}],
        },
        "appendSystemPrompt": APPEND_SYSTEM_PROMPT,
        "forwardSubagentText": true,
        "perTaskStopAffordance": true,
    });
    if !keep_snapshot {
        init["systemPromptSnapshot"] = json!(false);
    }
    // The builtin Paseo server is in process: the CLI calls it over `mcp_message`.
    if sdk_server {
        init["sdkMcpServers"] = json!([SERVER_NAME]);
    }
    if let Some(manifest) = manifest {
        init["sdkMcpServerManifests"] = json!({SERVER_NAME: manifest});
    }
    // External servers travel here, not on argv, so their headers and env stay out of `ps`.
    if !external.is_empty() {
        let mut servers = serde_json::Map::new();
        for (name, fields) in external {
            let mut server = serde_json::Map::new();
            for (k, v) in fields {
                let value = if k == "headers" || k == "env" {
                    pair_object(v)
                } else {
                    v.clone()
                };
                server.insert(k.clone(), value);
            }
            servers.insert(name.clone(), Value::Object(server));
        }
        init["mcpServers"] = Value::Object(servers);
    }
    init
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_keep_the_first_place_and_the_last_value() {
        let list = pair_list(&json!([
            {"name": "A", "value": "1"},
            {"name": "B", "value": "2"},
            {"name": "A", "value": "3"},
        ]));
        assert_eq!(list, json!([["A", "3"], ["B", "2"]]));
    }

    #[test]
    fn a_stdio_server_without_args_has_none() {
        let servers = external_servers(&json!([{"name": "tools", "command": "/bin/x", "env": []}]));
        assert!(servers[0].1.iter().all(|(k, _)| k != "args"));
    }

    #[test]
    fn only_a_version_before_the_name_identifies_claude_code() {
        assert!(identifies_as_claude_code("2.1.357 (Claude Code)\n"));
        assert!(identifies_as_claude_code("v2.1.357 (claude code)"));
        assert!(identifies_as_claude_code("1.2.3.4 (Claude Code)"));
        assert!(!identifies_as_claude_code("2.1 (Claude Code)"));
        assert!(!identifies_as_claude_code("wrapper 2.1.357"));
        assert!(!identifies_as_claude_code("2.1.357 Claude Code"));
    }

    #[test]
    fn a_typed_slash_command_is_a_trimmed_name_without_a_slash() {
        assert!(is_slash_command("  /compact now  "));
        assert!(is_slash_command("/check-docs"));
        assert!(!is_slash_command("/"));
        assert!(!is_slash_command("/ x"));
        assert!(!is_slash_command("/a/b x"));
        assert!(!is_slash_command("look at /tmp"));
    }

    #[test]
    fn only_the_four_image_types_pass() {
        assert!(is_image_mime_type(&json!("image/png")));
        assert!(!is_image_mime_type(&json!("image/svg+xml")));
        assert!(!is_image_mime_type(&Value::Null));
    }

    #[test]
    fn the_too_old_error_is_the_one_the_retry_matches() {
        let message = too_old_error(&json!("2.1.1"));
        assert_eq!(
            warnings::match_initialize_version_error(&message),
            Some(Some("2.1.1".to_string()))
        );
    }
}
