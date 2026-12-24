//! Work that outlives a turn, and the native Claude client.

use super::*;

/// A turn the adapter starts on its own, as Claude Code does when a
/// background task it ran finishes (an AIR `turn` async task, which the
/// runtime asks for at `initialize`), runs the agent like a prompt turn:
/// Running until the task ends, its text one item through a pause longer
/// than the out-of-turn quiet, then a turn end and Idle. The session's
/// background shell task starts no turn.
#[tokio::test]
async fn a_turn_the_adapter_starts_runs_the_agent() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("wake later")).await?;
    let status = |id: String| {
        let e = &e;
        async move {
            let agent: Agent =
                serde_json::from_value(e.call("agent.get", json!({"id": id})).await?)?;
            anyhow::Ok(agent.status)
        }
    };
    let mut ran = false;
    for _ in 0..400 {
        if status(a.id.clone()).await? == AgentStatus::Running
            && e.items(&a.id)
                .await?
                .iter()
                .any(|i| i.data["text"] == "woke ")
        {
            ran = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ran, "the agent never ran the adapter's turn");
    let mut ended = false;
    for _ in 0..400 {
        let items = e.items(&a.id).await?;
        if status(a.id.clone()).await? == AgentStatus::Idle
            && of_kind(&items, TimelineKind::TurnEnd).len() == 2
        {
            ended = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ended, "the adapter's turn never ended");
    let items = e.items(&a.id).await?;
    let woke: Vec<_> = of_kind(&items, TimelineKind::AssistantMessage)
        .into_iter()
        .filter(|i| i.data["text"].as_str().is_some_and(|t| t.contains("woke")))
        .map(|i| (i.data["text"].clone(), i.done))
        .collect();
    assert_eq!(woke, [(json!("woke up"), true)]);
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(
        ends.last().map(|i| i.data["reason"].clone()),
        Some(json!("end_turn"))
    );
    Ok(())
}

// Compare the protocol boundaries of a direct Agent SDK session, recorded in
// claude-resume.jsonl (frozen: its TypeScript recorder is gone).
// A resolved permission updates its original row, so compare cumulative events.
#[cfg(unix)]
async fn claude_native_resume(e: &Env) -> anyhow::Result<()> {
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS,"provider":"claude","prompt":"worker-approval"}),
        )
        .await?,
    )?;
    let params = json!({"id":a.id});
    let mut session_id = None;
    let mut expected = vec![];
    let recording = include_str!("../fixtures/claude-resume.jsonl");
    assert_eq!(recording.lines().count(), 5);
    for (step, line) in recording.lines().enumerate() {
        let row: Value = serde_json::from_str(line)?;
        expected.extend_from_slice(row["events"].as_array().unwrap());
        let state: Agent = serde_json::from_value(
            e.call("agent.wait", json!({"id":a.id,"timeout_ms":30_000}))
                .await?,
        )?;
        let items = e.items(&a.id).await?;
        let id = state.session_id.as_ref().expect("Claude session id");
        assert_eq!(session_id.get_or_insert_with(|| id.clone()), id);
        let permissions = e.call("agent.permissions", params.clone()).await?;
        let tasks = e.call("agent.tasks", params.clone()).await?;
        let ids: Vec<_> = tasks["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].clone())
            .collect();
        let mut actual = vec![];
        for item in &items {
            match item.kind {
                TimelineKind::UserMessage => actual.push(json!("turn_started")),
                TimelineKind::Permission => {
                    actual.push(json!("pending"));
                    if item.done {
                        actual.push(match item.data["answer"].as_str() {
                            Some("allow_once") => json!("allow"),
                            Some("cancelled") => json!("deny"),
                            _ => item.data["answer"].clone(),
                        });
                    }
                }
                TimelineKind::AssistantMessage => actual.push(item.data["text"].clone()),
                TimelineKind::TurnEnd => actual.push(match item.data["reason"].as_str() {
                    Some("cancelled") => json!("turn_canceled"),
                    Some("end_turn") => json!("turn_completed"),
                    _ => item.data["reason"].clone(),
                }),
                _ => {}
            }
        }
        assert_eq!(actual, expected, "step {step}: {items:?}");
        assert_eq!(row["pending"], permissions.as_array().unwrap().len());
        assert_eq!(row["tasks"], json!(ids), "step {step}");
        assert_eq!(
            state.status,
            if row["pending"] == 1 {
                AgentStatus::Blocked
            } else {
                AgentStatus::Idle
            }
        );
        match step {
            0 => {
                e.call("agent.cancel", params.clone()).await?;
            }
            1 => {
                e.call("agent.session.reload", params.clone()).await?;
                e.call("agent.prompt", json!({"id":a.id,"text":"worker-approval"}))
                    .await?;
            }
            2 => {
                e.call(
                    "agent.permission.respond",
                    json!({
                        "id": a.id,
                        "request_id": permissions[0]["request_id"],
                        "option_id": "allow_once"
                    }),
                )
                .await?;
            }
            3 => {
                assert_idle_holder_busy(e, &state).await?;
                e.call("agent.prompt", json!({"id":a.id,"text":"finish"}))
                    .await?;
            }
            // The context size and the cost reach the agent, through the daemon's own reading of
            // the numbers in the update.
            4 => assert_eq!(
                serde_json::to_value(&state.last_usage)?,
                json!({
                    "contextWindowUsedTokens": 5,
                    "contextWindowMaxTokens": 200_000,
                    "totalCostUsd": 0.0125,
                }),
                "{state:?}"
            ),
            _ => unreachable!(),
        }
    }
    Ok(())
}

// The native transport against a scripted CLI: a prompt blocked on a permission, an interrupt that denies it, a
// resume in a new process, an approval and a follow-up prompt.
#[cfg(unix)]
#[tokio::test]
async fn claude_native_transport() -> anyhow::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let bin = home.join("bin");
    if std::env::var_os("PASEO_TEST_NATIVE_CLAUDE").is_none() {
        std::fs::create_dir(&bin)?;
        let Some(node) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|path| path.join("node"))
            .find(|path| path.is_file())
        else {
            eprintln!("skipping: the scripted claude CLI needs node");
            return Ok(());
        };
        symlink(node.canonicalize()?, bin.join("node"))?;
        std::fs::write(
            bin.join("claude"),
            include_bytes!("../fixtures/claude-sdk-cli.cjs"),
        )?;
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "background::claude_native_transport",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", &bin)
            .env("HOME", home)
            .env("PASEO_TEST_NATIVE_CLAUDE", "1")
            .env("RUST_BACKTRACE", "1")
            .output()?;
        let logs = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{out}\n{logs}");
        assert!(!logs.contains("WARN"), "{logs}");
        for phase in ["new", "resume"] {
            assert!(
                bin.join(format!("claude.{phase}.sdk")).is_file(),
                "no built-in Paseo tools on {phase}"
            );
            let launches = std::fs::read_to_string(bin.join(format!("claude.{phase}.snapshot")))?;
            assert!(
                !launches.is_empty() && launches.lines().all(|l| l == "kept"),
                "{phase} launches: {launches:?}"
            );
        }
        return Ok(());
    }
    std::fs::create_dir(home.join("repo"))?;
    std::fs::write(home.join("config.toml"), "[agents]\nprobe = false\n")?;
    let e = Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    };
    claude_native_resume(&e).await?;
    // The tool policy approves the plan at once each time, so asking again would never end.
    let policy = json!({"preapproved":[{"kind":"tool","name":"ExitPlanMode"}]});
    let planned: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS,"provider":"claude","prompt":"refused-plan","tool_policy":policy}),
        )
        .await?,
    )?;
    let asked = std::time::Instant::now();
    assert_eq!(e.wait(&planned.id).await?.status, AgentStatus::Idle);
    assert!(asked.elapsed() < Duration::from_secs(5));
    let items = e.items(&planned.id).await?;
    let replies = of_kind(&items, TimelineKind::AssistantMessage);
    let reply = replies[0].data["text"].as_str().unwrap_or_default();
    assert!(
        reply.contains("acceptEdits") && reply.contains("no such mode"),
        "{reply}"
    );
    // An imported session's timeline is the conversation `session/load` replays.
    let repo = e.dir.path().join("repo").canonicalize()?;
    let folder: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let id = "5e551011-0000-4000-8000-000000000002";
    let row = |kind: &str, content: Value| {
        json!({"type":kind,"sessionId":id,"cwd":repo,"uuid":format!("{kind}-{content}"),
            "timestamp":"2026-12-01T10:00:00.000Z","message":{"role":kind,"content":content}})
        .to_string()
    };
    let records = [
        row("user", json!("List the files")),
        row(
            "assistant",
            json!([{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]),
        ),
        row(
            "user",
            json!([{"type":"tool_result","tool_use_id":"t1","content":"notes.txt"}]),
        ),
        row("assistant", json!([{"type":"text","text":"One file."}])),
    ];
    let config = PathBuf::from(std::env::var("HOME")?).join(".claude/projects");
    let project = config.join(folder);
    std::fs::create_dir_all(&project)?;
    std::fs::write(project.join(format!("{id}.jsonl")), records.join("\n"))?;
    let agent: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider":"claude","session_id":id,"workspace_id":WS}),
        )
        .await?,
    )?;
    assert_eq!(agent.title, "List the files");
    let items = e.items(&agent.id).await?;
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        [
            TimelineKind::UserMessage,
            TimelineKind::ToolCall,
            TimelineKind::AssistantMessage,
        ],
        "{items:?}"
    );
    assert_eq!(items[2].data["text"], "One file.");
    Ok(())
}

// The background work of a native session, through the daemon: what it lists, what may be
// stopped, and what keeps an idle holder.
#[cfg(unix)]
#[tokio::test]
async fn claude_native_inventory() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|path| path.join("node").is_file())
    {
        eprintln!("skipping: the scripted claude CLI needs node");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    std::fs::create_dir(home.join("repo"))?;
    let claude = home.join("claude");
    std::fs::write(&claude, include_bytes!("../fixtures/claude-sdk-cli.cjs"))?;
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.claude]\nadapter = \"native\"\ncommand = {claude:?}\n\
             env = {{ CLAUDE_CONFIG_DIR = {:?}, XDG_CACHE_HOME = {:?} }}\n",
            home.join("config"),
            home.join("cache"),
        ),
    )?;
    let e = Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS, "provider":"claude"}),
        )
        .await?,
    )?;
    let prompt = async |text: &str| -> anyhow::Result<Agent> {
        e.call("agent.prompt", json!({"id":a.id,"text":text}))
            .await?;
        e.wait(&a.id).await
    };
    // The scripted CLI answers model discovery only once a session runs, so this also checks
    // that a session does not open as a catalog probe, which waits for discovery.
    let idle = prompt("active inventory").await?;
    assert_eq!(idle.status, AgentStatus::Idle);
    assert_eq!(idle.background_tasks, 2);
    let tasks = e.call("agent.tasks", json!({"id":a.id})).await?;
    let listed: Vec<_> = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (&t["id"], &t["description"], &t["can_stop"]))
        .collect();
    assert_eq!(
        listed,
        [
            (&json!("mcp-1"), &json!("index"), &json!(false)),
            (
                &json!("wakeup:cron-1"),
                &json!("Scheduled wakeup"),
                &json!(false)
            ),
        ]
    );
    for id in ["mcp-1", "wakeup:cron-1"] {
        let stop = json!({"id":a.id,"task_id":id});
        assert!(e.call("agent.task.stop", stop).await.is_err(), "{id}");
    }
    let subs = e.call("agent.subagents", json!({"id":a.id})).await?;
    assert_eq!(subs["active"], true, "{subs}");
    assert_eq!(subs["subagents"][0]["id"], "child-call", "{subs}");
    assert_eq!(subs["subagents"][0]["status"], "running", "{subs}");

    // The roster is empty and the child done, but Claude has not read the completion yet.
    let waiting = prompt("empty inventory").await?;
    assert_eq!(waiting.background_tasks, 0);
    let subs = e.call("agent.subagents", json!({"id":a.id})).await?;
    assert_eq!(subs["subagents"][0]["status"], "completed", "{subs}");
    assert_eq!(subs["active"], true, "{subs}");
    assert_idle_holder_busy(&e, &waiting).await?;

    prompt("settled inventory").await?;
    let subs = e.call("agent.subagents", json!({"id":a.id})).await?;
    assert_eq!(subs["active"], false, "{subs}");
    Ok(())
}

async fn claude_air_env() -> anyhow::Result<Env> {
    claude_air_env_with_config("").await
}

async fn claude_air_env_with_config(settings: &str) -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    std::fs::create_dir(home.join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n{settings}\n[agents.providers.claude]\ncommand = {bin:?}\nenv = {{ FAKE_ACP_ASYNC_TASKS = \"1\" }}\n"
        ),
    )?;
    Ok(Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    })
}

#[cfg(unix)]
#[tokio::test]
async fn idle_cleanup_force_skips_the_task_veto_after_the_idle_period() -> anyhow::Result<()> {
    let e = claude_air_env_with_config("idle_stop_secs = 1").await?;
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents");
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS, "provider":"claude", "prompt":"start shell task"}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let hook = e.dir.path().join("forced.log");
    let patch = "agent.idle_cleanup.patch";
    e.call(
        patch,
        json!({"force":true, "hook":"echo released > forced.log"}),
    )
    .await?;
    agents.stop_idle().await;
    let tasks = json!({"id":a.id});
    assert_eq!(
        e.call("agent.tasks", tasks.clone()).await?["tasks"][0]["id"],
        "bash-1"
    );
    e.call(patch, json!({"force":false})).await?;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    agents.stop_idle().await;
    assert!(!hook.exists());
    e.call(patch, json!({"enabled":false, "force":true}))
        .await?;
    agents.stop_idle().await;
    assert_eq!(
        e.call("agent.tasks", tasks).await?["tasks"][0]["id"],
        "bash-1"
    );
    e.call(patch, json!({"enabled":true})).await?;
    until("forced idle release hook", || hook.exists()).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn claude_air_wakeup_waits_between_turns() -> anyhow::Result<()> {
    let e = claude_air_env().await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS, "provider":"claude", "prompt":"schedule loop"}),
        )
        .await?,
    )?;
    let idle = e.wait(&a.id).await?;
    assert_eq!(idle.status, AgentStatus::Idle);
    assert_eq!(idle.background_tasks, 1);
    #[cfg(unix)]
    assert_idle_holder_busy(&e, &idle).await?;
    let result = e.call("agent.tasks", json!({"id":a.id})).await?;
    assert_eq!(result["tasks"][0]["id"], "wakeup:one", "{result}");
    assert!(
        e.call("agent.task.stop", json!({"id":a.id,"task_id":"wakeup:one"}))
            .await
            .is_err()
    );
    e.call("agent.prompt", json!({"id":a.id,"text":"fire loop"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let result = e.call("agent.tasks", json!({"id":a.id})).await?;
    assert_eq!(result["tasks"], json!([]));
    Ok(())
}

/// Live task events pass through the real ACP reader and the registered Claude provider.
/// The fixture never writes a transcript. Stop sends its terminal event between turns.
#[tokio::test]
async fn claude_air_tasks_survive_the_turn_and_stop_on_the_adapter() -> anyhow::Result<()> {
    let e = claude_air_env().await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id":WS, "provider":"claude", "prompt":"start shell task"}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let result = e.call("agent.tasks", json!({"id":a.id})).await?;
    let task = &result["tasks"][0];
    assert_eq!(task["id"], "bash-1", "{result}");
    assert_eq!(task["output_path"], "/tmp/bash-1.output");
    e.call("agent.task.stop", json!({"id":a.id,"task_id":"bash-1"}))
        .await?;
    let result = e.call("agent.tasks", json!({"id":a.id})).await?;
    assert_eq!(result["tasks"], json!([]));
    Ok(())
}

/// A turn that spawned a background subagent ends at its result, as the TS
/// daemon's Claude turn does: the runtime advertises AIR
/// `backgroundSubagents`, so claude-agent-acp does not hold the prompt reply
/// (and the agent `running`, with no turn end) until the subagent finishes.
#[tokio::test]
async fn a_turn_with_a_background_subagent_ends_at_its_result() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("spawn subagent")).await?;
    let agent = e.wait(&a.id).await?;
    assert_eq!(agent.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(
        ends.last().map(|i| i.data["reason"].clone()),
        Some(json!("end_turn"))
    );
    Ok(())
}

/// Assistant text the adapter streams after the prompt reply (background
/// work finishing between turns) becomes its own finished item, and the next
/// reply does not continue it.
#[tokio::test]
async fn text_between_turns_is_its_own_finished_item() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("stray text")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let mut stray = None;
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        if let Some(i) = of_kind(&items, TimelineKind::AssistantMessage)
            .into_iter()
            .find(|i| i.data["text"] == "bg done" && i.done)
        {
            stray = Some(i.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stray = stray.ok_or_else(|| anyhow::anyhow!("out-of-turn text never finished"))?;
    let agent: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(agent.status, AgentStatus::Idle);

    e.call("agent.prompt", json!({"id": a.id, "text": "next"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let texts: Vec<_> = of_kind(&items, TimelineKind::AssistantMessage)
        .iter()
        .map(|i| {
            (
                i.data["text"].as_str().unwrap_or_default().to_string(),
                i.done,
            )
        })
        .collect();
    assert!(texts.iter().all(|(_, done)| *done), "{texts:?}");
    // Only the out-of-turn item carries the background text.
    let bg: Vec<_> = texts.iter().filter(|(t, _)| t.contains("bg")).collect();
    assert_eq!(bg, [&("bg done".to_string(), true)], "{texts:?}");
    assert!(texts.iter().any(|(t, _)| t == "Echo: next"), "{texts:?}");
    let same = items
        .iter()
        .find(|i| i.id == stray.id)
        .expect("stray item kept");
    assert_eq!(same.data["text"], "bg done");
    Ok(())
}
