//! What the worker's SDK launch starts Claude Code with: the CLI's arguments (`argv.rs`,
//! a port of sdk.mjs), its environment, and the `initialize` request. The option values
//! follow agent.ts `buildOptions` and query.ts.

mod argv;
pub(super) mod warnings;

use std::path::Path;
use std::time::Duration;

use std::collections::BTreeMap;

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

/// The daemon's environment, as a child inherits it (names that are not UTF-8 are lossy).
pub(super) fn inherited_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Variables of a parent Claude Code session, removed from a child (`PARENT_SESSION_ENV_VARS`,
/// provider-launch-config.ts). A configured value is removed too: the list applies last.
const PARENT_SESSION_ENV: [&str; 4] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// Electron and esbuild control variables of the daemon's process (`RUNTIME_CONTROL_ENV_KEYS`,
/// paseo-env.ts), which no child process gets.
const RUNTIME_CONTROL_ENV: [&str; 6] = [
    "PASEO_NODE_ENV",
    "PASEO_DESKTOP_MANAGED",
    "PASEO_SUPERVISED",
    "ELECTRON_RUN_AS_NODE",
    "ELECTRON_NO_ATTACH_CONSOLE",
    "ESBUILD_BINARY_PATH",
];

/// `LOOPBACK_NO_PROXY_HOSTS` (provider-launch-config.ts).
const LOOPBACK_NO_PROXY: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// The environment one Claude Code process starts with: the daemon's, then the provider's
/// configured `env`, minus the parent-session and runtime-control variables, with loopback
/// hosts in `NO_PROXY`. `sdk` is the SDK launch, which also sets its own variables and deletes
/// `NODE_OPTIONS` and, unless SDK debugging is on, `DEBUG` (sdk.mjs `initialize`). The CLI
/// probe gets the environment without those.
pub(super) fn child_env(
    inherited: BTreeMap<String, String>,
    configured: &BTreeMap<String, String>,
    sdk: bool,
) -> BTreeMap<String, String> {
    let mut env = inherited;
    // The worker never sees the daemon's PASEO_* settings (RS spawns it without them, see
    // `Conn::spawn_command`), so the CLI, which inherits from the worker, does not either.
    env.retain(|key, _| !key.starts_with("PASEO_"));
    env.extend(configured.clone());
    for key in PARENT_SESSION_ENV {
        env.remove(key);
    }
    apply_loopback_no_proxy(&mut env);
    if sdk {
        env.extend(session_env());
        apply_sdk_env(&mut env);
    }
    for key in RUNTIME_CONTROL_ENV {
        env.remove(key);
    }
    env
}

/// [`child_env`] of `launch`, over the daemon's environment.
pub(super) fn launch_env(
    launch: &paseo_provider::acp::Launch,
    sdk: bool,
) -> BTreeMap<String, String> {
    let mut inherited = inherited_env();
    for name in &launch.unset_env {
        inherited.remove(name);
    }
    child_env(inherited, &launch.env, sdk)
}

const READS_SESSION_STATE: &str = "CLAUDE_CODE_SDK_READS_SESSION_STATE";

/// The environment of a model discovery: `env` (a [`child_env`] without the SDK's changes) as
/// the SDK changes it for any process. A discovery sets no session options.
pub(super) fn discovery_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = env.clone();
    apply_sdk_env(&mut env);
    env
}

/// What the SDK changes for every process it starts (sdk.mjs `query` and `initialize`).
fn apply_sdk_env(env: &mut BTreeMap<String, String>) {
    env.insert("CLAUDE_AGENT_SDK_VERSION".into(), SDK_VERSION.into());
    // The SDK's default: only when no spelling of the name is set.
    if !env
        .keys()
        .any(|k| k.eq_ignore_ascii_case(READS_SESSION_STATE))
    {
        env.insert(READS_SESSION_STATE.into(), "1".into());
    }
    env.remove("NODE_OPTIONS");
    // `xe` in sdk.mjs: `1`, `true`, `yes` or `on`, trimmed and case-insensitive.
    let debugging = env.get("DEBUG_CLAUDE_AGENT_SDK").is_some_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if debugging {
        env.insert("DEBUG".into(), "1".into());
    } else {
        env.remove("DEBUG");
    }
    if cfg!(target_os = "linux")
        && let Some(path) = env.get_mut("LD_LIBRARY_PATH")
        && !path.is_empty()
    {
        *path = clean_library_path(path);
    }
    disable_bun_crash_reports(env);
}

/// `sG` in sdk.mjs: without the empty entries, which the loader reads as the working directory.
fn clean_library_path(path: &str) -> String {
    let separator = |c: char| matches!(c, ':' | ';' | '\n');
    let mut out = String::new();
    let mut rest = path.trim_matches(separator);
    while let Some(start) = rest.find(separator) {
        let (entry, tail) = rest.split_at(start);
        let next = tail.trim_start_matches(separator);
        let run = &tail[..tail.len() - next.len()];
        let first = run.chars().next().unwrap_or(':');
        out.push_str(entry);
        out.push(if run.chars().all(|c| c == first) {
            first
        } else {
            ':'
        });
        rest = next;
    }
    out.push_str(rest);
    if out.is_empty() {
        "/dev/null/none".into()
    } else {
        out
    }
}

/// The SDK turns Bun's crash reports off unless one of their variables has a value.
fn disable_bun_crash_reports(env: &mut BTreeMap<String, String>) {
    const REPORTING: &str = "BUN_ENABLE_CRASH_REPORTING";
    let named = |key: &str, name: &str| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            key == name
        }
    };
    let configured = env.iter().any(|(key, value)| {
        !value.is_empty() && (named(key, REPORTING) || named(key, "BUN_CRASH_REPORT_URL"))
    });
    if !configured {
        env.retain(|key, _| !named(key, REPORTING));
        env.insert(REPORTING.into(), "0".into());
    }
}

/// `applyLoopbackNoProxy` (provider-launch-config.ts), for the platform the daemon runs on.
fn apply_loopback_no_proxy(env: &mut BTreeMap<String, String>) {
    if cfg!(windows) {
        let keys: Vec<String> = env
            .keys()
            .filter(|k| k.to_lowercase() == "no_proxy")
            .cloned()
            .collect();
        let Some(active) = keys.last().cloned() else {
            env.insert("NO_PROXY".into(), merge_loopback_no_proxy(None));
            return;
        };
        for key in &keys[..keys.len() - 1] {
            env.remove(key);
        }
        let merged = merge_loopback_no_proxy(env.get(&active).map(String::as_str));
        env.insert(active, merged);
        return;
    }
    let upper = env.get("NO_PROXY").cloned();
    let lower = env.get("no_proxy").cloned();
    if let Some(value) = &upper {
        env.insert("NO_PROXY".into(), merge_loopback_no_proxy(Some(value)));
    }
    if let Some(value) = &lower {
        let merged = merge_loopback_no_proxy(Some(value));
        env.insert("no_proxy".into(), merged.clone());
        if upper.is_none() {
            env.insert("NO_PROXY".into(), merged);
        }
    }
    if upper.is_none() && lower.is_none() {
        env.insert("NO_PROXY".into(), merge_loopback_no_proxy(None));
    }
}

/// `mergeLoopbackNoProxyValue` (provider-launch-config.ts): the entries, with each missing
/// loopback host appended; a `*` entry leaves the list as it is.
fn merge_loopback_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<String> = existing
        .unwrap_or_default()
        .split(',')
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .collect();
    let normalized: std::collections::HashSet<String> = entries
        .iter()
        .map(|e| normalize_no_proxy_entry(e))
        .collect();
    if normalized.contains("*") {
        return entries.join(",");
    }
    for host in LOOPBACK_NO_PROXY {
        if !normalized.contains(host) {
            entries.push(host.into());
        }
    }
    entries.join(",")
}

fn normalize_no_proxy_entry(entry: &str) -> String {
    let trimmed = entry.trim().to_lowercase();
    match trimmed.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        Some(inner) => inner.to_string(),
        None => trimmed,
    }
}

/// `probeClaudeLaunchVersion` (query.ts) with `parseReportedClaudeVersion` (agent.ts): the
/// CLI's own version, trusted only when its output names itself Claude Code. Five seconds at
/// most, as the probe's `execCommand` allows.
pub(super) async fn probe_version(
    launch: &paseo_provider::acp::Launch,
    cwd: &Path,
) -> Option<String> {
    let env = launch_env(launch, false);
    let mut cmd = tokio::process::Command::new(&launch.command);
    cmd.args(&launch.args)
        .arg("--version")
        .current_dir(cwd)
        .env_clear()
        .envs(&env)
        .kill_on_drop(true);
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

/// The environment variables of a session's launch (agent.ts `buildSdkEnv`, and the SDK's for
/// `enableFileCheckpointing`).
fn session_env() -> [(String, String); 2] {
    [
        // Its "idle" closes an autonomous turn, as in TypeScript.
        ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
        ("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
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
///
/// `settings` are the flag settings of `buildCliOptions` (`OptionState::launch_settings`).
pub(super) fn options(
    s: &Session,
    mode: &str,
    external: &[Server],
    via_initialize: bool,
    settings: Option<Value>,
) -> Value {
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
    match s.opts.thinking.as_deref().unwrap_or("default") {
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
    if let Some(settings) = settings {
        options["settings"] = settings;
    }
    if let Some(model) = &s.opts.model {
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
    settings: Option<Value>,
) -> Vec<String> {
    argv::cli_args(&options(s, mode, external, via_initialize, settings))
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
    fn the_too_old_error_is_the_one_the_retry_matches() {
        let message = too_old_error(&json!("2.1.1"));
        assert_eq!(
            warnings::match_initialize_version_error(&message),
            Some(Some("2.1.1".to_string()))
        );
    }

    fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parent_session_and_runtime_control_variables_never_reach_the_cli() {
        let inherited = env_of(&[
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_SSE_PORT", "9"),
            ("PASEO_HOME", "/x"),
            ("ELECTRON_RUN_AS_NODE", "1"),
            ("NODE_OPTIONS", "--x"),
            ("DEBUG", "1"),
            ("PATH", "/bin"),
        ]);
        let configured = env_of(&[
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CLAUDE_AGENT_SDK_VERSION", "0.0.1"),
            ("ANTHROPIC_MODEL", "m"),
        ]);
        let env = child_env(inherited, &configured, true);
        for gone in [
            "CLAUDECODE",
            "CLAUDE_CODE_SSE_PORT",
            "CLAUDE_CODE_ENTRYPOINT",
            "PASEO_HOME",
            "ELECTRON_RUN_AS_NODE",
            "NODE_OPTIONS",
            "DEBUG",
        ] {
            assert!(!env.contains_key(gone), "{gone} reached the CLI");
        }
        assert_eq!(env["CLAUDE_AGENT_SDK_VERSION"], "0.3.354");
        assert_eq!(env["PATH"], "/bin");
        assert_eq!(env["ANTHROPIC_MODEL"], "m");
    }

    #[test]
    fn the_sdk_launch_sets_its_variables_and_the_probe_does_not() {
        let configured = env_of(&[("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "0")]);
        let sdk = child_env(BTreeMap::new(), &configured, true);
        assert_eq!(sdk["CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS"], "1");
        assert_eq!(sdk["CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"], "true");
        assert_eq!(sdk["CLAUDE_CODE_SDK_READS_SESSION_STATE"], "1");
        let probe = child_env(BTreeMap::new(), &configured, false);
        assert!(!probe.contains_key("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"));
        assert!(!probe.contains_key("CLAUDE_AGENT_SDK_VERSION"));
    }

    #[test]
    fn sdk_debugging_keeps_debug_only_when_its_flag_is_truthy() {
        let on = child_env(
            env_of(&[("DEBUG_CLAUDE_AGENT_SDK", " Yes ")]),
            &BTreeMap::new(),
            true,
        );
        assert_eq!(on["DEBUG"], "1");
        let off = child_env(
            env_of(&[("DEBUG_CLAUDE_AGENT_SDK", "no")]),
            &BTreeMap::new(),
            true,
        );
        assert!(!off.contains_key("DEBUG"));
    }

    #[test]
    fn loopback_hosts_join_the_no_proxy_lists() {
        let inherited = env_of(&[("NO_PROXY", "example.com")]);
        let env = child_env(inherited, &BTreeMap::new(), true);
        assert_eq!(env["NO_PROXY"], "example.com,127.0.0.1,localhost,::1");
        let bare = child_env(BTreeMap::new(), &BTreeMap::new(), true);
        assert_eq!(bare["NO_PROXY"], "127.0.0.1,localhost,::1");
        let lower = child_env(env_of(&[("no_proxy", "a.com")]), &BTreeMap::new(), true);
        assert_eq!(lower["no_proxy"], "a.com,127.0.0.1,localhost,::1");
        assert_eq!(lower["NO_PROXY"], "a.com,127.0.0.1,localhost,::1");
        let all = child_env(env_of(&[("NO_PROXY", "*")]), &BTreeMap::new(), true);
        assert_eq!(all["NO_PROXY"], "*");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_version_probe_runs_the_launch_with_its_own_arguments() {
        let script = r#"[ "$1" = --version ] && echo "2.1.357 (Claude Code)""#;
        let launch = paseo_provider::acp::Launch {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into(), "wrapper".into()],
            ..Default::default()
        };
        let version = probe_version(&launch, &std::env::temp_dir()).await;
        assert_eq!(version.as_deref(), Some("2.1.357"));
    }

    #[test]
    fn a_configured_session_state_flag_is_kept_in_any_spelling() {
        for name in [READS_SESSION_STATE, "claude_code_sdk_reads_session_state"] {
            let env = child_env(BTreeMap::new(), &env_of(&[(name, "0")]), true);
            assert_eq!(env[name], "0");
            assert_eq!(
                env.keys()
                    .filter(|k| k.eq_ignore_ascii_case(READS_SESSION_STATE))
                    .count(),
                1
            );
        }
    }

    const LIBRARY_PATHS: [(&str, &str); 8] = [
        ("/a:/b", "/a:/b"),
        (":/a::/b:", "/a:/b"),
        ("/a;;/b", "/a;/b"),
        ("/a:;/b;", "/a:/b"),
        ("/a\n\n/b\n/c", "/a\n/b\n/c"),
        ("/a;/b", "/a;/b"),
        (":", "/dev/null/none"),
        ("::;", "/dev/null/none"),
    ];

    /// Expected values from running `sG` of sdk.mjs in Node.
    #[test]
    fn a_library_path_loses_its_empty_entries() {
        for (path, clean) in LIBRARY_PATHS {
            assert_eq!(clean_library_path(path), clean, "{path:?}");
        }
    }

    #[test]
    fn bun_crash_reports_are_off_unless_configured() {
        const REPORTING: &str = "BUN_ENABLE_CRASH_REPORTING";
        let sdk =
            |configured: &[(&str, &str)]| child_env(BTreeMap::new(), &env_of(configured), true);
        assert_eq!(sdk(&[])[REPORTING], "0");
        assert_eq!(sdk(&[(REPORTING, "")])[REPORTING], "0");
        assert_eq!(sdk(&[(REPORTING, "1")])[REPORTING], "1");
        assert!(!sdk(&[("BUN_CRASH_REPORT_URL", "http://x")]).contains_key(REPORTING));
        assert!(!child_env(BTreeMap::new(), &BTreeMap::new(), false).contains_key(REPORTING));
    }
}
