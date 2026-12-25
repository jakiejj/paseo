//! Translated from `plugins/antigravity-provider/server/provider.test.ts`.
// The fake `agy` is a shell script, so the tests that run it are unix-only.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use paseo_plugin::{CommandKind, ProviderLaunch, ToolCall, ToolCallContext};
use serde_json::{Value, json};

use super::{Antigravity, is_relayed_subagent_call, parse_semver_triplet, provider, version_of};

#[test]
fn relayed_subagent_calls_are_recognized_by_id() {
    for relayed in [
        "277a0473-70f4-44e7-8ba7-2c24228b71df:call_8302772568382536906",
        "277A0473-70F4-44E7-8BA7-2C24228B71DF:x",
        "277a0473-70f4-44e7-8ba7-2c24228b71df:a:b",
    ] {
        assert!(is_relayed_subagent_call(relayed), "{relayed}");
    }
    for own in [
        "call_14389259621460517779",
        "277a0473-70f4-44e7-8ba7-2c24228b71df:",
        "277a0473-70f4-44e7-8ba7-2c24228b71df",
        "277a0473-70f4-44e7-8ba7:call_1",
        "277a0473-70f4-44e7-8ba7-2c24228b71dg:call_1",
        "x277a0473-70f4-44e7-8ba7-2c24228b71df:call_1",
    ] {
        assert!(!is_relayed_subagent_call(own), "{own}");
    }
}

#[test]
fn keeps_relayed_subagent_calls_out_and_waits_for_the_load_replay() {
    let p = provider();
    let null = Value::Null;
    let view = |id: &'static str| ToolCall {
        id,
        name: Some("run_command"),
        kind: "execute",
        title: "Run cat /etc/hostname",
        status: "pending",
        input: &null,
        output: &null,
        locations: &[],
        tool_name: None,
    };
    assert!(p.include_tool_call(&view("call_14389259621460517779")));
    assert!(!p.include_tool_call(&view(
        "277a0473-70f4-44e7-8ba7-2c24228b71df:call_8302772568382536906"
    )));
    assert_eq!(
        p.load_replay_quiet_period(),
        Some(std::time::Duration::from_millis(200))
    );
}

/// TS `autoAcceptMode` in `createAntigravityProvider`.
#[test]
fn full_access_is_the_default_unattended_mode_over_agy_default() {
    let auto = provider()
        .auto_accept_mode()
        .expect("Antigravity has Full access");
    assert_eq!(auto.native_mode, "default");
    assert_eq!(auto.mode.id, "full-access");
    assert_eq!(auto.mode.name, "Full access");
    assert_eq!(
        auto.mode.description.as_deref(),
        Some("Approve tool requests without asking.")
    );
    assert!(auto.mode.is_default);
    assert_eq!(auto.mode.icon.as_deref(), Some("ShieldOff"));
    assert_eq!(auto.mode.color_tier.as_deref(), Some("dangerous"));
}

/// A fake `agy` shell script in a temp dir. Every run appends its arguments to `requests.log`.
struct Fake {
    _dir: tempfile::TempDir,
    exe: PathBuf,
    log: PathBuf,
}

impl Fake {
    fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("agy");
        let log = dir.path().join("requests.log");
        let fake = Self {
            _dir: dir,
            exe,
            log,
        };
        fake.write(body);
        fake
    }

    fn write(&self, body: &str) {
        let script = format!("#!/bin/sh\necho \"$*\" >> \"$CAPTURE\"\n{body}\n");
        std::fs::write(&self.exe, script).expect("write fake agy");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.exe, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake agy");
        }
    }

    fn launch(&self, extra_env: &[(&str, &str)]) -> ProviderLaunch {
        let mut env = BTreeMap::from([("CAPTURE".to_string(), path_str(&self.log))]);
        for (k, v) in extra_env {
            env.insert(k.to_string(), v.to_string());
        }
        ProviderLaunch {
            command: path_str(&self.exe),
            args: vec!["acp".into()],
            env,
            ..Default::default()
        }
    }

    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

const VERSIONED: &str = r#"case "$*" in *--version*) echo "1.5.18"; exit 0;; esac; exit 1"#;

#[test]
fn launches_agy_acp() {
    let p = provider();
    assert_eq!(p.id(), "antigravity");
    assert_eq!(p.name(), "Antigravity");
    assert_eq!(p.launches(), vec![ProviderLaunch::new("agy", &["acp"])]);
    assert!(p.thinking_per_model());
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_agy_older_than_1_5_1_without_spawning_agy_acp() {
    let fake = Fake::new(
        r#"case "$*" in *acp*) exit 1;; esac
case "$*" in *--version*) echo "1.5.0";; esac"#,
    );
    let status = provider().status(Some(&fake.launch(&[]))).await;
    assert!(!status.available);
    assert_eq!(
        status.diagnostic.as_deref(),
        Some(
            "Antigravity CLI 1.5.0 is older than 1.5.1. Update Antigravity CLI to 1.5.1 or later (earlier versions restrict model access for ACP clients).\nSSH session: no\nSign-in: can differ from agy over SSH"
        )
    );
    assert_eq!(fake.invocations(), ["--version"]);
}

#[cfg(unix)]
#[tokio::test]
async fn memoizes_agy_version_by_binary_stat() {
    let fake = Fake::new(r#"case "$*" in *--version*) echo "1.5.18";; esac"#);
    let p = provider();
    let launch = fake.launch(&[]);
    assert!(p.status(Some(&launch)).await.available);
    assert!(p.status(Some(&launch)).await.available);
    assert_eq!(fake.invocations().len(), 1);

    // Modifying the binary invalidates the stat-keyed cache.
    fake.write(r#"case "$*" in *--version*) echo "1.5.0";; esac"#);
    let status = p.status(Some(&launch)).await;
    assert!(!status.available);
    assert!(
        status
            .diagnostic
            .expect("a diagnostic")
            .contains("1.5.0 is older than 1.5.1")
    );
    assert_eq!(fake.invocations().len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn says_agy_runs_outside_ssh_without_ssh_variables() {
    let fake = Fake::new(VERSIONED);
    let status = provider().status(Some(&fake.launch(&[]))).await;
    assert!(status.available);
    assert_eq!(
        status.diagnostic.as_deref(),
        Some("SSH session: no\nSign-in: can differ from agy over SSH")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn says_agy_runs_in_ssh_with_each_ssh_variable() {
    let fake = Fake::new(VERSIONED);
    for var in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
        let status = provider().status(Some(&fake.launch(&[(var, "set")]))).await;
        assert!(status.available, "{var}");
        assert_eq!(
            status.diagnostic,
            Some(format!(
                "SSH session: yes ({var})\nSign-in: can differ from agy outside SSH"
            ))
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reports_ssh_session_when_version_fails() {
    let fake = Fake::new("exit 1");
    let status = provider()
        .status(Some(&fake.launch(&[("SSH_CONNECTION", "set")])))
        .await;
    assert!(!status.available);
    assert_eq!(
        status.diagnostic.as_deref(),
        Some(
            "Antigravity CLI did not report its version. Install Antigravity 1.5.1 or later.\nSSH session: yes (SSH_CONNECTION)\nSign-in: can differ from agy outside SSH"
        )
    );
}

#[tokio::test]
async fn not_installed_asks_to_install() {
    let status = provider().status(None).await;
    assert!(!status.available);
    assert_eq!(
        status.diagnostic.as_deref(),
        Some("Install Antigravity 1.5.1 or later.")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reads_the_version_agy_prints() {
    let fake = Fake::new(r#"[ "$1" = "--version" ] && echo "Antigravity CLI 1.6.2""#);
    let version = Antigravity::default()
        .version(&fake.launch(&[]))
        .await
        .expect("agy --version runs");
    assert_eq!(version.as_deref(), Some("1.6.2"));
}

/// A wrapper launch (`[sh, script, acp]`) runs `sh script --version`.
#[cfg(unix)]
#[tokio::test]
async fn runs_version_through_a_wrapper() {
    let fake = Fake::new(VERSIONED);
    let mut launch = fake.launch(&[]);
    launch.args = vec![launch.command.clone(), "acp".into()];
    launch.command = "/bin/sh".into();
    assert!(provider().status(Some(&launch)).await.available);
    assert_eq!(fake.invocations(), ["--version"]);
}

#[test]
fn parses_versions() {
    assert_eq!(version_of("1.5.18\n").as_deref(), Some("1.5.18"));
    assert_eq!(
        version_of("Antigravity CLI 1.6.2-beta.1 (abc)\n").as_deref(),
        Some("1.6.2-beta.1")
    );
    assert_eq!(version_of("dev build\nmore").as_deref(), Some("dev build"));
    assert_eq!(version_of("  \n"), None);
    assert_eq!(parse_semver_triplet("1.5.18"), Some([1, 5, 18]));
    assert_eq!(parse_semver_triplet("v1.5.0"), None);
    assert_eq!(parse_semver_triplet("agy 10.0.1-rc"), Some([10, 0, 1]));
    assert_eq!(parse_semver_triplet("dev build"), None);
}

#[test]
fn separates_skills_from_built_in_commands() {
    let p = provider();
    for name in [
        "goal", "compact", "schedule", "browser", "plan", "grill-me", "teamwork", "learn", "boost",
    ] {
        assert_eq!(p.command_kind(name), Some(CommandKind::Command), "{name}");
    }
    for name in ["agy-customizations", "antigravity-guide", "diagnose"] {
        assert_eq!(p.command_kind(name), Some(CommandKind::Skill), "{name}");
    }
}

// ------------------------------------------------------------- tool calls

struct Call {
    name: &'static str,
    kind: &'static str,
    input: Value,
    output: Value,
    locations: Vec<String>,
}

impl Call {
    fn new(name: &'static str, kind: &'static str, input: Value) -> Self {
        Self {
            name,
            kind,
            input,
            output: Value::Null,
            locations: vec![],
        }
    }

    fn view(&self) -> ToolCall<'_> {
        ToolCall {
            id: "t",
            name: Some(self.name),
            kind: self.kind,
            title: "",
            status: "completed",
            input: &self.input,
            output: &self.output,
            locations: &self.locations,
            tool_name: None,
        }
    }

    fn map(&self, servers: &[String]) -> (Option<String>, Option<Value>) {
        let cx = ToolCallContext {
            mcp_servers: servers,
        };
        match provider().tool_call(&self.view(), &cx) {
            Some(p) => (p.name, p.detail),
            None => (None, None),
        }
    }
}

#[test]
fn maps_run_command_to_a_shell() {
    let mut call = Call::new(
        "run_command",
        "execute",
        json!({"CommandLine": "printf test; exit 7", "WaitMsBeforeAsync": 5000, "toolSummary": "Run exit code test"}),
    );
    // Running: no output yet.
    assert_eq!(
        call.map(&[]).1,
        Some(json!({"type": "shell", "command": "printf test; exit 7"}))
    );
    call.output =
        json!({"output": "Command exited with code 7.\n\nCommand output:\ntest", "exit_code": 7});
    assert_eq!(
        call.map(&[]),
        (
            None,
            Some(json!({
                "type": "shell",
                "command": "printf test; exit 7",
                "output": "Command exited with code 7.\n\nCommand output:\ntest",
                "exit_code": 7,
            }))
        )
    );
}

#[test]
fn maps_reads_with_their_line_range() {
    let mut call = Call::new(
        "read_file",
        "read",
        json!({"Path": "/repo/probe.txt", "StartLine": 2, "EndLine": 2}),
    );
    call.locations = vec!["/repo/probe.txt".into()];
    assert_eq!(
        call.map(&[]).1,
        Some(json!({"type": "read", "file_path": "/repo/probe.txt", "offset": 2, "limit": 1}))
    );
    // Without a location the input's path; an end before the start gives no limit.
    let call = Call::new(
        "view_file",
        "read",
        json!({"Path": "/repo/a.txt", "StartLine": 5, "EndLine": 3}),
    );
    assert_eq!(
        call.map(&[]).1,
        Some(json!({"type": "read", "file_path": "/repo/a.txt", "offset": 5}))
    );
    // A read with no path anywhere keeps the daemon's reading.
    assert_eq!(Call::new("read_file", "read", json!({})).map(&[]).1, None);
}

#[test]
fn maps_write_file_to_a_write() {
    let mut call = Call::new(
        "write_file",
        "edit",
        json!({"Path": "/repo/probe.txt", "Content": "alpha\nbeta\ngamma\n", "Overwrite": true}),
    );
    call.output = json!({});
    assert_eq!(
        call.map(&[]).1,
        Some(
            json!({"type": "write", "file_path": "/repo/probe.txt", "content": "alpha\nbeta\ngamma\n"})
        )
    );
}

#[test]
fn leaves_edits_to_the_daemon() {
    let call = Call::new(
        "edit_file",
        "edit",
        json!({"Path": "/repo/probe.txt", "Target": "beta", "Replacement": "delta"}),
    );
    assert_eq!(call.map(&[]), (None, None));
}

#[test]
fn maps_search_web_to_a_web_search() {
    let call = Call::new(
        "search_web",
        "search",
        json!({"query": "IANA example domains"}),
    );
    assert_eq!(
        call.map(&[]).1,
        Some(json!({"type": "search", "tool_name": "web_search", "query": "IANA example domains"}))
    );
}

#[test]
fn splits_mcp_calls_into_server_and_tool() {
    let servers = ["paseo_get".to_string(), "local_tools".to_string()];
    let paseo = Call::new(
        "mcp_paseo_send_agent_prompt",
        "other",
        json!({"agentId": "agent-1", "prompt": "Hello", "toolSummary": "Send message"}),
    );
    assert_eq!(
        paseo.map(&servers),
        (
            Some("paseo.send_agent_prompt".into()),
            Some(
                json!({"type": "unknown", "input": {"agentId": "agent-1", "prompt": "Hello"}, "output": null})
            )
        )
    );
    let mcp = Call::new(
        "mcp_local_tools_echo_message",
        "other",
        json!({"message": "hello", "toolSummary": "Echo message hello"}),
    );
    assert_eq!(
        mcp.map(&servers),
        (
            Some("local_tools.echo_message".into()),
            Some(json!({"type": "unknown", "input": {"message": "hello"}, "output": null}))
        )
    );
    let mcp_of = |c: &Call| {
        let cx = ToolCallContext {
            mcp_servers: &servers,
        };
        provider()
            .tool_call(&c.view(), &cx)
            .and_then(|p| p.mcp)
            .map(|m| (m.server, m.tool))
    };
    assert_eq!(
        mcp_of(&paseo),
        Some(("paseo".into(), "send_agent_prompt".into()))
    );
    assert_eq!(
        mcp_of(&mcp),
        Some(("local_tools".into(), "echo_message".into()))
    );
    // `paseo` and `paseo_get` both prefix it: the wire name stays.
    let ambiguous = Call::new(
        "mcp_paseo_get_agent_status",
        "other",
        json!({"agentId": "agent-1", "toolSummary": "Get agent status"}),
    );
    assert_eq!(
        ambiguous.map(&servers),
        (
            Some("mcp_paseo_get_agent_status".into()),
            Some(json!({"type": "unknown", "input": {"agentId": "agent-1"}, "output": null}))
        )
    );
    // Two servers could own this name, so Paseo claims neither.
    assert_eq!(mcp_of(&ambiguous), None);
}

// agy names an MCP call in `name` (1.5.25) or inside a `call_mcp_tool` wrapper (1.5.16).
#[test]
fn names_wrapped_mcp_calls_by_server_and_tool() {
    let servers = ["test_mcp".to_string()];
    let cx = ToolCallContext {
        mcp_servers: &servers,
    };
    let wrapped = Call::new(
        "call_mcp_tool",
        "execute",
        json!({"ServerName": "test_mcp", "ToolName": "echo_ping", "Arguments": {"message": "hello"}}),
    );
    let patch = provider().tool_call(&wrapped.view(), &cx).expect("a patch");
    assert_eq!(patch.name.as_deref(), Some("test_mcp.echo_ping"));
    assert_eq!(
        patch.mcp.map(|m| (m.server, m.tool)),
        Some(("test_mcp".into(), "echo_ping".into()))
    );
    assert_eq!(
        patch.detail,
        Some(json!({"type": "unknown", "input": {"message": "hello"}, "output": null}))
    );
    let qualified = Call::new(
        "mcp_test_mcp_echo_ping",
        "other",
        json!({"message": "hello", "toolSummary": "Echo ping test"}),
    );
    let patch = provider()
        .tool_call(&qualified.view(), &cx)
        .expect("a patch");
    assert_eq!(patch.name.as_deref(), Some("test_mcp.echo_ping"));
    assert_eq!(patch.mcp.map(|m| m.server), Some("test_mcp".into()));
    // A shell call claims no MCP identity.
    let shell = Call::new("run_command", "execute", json!({"CommandLine": "ls"}));
    assert!(
        provider()
            .tool_call(&shell.view(), &cx)
            .and_then(|p| p.mcp)
            .is_none()
    );
}

#[test]
fn keeps_turns_open_for_background_tools_but_not_daemons_or_recurring_schedules() {
    let p = provider();
    let open = |c: Call| p.keeps_turn_open(&c.view());
    assert!(open(Call::new(
        "run_command",
        "execute",
        json!({"CommandLine": "sleep 1"})
    )));
    assert!(!open(Call::new(
        "run_command",
        "execute",
        json!({"CommandLine": "npm run dev", "IsDaemon": true})
    )));
    assert!(!open(Call::new(
        "schedule",
        "other",
        json!({"CronExpression": "*/15 * * * *", "Prompt": "ping"})
    )));
    assert!(open(Call::new(
        "schedule",
        "other",
        json!({"CronExpression": " ", "Prompt": "once"})
    )));
    assert!(open(Call::new("anything", "other", Value::Null)));
}

#[test]
fn native_mode_icons() {
    let p = provider();
    assert_eq!(p.mode_icon("accept-edits"), Some("ShieldPlus"));
    assert_eq!(p.mode_icon("auto"), Some("ShieldAlert"));
    assert_eq!(p.mode_icon("unknown-future"), None);
}

fn append_steps(dir: &Path, id: &str, steps: &[Value]) -> anyhow::Result<()> {
    use std::io::Write;
    let logs = dir.join("brain").join(id).join(".system_generated/logs");
    std::fs::create_dir_all(&logs)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("transcript.jsonl"))?;
    for step in steps {
        writeln!(f, "{step}")?;
    }
    Ok(())
}

fn invoke(id: &str) -> [Value; 2] {
    [
        json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"invoke_subagent","args":{"Role":"\"Scout\"","Prompt":"\"Check hello.txt"}}]}),
        json!({"type":"GENERIC","created_at":"1970-01-01T00:00:01Z","content":format!("Created At: now\nCreated the following subagent: {{\"conversationId\":\"{id}\"}}")}),
    ]
}

#[test]
fn agy_transcripts_live_nested_messages_and_kill() -> anyhow::Result<()> {
    use paseo_plugin::SubagentStatus::*;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let reader = provider()
        .subagent_transcripts(&[], true)
        .expect("agy transcripts");
    let list = || reader.subagents(dir, dir, "root");
    assert!(list().is_empty());
    append_steps(dir, "root", &invoke("child"))?;
    append_steps(
        dir,
        "child",
        &[
            json!({"type":"SYSTEM_MESSAGE","content":"<SYSTEM_MESSAGE>\n[Message] sender=root content=Check hello.txt\n</SYSTEM_MESSAGE>"}),
            json!({"type":"PLANNER_RESPONSE","thinking":"Inspecting","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"cat hello.txt"}}]}),
            json!({"type":"GENERIC","content":"Completed At: now\nhello"}),
        ],
    )?;
    append_steps(dir, "child", &invoke("nested"))?;
    let rows = list();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title.as_deref(), Some("Scout"));
    assert_eq!(rows[0].description.as_deref(), Some("Check hello.txt"));
    assert_eq!(rows[0].created_at, 1000);
    assert_eq!(rows[0].status, Running);
    assert_eq!(rows[1].parent_subagent_id.as_deref(), Some("child"));
    let items = reader
        .subagent_items(dir, dir, "root", "child")
        .expect("child timeline");
    assert_eq!(items[0].0.data["text"], "Check hello.txt");
    assert_eq!(items[1].0.kind, "thought");
    assert_eq!(items[2].0.data["detail"]["command"], "cat hello.txt");
    assert_eq!(items[2].0.data["status"], "completed");
    assert_eq!(items[2].0.data["output"], "hello");
    append_steps(
        dir,
        "child",
        &[json!({"type":"PLANNER_RESPONSE","status":"DONE","content":"done"})],
    )?;
    append_steps(
        dir,
        "root",
        &[
            json!({"type":"SYSTEM_MESSAGE","content":"sender=system content=Subagent child has gone idle."}),
        ],
    )?;
    assert_eq!(list()[0].status, Completed);
    append_steps(
        dir,
        "child",
        &[json!({"type":"SYSTEM_MESSAGE","content":"sender=root content=Follow up"})],
    )?;
    assert_eq!(list()[0].status, Running);
    append_steps(
        dir,
        "root",
        &[
            json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"manage_subagents","args":{"Action":"\"kill\"","ConversationIds":"[\"child\"]"}}]}),
            json!({"type":"GENERIC","status":"DONE"}),
        ],
    )?;
    assert!(list().iter().all(|row| row.status == Canceled));
    Ok(())
}

#[test]
fn agy_transcripts_replay_and_invalid_children() -> anyhow::Result<()> {
    use paseo_plugin::SubagentStatus::*;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let reader = provider()
        .subagent_transcripts(&[], false)
        .expect("agy transcripts");
    for (id, status) in [("one", "DONE"), ("two", "CANCELED"), ("three", "ERROR")] {
        append_steps(dir, "root", &invoke(id))?;
        append_steps(
            dir,
            id,
            &[json!({"type":"PLANNER_RESPONSE","status":status,"content":"answer"})],
        )?;
    }
    for id in ["../bad", "root", "one"] {
        append_steps(dir, "root", &invoke(id))?;
    }
    assert_eq!(
        reader
            .subagents(dir, dir, "root")
            .iter()
            .map(|s| s.status)
            .collect::<Vec<_>>(),
        [Completed, Canceled, Failed]
    );
    assert!(reader.subagent_items(dir, dir, "root", "../bad").is_none());
    Ok(())
}

#[test]
fn agy_transcripts_launch_and_partial_records() -> anyhow::Result<()> {
    let provider = provider();
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let lookup = |key: &str| match key {
        "HOME" => Some(home.to_string_lossy().into_owned()),
        "ANTIGRAVITY_HOME" => Some(home.join("state").to_string_lossy().into_owned()),
        _ => None,
    };
    let reader = provider.subagent_transcripts(&[], true).expect("reader");
    assert_eq!(
        reader.state_dir(&lookup).as_deref(),
        Some(home.join("state").as_path())
    );
    let remote = provider
        .subagent_transcripts(&["--remote_agent".into()], true)
        .expect("reader");
    assert_eq!(remote.state_dir(&lookup), None);
    let custom = provider
        .subagent_transcripts(
            &[
                "--gemini-dir=base".into(),
                "--app_data_dir".into(),
                "custom".into(),
            ],
            true,
        )
        .expect("reader");
    assert_eq!(custom.state_dir(&lookup), Some(home.join("base/custom")));
    append_steps(home, "root", &invoke("child"))?;
    append_steps(home, "child", &[])?;
    let log = home.join("brain/child/.system_generated/logs/transcript.jsonl");
    std::fs::write(&log, r#"{"type":"USER_INPUT","content":"part"#)?;
    let items = || {
        reader
            .subagent_items(home, home, "root", "child")
            .expect("child")
    };
    assert!(items().is_empty());
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new().append(true).open(log)?,
        "ial\"}}"
    )?;
    assert_eq!(items()[0].0.data["text"], "partial");
    assert_eq!(items().len(), 1);
    Ok(())
}

#[test]
fn agy_transcripts_history_limit_keeps_lifecycle() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let reader = provider().subagent_transcripts(&[], true).expect("reader");
    append_steps(dir, "root", &invoke("child"))?;
    append_steps(
        dir,
        "child",
        &vec![json!({"type":"USER_INPUT","content":"ping"}); 205],
    )?;
    append_steps(dir, "child", &invoke("nested"))?;
    append_steps(
        dir,
        "child",
        &[json!({"type":"PLANNER_RESPONSE","status":"ERROR"})],
    )?;
    let rows = reader.subagents(dir, dir, "root");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].status, paseo_plugin::SubagentStatus::Failed);
    assert_eq!(
        reader
            .subagent_items(dir, dir, "root", "child")
            .expect("child")
            .len(),
        200
    );
    Ok(())
}

/// The cases of TS `turn-error.test.ts`.
#[test]
fn finds_the_error_a_failed_turn_puts_in_its_reply() {
    const NOT_FOUND: &str = "NOT_FOUND (code 404): Requested entity was not found.";
    let p = provider();
    for (reply, error) in [
        (
            "⚠\nagent executor error: bad".to_string(),
            "agent executor error: bad",
        ),
        (
            "⚠\u{a0}failed to construct executor: bad".to_string(),
            "failed to construct executor: bad",
        ),
        (format!("⚠ {NOT_FOUND}"), NOT_FOUND),
        (format!("\n⚠ {NOT_FOUND}"), NOT_FOUND),
        (format!("⚠ {NOT_FOUND}\n"), NOT_FOUND),
        (format!("⚠\u{fe0f} {NOT_FOUND}\r\n"), NOT_FOUND),
        (
            format!("Checking files.\r\n⚠\u{fe0f} {NOT_FOUND}\r\n"),
            NOT_FOUND,
        ),
    ] {
        assert_eq!(p.turn_error(&reply).as_deref(), Some(error), "{reply:?}");
    }
    for reply in [
        format!("Checking files.\n⚠ {NOT_FOUND}"),
        format!("Here is the error:\n```\n⚠ {NOT_FOUND}\n```"),
        format!("I investigated:\n⚠ {NOT_FOUND}\nRoot cause is fixed."),
        "NOT_FOUND (code 404): here is why the endpoint returned 404.".to_string(),
    ] {
        assert_eq!(p.turn_error(&reply), None, "{reply:?}");
    }
}

/// TS usage.test.ts: "maps a weekly remaining fraction of %s without affecting the 5h window".
/// agy 1.6.4 reports more than 100% remaining on a weekly bucket.
#[test]
fn a_bucket_with_more_than_its_quota_left_keeps_usage_available() {
    for (remaining, used) in [(0.0, 100.0), (1.0, 0.0), (1.007751226425171, 0.0)] {
        let report = super::usage::map_success(
            &json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                     "remaining_fraction": remaining, "reset_time": "2026-12-27T17:45:50Z"},
                    {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                     "remaining_fraction": 0.75, "reset_time": "2026-12-25T03:19:24Z"},
                ]},
            ]}}})
            .to_string(),
        );
        let report = serde_json::to_value(report).expect("usage report");
        let used_of = |id: &str| {
            report["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|w| w["id"] == id)
                .and_then(|w| w["used_pct"].as_f64())
        };
        assert_eq!(used_of("gemini-weekly"), Some(used), "{report}");
        assert_eq!(used_of("gemini-5h"), Some(25.0), "{report}");
    }
}
