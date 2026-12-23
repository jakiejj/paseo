//! Port of SDK 0.3.354 ProcessTransport.initialize (sdk.mjs:264). Query (line 272)
//! separates in-process SDK servers before this step.
//! agent.ts:4884–4955 supplies canUseTool and an explicit executable, so there
//! is no alternate prompt tool or implicit resume startup handshake.
//! resolveThinkingConfig (agent.ts:4703) never enables token budgets.
//! The base options and strict provider schema (options.ts:46–92) omit skills
//! (dyt), tools, plugins, channels, agent selection, betas, schema, turn/task/
//! cost limits, fallback model, permission prompts, continue, strict MCP,
//! hook events, session mirror, project root, fork/resume offsets and managed
//! settings. Hooks and agents travel in initialize. Debug flags and m7 depend
//! on debug options or process state outside this worker's launch inputs.
//! Internal argsInEnvironment is unset (agent.ts:4884–4955).
//! AO (formerly O7) only shallow-copies extraArgs here. Sandbox merging is out of scope.
//! Pass records as Object.entries arrays, including server fields and headers/
//! env. The workspace's serde_json::Map would sort them before JSON.stringify.

use serde_json::Value;

/// SDK At (formerly rt).
fn rt(flag: &str, value: &str) -> String {
    format!("{flag}={value}")
}

/// SDK TO (formerly eb). After an ASCII hyphen, any further code unit forces one argument.
fn eb(args: &mut Vec<String>, flag: &str, value: &str) {
    if value.len() > 1 && value.starts_with('-') {
        args.push(rt(flag, value));
    } else {
        args.extend([flag.to_owned(), value.to_owned()]);
    }
}

/// SDK Zue (formerly w7). Extra argument values are strings or null (agent.ts:5037).
fn w7(args: &mut Vec<String>, key: &str, value: &Value) {
    let flag = format!("--{key}");
    if value.is_null() {
        args.push(flag);
    } else {
        eb(args, &flag, string(value));
    }
}

fn string(value: &Value) -> &str {
    value.as_str().expect("string in Claude launch options")
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn strings(value: &Value) -> Vec<&str> {
    items(value).iter().map(string).collect()
}

/// SDK ee (JSON.stringify) on records already in JS enumeration order.
fn object(entries: &Value, encode: impl Fn(&str, &Value) -> String) -> String {
    let fields = items(entries)
        .iter()
        .map(|pair| format!("{}:{}", pair[0], encode(string(&pair[0]), &pair[1])))
        .collect::<Vec<_>>();
    format!("{{{}}}", fields.join(","))
}

fn plain(_: &str, value: &Value) -> String {
    value.to_string()
}

fn mcp_config(servers: &Value) -> String {
    let servers = object(servers, |_, fields| {
        object(fields, |key, value| match key {
            "headers" | "env" => object(value, plain),
            _ => value.to_string(),
        })
    });
    format!(r#"{{"mcpServers":{servers}}}"#)
}

/// SDK pyt (formerly _rt), case-sensitive even for a Windows executable.
fn native(path: &str) -> bool {
    ![".js", ".mjs", ".tsx", ".ts", ".jsx"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Build the spawn callback's args (cn), excluding the command itself.
/// Takes the adapter's CliArgsOptions with records represented as ordered pairs.
/// HTTP headers and stdio environment values can appear verbatim. Never log argv.
#[allow(
    dead_code,
    reason = "launch.rs still uses its original builder until the native launch integration"
)]
pub(super) fn cli_args(options: &Value) -> Vec<String> {
    let mut args: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ]
    .map(String::from)
    .into();
    let push_string = |args: &mut Vec<String>, flag: &str, value: &Value| {
        if let Some(s) = value.as_str().filter(|s| !s.is_empty()) {
            args.push(rt(flag, s));
        }
    };
    let thinking = &options["thinking"];
    match thinking["type"].as_str() {
        Some("disabled") => args.push("--thinking=disabled".into()),
        Some("adaptive") => {
            args.push("--thinking=adaptive".into());
            push_string(&mut args, "--thinking-display", &thinking["display"]);
        }
        _ => {}
    }
    push_string(&mut args, "--effort", &options["effort"]);
    push_string(&mut args, "--model", &options["model"]);
    args.push("--permission-prompt-tool=stdio".into());
    push_string(&mut args, "--resume", &options["resume"]);
    // query defaults MCP to initialize, and the other three deliveries to argv.
    // A remote SDK URL cannot read settings or servers from a startup request.
    let executable_args = strings(&options["executableArgs"]);
    let sdk_url = items(&options["extraArgs"]).iter().any(|pair| {
        let key = string(&pair[0]);
        key == "sdk-url" || key.starts_with("sdk-url=")
    }) || executable_args
        .iter()
        .any(|a| *a == "--sdk-url" || a.starts_with("--sdk-url="));
    let via_settings =
        options["settingsViaInitialize"] == true && options["settings"].is_array() && !sdk_url;
    let via_tools = options["disallowedToolsViaInitialize"] == true
        && !items(&options["disallowedTools"]).is_empty();
    let via_dirs = options["additionalDirectoriesViaInitialize"] == true
        && !items(&options["additionalDirectories"]).is_empty();
    for key in ["allowedTools", "disallowedTools"] {
        let tools = strings(&options[key]);
        if !(tools.is_empty() || key == "disallowedTools" && via_tools) {
            args.push(rt(&format!("--{key}"), &tools.join(",")));
        }
    }
    let servers = &options["mcpServers"];
    let via_mcp =
        options["mcpServersViaInitialize"] != false && !items(servers).is_empty() && !sdk_url;
    if !items(servers).is_empty() && !via_mcp {
        eb(&mut args, "--mcp-config", &mcp_config(servers));
    }
    if let Some(sources) = options.get("settingSources") {
        args.push(rt("--setting-sources", &strings(sources).join(",")));
    }
    push_string(&mut args, "--permission-mode", &options["permissionMode"]);
    if options["allowDangerouslySkipPermissions"] == true {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    if options["includePartialMessages"] == true {
        args.push("--include-partial-messages".into());
    }
    if !via_dirs {
        for dir in strings(&options["additionalDirectories"]) {
            args.push(rt("--add-dir", dir));
        }
    }
    let mut fields = Vec::new();
    if via_settings {
        fields.push("settings");
    }
    if via_tools {
        fields.push("disallowedTools");
    }
    if via_dirs {
        fields.push("additionalDirectories");
    }
    if via_mcp || !fields.is_empty() {
        args.push("--await-initialize".into());
    }
    push_string(&mut args, "--session-id", &options["sessionId"]);
    if options["persistSession"] == false {
        args.push("--no-session-persistence".into());
    }

    if !fields.is_empty() {
        args.push(rt("--initialize-fields", &fields.join(",")));
    }
    // ne.settings overwrites an existing key without changing its position.
    let settings = options
        .get("settings")
        .filter(|_| !via_settings)
        .map(|s| Value::String(object(s, plain)));
    let mut pending = settings.as_ref();
    for pair in items(&options["extraArgs"]) {
        let key = string(&pair[0]);
        let value = if key == "settings" {
            pending.take().unwrap_or(&pair[1])
        } else {
            &pair[1]
        };
        w7(&mut args, key, value);
    }
    if let Some(value) = pending {
        w7(&mut args, "settings", value);
    }
    let mut cn: Vec<_> = executable_args.into_iter().map(String::from).collect();
    let path = string(&options["pathToClaudeCodeExecutable"]);
    if !native(path) {
        cn.push(path.to_owned());
    }
    cn.extend(args);
    cn
}

#[cfg(test)]
mod tests {
    use super::cli_args;
    use serde_json::{Value, json};

    // Captured from sdk.mjs query with a fake spawnClaudeCodeProcess.
    // Share only contiguous, verbatim runs of arguments across fixtures.
    fn check(changes: Value, expected: &[&[&str]]) -> Vec<String> {
        let mut input = json!({
            "pathToClaudeCodeExecutable": "/fixture/claude",
            "permissionMode": "default",
            "allowDangerouslySkipPermissions": true,
            "includePartialMessages": true,
            "settingSources": ["user", "project", "local"],
            "extraArgs": [["replay-user-messages", null]],
            "allowedTools": [],
            "disallowedTools": [],
        });
        input
            .as_object_mut()
            .unwrap()
            .extend(changes.as_object().unwrap().clone());
        let actual = cli_args(&input);
        assert_eq!(actual, expected.concat());
        actual
    }

    const STREAM: &[&str] = &[
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ];
    const PERMISSIONS: &[&str] = &[
        "--permission-prompt-tool=stdio",
        "--setting-sources=user,project,local",
        "--permission-mode=default",
        "--allow-dangerously-skip-permissions",
        "--include-partial-messages",
    ];
    const SOURCES: &[&str] = &[
        "--setting-sources=user,project,local",
        "--permission-mode=default",
        "--allow-dangerously-skip-permissions",
        "--include-partial-messages",
    ];
    const REPLAY: &[&str] = &["--replay-user-messages"];

    #[test]
    fn defaults() {
        check(json!({}), &[STREAM, PERMISSIONS, REPLAY]);
    }

    #[test]
    fn dirs() {
        check(
            json!({"additionalDirectories": ["a", "b"]}),
            &[STREAM, PERMISSIONS, &["--add-dir=a", "--add-dir=b"], REPLAY],
        );
    }

    #[test]
    fn ordered_argv() {
        check(
            json!({
                "extraArgs": [["2", "two"], ["10", "ten"], ["z", "ok"], ["replay-user-messages", null]],
                "mcpServersViaInitialize": false,
                "mcpServers": [
                    ["web", [
                        ["type", "http"],
                        ["url", "https://example.invalid/mcp"],
                        ["headers", [["X-Test", "fixture-value"]]],
                    ]],
                    ["local", [
                        ["type", "stdio"],
                        ["command", "fixture"],
                        ["args", ["-p", "hello"]],
                        ["env", [["LANG", "C"]]],
                    ]],
                ],
            }),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--mcp-config",
                    r#"{"mcpServers":{"web":{"type":"http","url":"https://example.invalid/mcp","headers":{"X-Test":"fixture-value"}},"local":{"type":"stdio","command":"fixture","args":["-p","hello"],"env":{"LANG":"C"}}}}"#,
                ],
                SOURCES,
                &["--2", "two", "--10", "ten", "--z", "ok"],
                REPLAY,
            ],
        );
    }

    #[test]
    fn ordered() {
        check(
            json!({
                "extraArgs": [["2", "two"], ["10", "ten"], ["z", "ok"], ["replay-user-messages", null]],
                "mcpServers": [
                    ["web", [
                        ["type", "http"],
                        ["url", "https://example.invalid/mcp"],
                        ["headers", [["X-Test", "fixture-value"]]],
                    ]],
                    ["local", [
                        ["type", "stdio"],
                        ["command", "fixture"],
                        ["args", ["-p", "hello"]],
                        ["env", [["LANG", "C"]]],
                    ]],
                ],
            }),
            &[
                STREAM,
                PERMISSIONS,
                &[
                    "--await-initialize",
                    "--2",
                    "two",
                    "--10",
                    "ten",
                    "--z",
                    "ok",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn effort_low() {
        check(
            json!({"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "low"}),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=low",
                ],
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn effort_medium() {
        check(
            json!({"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "medium"}),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=medium",
                ],
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn effort_high() {
        check(
            json!({"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "high"}),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=high",
                ],
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn effort_max() {
        check(
            json!({"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "max"}),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=max",
                ],
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn effort_xhigh() {
        check(
            json!({"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "xhigh"}),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=xhigh",
                ],
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn off() {
        check(
            json!({"thinking": {"type": "disabled"}}),
            &[STREAM, &["--thinking=disabled"], PERMISSIONS, REPLAY],
        );
    }

    #[test]
    fn ultracode() {
        check(
            json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "effort": "xhigh",
                "settings": [["ultracode", true]],
            }),
            &[
                STREAM,
                &[
                    "--thinking=adaptive",
                    "--thinking-display=summarized",
                    "--effort=xhigh",
                ],
                PERMISSIONS,
                REPLAY,
                &["--settings", r#"{"ultracode":true}"#],
            ],
        );
    }

    #[test]
    fn model() {
        check(
            json!({"model": "sonnet"}),
            &[STREAM, &["--model=sonnet"], PERMISSIONS, REPLAY],
        );
    }

    #[test]
    fn plan() {
        check(
            json!({"permissionMode": "plan"}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--setting-sources=user,project,local",
                    "--permission-mode=plan",
                    "--allow-dangerously-skip-permissions",
                    "--include-partial-messages",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn accept_edits() {
        check(
            json!({"permissionMode": "acceptEdits"}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--setting-sources=user,project,local",
                    "--permission-mode=acceptEdits",
                    "--allow-dangerously-skip-permissions",
                    "--include-partial-messages",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn auto_mode() {
        check(
            json!({"permissionMode": "auto"}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--setting-sources=user,project,local",
                    "--permission-mode=auto",
                    "--allow-dangerously-skip-permissions",
                    "--include-partial-messages",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn bypass() {
        check(
            json!({"permissionMode": "bypassPermissions"}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--setting-sources=user,project,local",
                    "--permission-mode=bypassPermissions",
                    "--allow-dangerously-skip-permissions",
                    "--include-partial-messages",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn resume() {
        check(
            json!({"resume": "11111111-2222-4333-8444-555555555555"}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--resume=11111111-2222-4333-8444-555555555555",
                ],
                SOURCES,
                REPLAY,
            ],
        );
    }

    #[test]
    fn fresh() {
        check(
            json!({"sessionId": "11111111-2222-4333-8444-555555555555"}),
            &[
                STREAM,
                PERMISSIONS,
                &["--session-id=11111111-2222-4333-8444-555555555555"],
                REPLAY,
            ],
        );
    }

    #[test]
    fn http_argv() {
        let actual = check(
            json!({
                "mcpServersViaInitialize": false,
                "mcpServers": [
                    ["web", [
                        ["type", "http"],
                        ["url", "https://example.invalid/mcp"],
                        ["headers", [["X-Test", "fixture-value"]]],
                    ]],
                ],
            }),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--mcp-config",
                    r#"{"mcpServers":{"web":{"type":"http","url":"https://example.invalid/mcp","headers":{"X-Test":"fixture-value"}}}}"#,
                ],
                SOURCES,
                REPLAY,
            ],
        );
        assert!(
            actual
                .windows(2)
                .any(|pair| pair[0] == "--mcp-config" && pair[1].contains("fixture-value"))
        );
    }

    #[test]
    fn http() {
        check(
            json!({
                "mcpServers": [
                    ["web", [
                        ["type", "http"],
                        ["url", "https://example.invalid/mcp"],
                        ["headers", [["X-Test", "fixture-value"]]],
                    ]],
                ],
            }),
            &[STREAM, PERMISSIONS, &["--await-initialize"], REPLAY],
        );
    }

    #[test]
    fn stdio_argv() {
        check(
            json!({
                "mcpServersViaInitialize": false,
                "mcpServers": [
                    ["local", [
                        ["type", "stdio"],
                        ["command", "fixture"],
                        ["args", ["-p", "hello"]],
                        ["env", [["LANG", "C"]]],
                    ]],
                ],
            }),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--mcp-config",
                    r#"{"mcpServers":{"local":{"type":"stdio","command":"fixture","args":["-p","hello"],"env":{"LANG":"C"}}}}"#,
                ],
                SOURCES,
                REPLAY,
            ],
        );
    }

    #[test]
    fn stdio() {
        check(
            json!({
                "mcpServers": [
                    ["local", [
                        ["type", "stdio"],
                        ["command", "fixture"],
                        ["args", ["-p", "hello"]],
                        ["env", [["LANG", "C"]]],
                    ]],
                ],
            }),
            &[STREAM, PERMISSIONS, &["--await-initialize"], REPLAY],
        );
    }

    #[test]
    fn empty() {
        check(json!({"mcpServers": []}), &[STREAM, PERMISSIONS, REPLAY]);
    }

    #[test]
    fn initialize() {
        check(
            json!({
                "mcpServers": [
                    ["web", [
                        ["type", "http"],
                        ["url", "https://example.invalid/mcp"],
                        ["headers", [["X-Test", "fixture-value"]]],
                    ]],
                    ["local", [
                        ["type", "stdio"],
                        ["command", "fixture"],
                        ["args", ["-p", "hello"]],
                        ["env", [["LANG", "C"]]],
                    ]],
                ],
                "mcpServersViaInitialize": true,
            }),
            &[STREAM, PERMISSIONS, &["--await-initialize"], REPLAY],
        );
    }

    #[test]
    fn fast() {
        check(
            json!({"settings": [["fastMode", true]]}),
            &[
                STREAM,
                PERMISSIONS,
                REPLAY,
                &["--settings", r#"{"fastMode":true}"#],
            ],
        );
    }

    #[test]
    fn slow() {
        check(
            json!({"settings": [["fastMode", false]]}),
            &[
                STREAM,
                PERMISSIONS,
                REPLAY,
                &["--settings", r#"{"fastMode":false}"#],
            ],
        );
    }

    #[test]
    fn internal() {
        check(
            json!({"settings": [["fastMode", false], ["ultracode", true], ["disableAllHooks", true]]}),
            &[
                STREAM,
                PERMISSIONS,
                REPLAY,
                &[
                    "--settings",
                    r#"{"fastMode":false,"ultracode":true,"disableAllHooks":true}"#,
                ],
            ],
        );
    }

    #[test]
    fn tools() {
        check(
            json!({"allowedTools": ["Read", "Write"], "disallowedTools": ["Bash", "Agent"]}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--allowedTools=Read,Write",
                    "--disallowedTools=Bash,Agent",
                ],
                SOURCES,
                REPLAY,
            ],
        );
    }

    #[test]
    fn partial_off() {
        check(
            json!({"includePartialMessages": false}),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--setting-sources=user,project,local",
                    "--permission-mode=default",
                    "--allow-dangerously-skip-permissions",
                ],
                REPLAY,
            ],
        );
    }

    #[test]
    fn transient() {
        check(
            json!({"persistSession": false}),
            &[STREAM, PERMISSIONS, &["--no-session-persistence"], REPLAY],
        );
    }

    #[test]
    fn script() {
        check(
            json!({"pathToClaudeCodeExecutable": "/fixture/cli.mjs", "executableArgs": ["--trace-warnings"]}),
            &[
                &["--trace-warnings", "/fixture/cli.mjs"],
                STREAM,
                PERMISSIONS,
                REPLAY,
            ],
        );
    }

    #[test]
    fn extra() {
        check(
            json!({"extraArgs": [["replay-user-messages", null], ["foo", "-test"], ["bar", "-"], ["empty", ""]]}),
            &[
                STREAM,
                PERMISSIONS,
                REPLAY,
                &["--foo=-test", "--bar", "-", "--empty", ""],
            ],
        );
    }

    #[test]
    fn settings_override() {
        check(
            json!({
                "extraArgs": [["settings", "old"], ["replay-user-messages", null]],
                "settings": [["fastMode", true]],
            }),
            &[
                STREAM,
                PERMISSIONS,
                &["--settings", r#"{"fastMode":true}"#],
                REPLAY,
            ],
        );
    }

    #[test]
    fn fields() {
        check(
            json!({
                "disallowedTools": ["Bash"],
                "sessionId": "11111111-2222-4333-8444-555555555555",
                "settings": [["fastMode", true]],
                "additionalDirectories": ["abc"],
                "persistSession": false,
                "settingsViaInitialize": true,
                "disallowedToolsViaInitialize": true,
                "additionalDirectoriesViaInitialize": true,
            }),
            &[
                STREAM,
                PERMISSIONS,
                &[
                    "--await-initialize",
                    "--session-id=11111111-2222-4333-8444-555555555555",
                    "--no-session-persistence",
                    "--initialize-fields=settings,disallowedTools,additionalDirectories",
                    "--replay-user-messages",
                ],
            ],
        );
    }

    #[test]
    fn sdk_url() {
        check(
            json!({
                "extraArgs": [["replay-user-messages", null], ["sdk-url", "ws://example.invalid"]],
                "mcpServers": [["web", [["type", "http"], ["url", "https://example.invalid/mcp"], ["headers", [["X-Test", "fixture-value"]]]]]],
            }),
            &[
                STREAM,
                &[
                    "--permission-prompt-tool=stdio",
                    "--mcp-config",
                    "{\"mcpServers\":{\"web\":{\"type\":\"http\",\"url\":\"https://example.invalid/mcp\",\"headers\":{\"X-Test\":\"fixture-value\"}}}}",
                ],
                SOURCES,
                REPLAY,
                &["--sdk-url", "ws://example.invalid"],
            ],
        );
    }
}
