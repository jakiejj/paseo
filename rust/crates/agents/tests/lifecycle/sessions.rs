//! Provider sessions: listing, import and transcripts.

use super::*;

/// `agent.import` takes a `cwd`: a folder inside the workspace the session
/// ran in. Without it, a session run in a subfolder is not found; a `cwd`
/// outside the workspace (or a sibling that shares its prefix) is refused.
#[tokio::test]
async fn import_finds_a_session_run_in_a_subfolder() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let home = dir.path().join("home");
    let repo = std::fs::canonicalize(dir.path().join("repo"))?;
    let sub = repo.join("skills").join("paseo");
    std::fs::create_dir_all(&sub)?;
    let sibling = dir.path().join("repo-other");
    std::fs::create_dir_all(&sibling)?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut toml = std::fs::read_to_string(dir.path().join("config.toml"))?;
    for id in ["claude", "codex"] {
        toml.push_str(&format!(
            "\n[agents.providers.{id}]\ncommand = {bin:?}\nenv = {{ HOME = {:?}, FAKE_ACP_LOG = {:?} }}\n",
            home.to_string_lossy(),
            dir.path().join("acp.log").to_string_lossy(),
        ));
    }
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let sub_str = sub.to_string_lossy().into_owned();

    // Claude Code: the transcript folder is named for the session's cwd.
    let project = home
        .join(".claude/projects")
        .join(sub_str.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    std::fs::create_dir_all(&project)?;
    std::fs::write(
        project.join("c-sub.jsonl"),
        format!(
            "{}\n",
            json!({"type": "user", "sessionId": "c-sub", "cwd": sub_str,
                   "message": {"role": "user", "content": "from the subfolder"}})
        ),
    )?;
    // Codex: the transcript is found by its id under ~/.codex/sessions.
    let day = home.join(".codex/sessions/2026/12/01");
    std::fs::create_dir_all(&day)?;
    std::fs::write(
        day.join("rollout-2026-12-01T10-00-00-x-sub.jsonl"),
        [
            json!({"type": "session_meta", "payload": {"id": "x-sub", "cwd": sub_str}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "codex here"}}),
        ]
        .iter()
        .map(|l| format!("{l}\n"))
        .collect::<String>(),
    )?;

    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let import = |provider: &str, id: &str, cwd: Option<&str>| {
        let mut p = json!({"provider": provider, "session_id": id, "workspace_id": WS});
        if let Some(cwd) = cwd {
            p["cwd"] = json!(cwd);
        }
        async {
            e.call("agent.import", p)
                .await
                .map(|v| serde_json::from_value::<Agent>(v).ok())
        }
    };

    for (provider, id) in [("claude", "c-sub"), ("codex", "x-sub")] {
        let a = import(provider, id, Some(sub_str.as_str()))
            .await
            .map_err(|e| anyhow::anyhow!("{provider} {id}: {}", e.code))?
            .ok_or_else(|| anyhow::anyhow!("{provider} {id}: no agent"))?;
        assert_eq!(a.session_id.as_deref(), Some(id));
        // The agent keeps its folder, and the adapter resumes the session there.
        assert_eq!(a.cwd.as_deref(), Some(sub_str.as_str()), "{provider}");
        let load = e
            .log()
            .into_iter()
            .find(|m| m["method"] == "session/load" && m["params"]["sessionId"] == id);
        assert_eq!(
            load.map(|m| m["params"]["cwd"].clone()),
            Some(json!(sub_str)),
            "{provider}"
        );
        // Refused without the subfolder: the session ran outside the root.
        let err = import(provider, id, None).await.err();
        assert_eq!(
            err.map(|e| e.code),
            Some("bad_request".into()),
            "{provider}"
        );
    }

    let sibling_str = sibling.to_string_lossy().into_owned();
    let outside = [sibling_str.as_str(), "/somewhere/else"];
    for cwd in outside {
        let err = import("claude", "c-sub", Some(cwd)).await.err();
        assert_eq!(err.map(|e| e.code), Some("bad_request".into()), "{cwd}");
    }
    Ok(())
}

#[tokio::test]
async fn import_replays_history() -> anyhow::Result<()> {
    let e = env().await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider": "fake", "session_id": "old-1", "workspace_id": WS}),
        )
        .await?,
    )?;
    assert_eq!(a.status, AgentStatus::Idle);
    assert_eq!(a.session_id.as_deref(), Some("old-1"));
    // Run from the workspace path: no folder is stored.
    assert_eq!(a.cwd, None);
    assert_eq!(a.title, "earlier question");
    let items = e.items(&a.id).await?;
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        vec![TimelineKind::UserMessage, TimelineKind::AssistantMessage]
    );
    // The prompt the adapter marks `hideFromScrollback` between them is not shown, nor
    // appended to the question.
    assert_eq!(items[0].data["text"], "earlier question");
    assert_eq!(items[1].data["text"], "earlier answer");
    assert!(items.iter().all(|i| i.done));
    Ok(())
}

/// TS acp-agent "ACPAgentClient.importSession native title preservation": an imported
/// session takes the trimmed title its agent announces in `session_info_update` during
/// `session/load`; a blank or missing one falls back to the first prompt.
#[tokio::test]
async fn import_keeps_the_native_session_title() -> anyhow::Result<()> {
    let cases = [
        (Some("Release audit"), "Release audit"),
        (Some("  Release audit  "), "Release audit"),
        (Some("   "), "earlier question"),
        (None, "earlier question"),
    ];
    for (native, expected) in cases {
        let dir = tempfile::tempdir()?;
        let extra = native
            .map(|t| format!(", FAKE_ACP_SESSION_TITLE = {t:?}"))
            .unwrap_or_default();
        write_config_with(dir.path(), &extra)?;
        let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
        let a: Agent = serde_json::from_value(
            call_as(
                &ctx,
                &phone(),
                "agent.import",
                json!({"provider": "fake", "session_id": "old-1", "workspace_id": WS}),
            )
            .await?,
        )?;
        assert_eq!(a.title, expected, "{native:?}");
        let stored: Agent = serde_json::from_value(
            call_as(&ctx, &phone(), "agent.get", json!({"id": a.id})).await?,
        )?;
        assert_eq!(stored.title, expected, "{native:?}");
        ctx.cancel.cancel();
        paseo_agents::shutdown(&ctx).await;
    }
    Ok(())
}

/// An import leaves the adapter running idle. Turns another daemon (or
/// `claude --resume`) appends to the transcript after that still reach the
/// timeline without interrupting work the adapter may still own.
#[tokio::test]
async fn turns_continued_outside_reach_an_imported_agent_with_an_idle_adapter() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    let claude_dir = home.join("claude");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n\n[agents.providers.claude]\ncommand = {:?}\nenv = {{ FAKE_ACP_LOG = {:?}, CLAUDE_CONFIG_DIR = {:?} }}\n",
            env!("CARGO_BIN_EXE_paseo-fake-acp"),
            home.join("acp.log").to_string_lossy(),
            claude_dir.to_string_lossy()
        ),
    )?;
    let folder: String = std::fs::canonicalize(&repo)?
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = claude_dir.join("projects").join(folder).join("old-1.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap_or(home))?;
    let cwd = std::fs::canonicalize(&repo)?;
    let line = |text: &str| {
        format!(
            "{}\n",
            json!({"type": "user", "sessionId": "old-1", "cwd": cwd,
                "message": {"role": "user", "content": text}})
        )
    };
    std::fs::write(&transcript, line("earlier question"))?;
    let e = Env {
        ctx: boot(home, Db::open_in_memory()?).await?,
        dir,
    };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider": "claude", "session_id": "old-1", "workspace_id": WS}),
        )
        .await?,
    )?;
    let loads = |e: &Env| {
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/load")
            .count()
    };
    assert_eq!(loads(&e), 1);
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agent runtime");
    assert_eq!(agents.idle_stop(), Duration::from_secs(3600));
    // The watcher has taken the transcript as read before the outside turn.
    // Past the runtime's OWN_WRITE_GRACE (3s).
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    let mut f = std::fs::OpenOptions::new().append(true).open(&transcript)?;
    std::io::Write::write_all(&mut f, line("asked from another daemon").as_bytes())?;
    drop(f);
    let mut found = false;
    for _ in 0..100 {
        let items = e.items(&a.id).await?;
        if items
            .iter()
            .any(|i| i.data["text"] == "asked from another daemon" && i.data["external"] == true)
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "outside turn missing: {:?}", e.items(&a.id).await?);
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    e.wait(&a.id).await?;
    assert_eq!(loads(&e), 1, "transcript writes restarted the adapter");
    Ok(())
}

/// A Claude turn ends while background subagents it launched still run in the
/// adapter (AIR `backgroundSubagents`). The idle sweep must not stop that
/// adapter, and the transcript writes it makes between turns are its own, not
/// a session continued outside Paseo: either would kill the subagents (TS
/// `canStopRuntime` counts a live background agent).
#[tokio::test]
async fn an_idle_adapter_with_running_background_subagents_is_kept() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    let claude_dir = home.join("claude");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\nidle_stop_secs = 1\n\n[agents.providers.claude]\ncommand = {:?}\nenv = {{ FAKE_ACP_LOG = {:?}, CLAUDE_CONFIG_DIR = {:?} }}\n",
            env!("CARGO_BIN_EXE_paseo-fake-acp"),
            home.join("acp.log").to_string_lossy(),
            claude_dir.to_string_lossy()
        ),
    )?;
    let cwd = std::fs::canonicalize(&repo)?;
    let folder: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = claude_dir.join("projects").join(folder).join("old-1.jsonl");
    let subs = transcript.with_extension("").join("subagents");
    std::fs::create_dir_all(&subs)?;
    let lines = |v: &[Value]| -> String { v.iter().map(|l| format!("{l}\n")).collect() };
    std::fs::write(
        &transcript,
        lines(&[
            json!({"type": "user", "sessionId": "old-1", "cwd": cwd,
                   "message": {"role": "user", "content": "research in the background"}}),
            json!({"type": "assistant", "sessionId": "old-1", "cwd": cwd,
                   "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_bg", "name": "Agent",
                     "input": {"subagent_type": "Explore", "description": "dig", "prompt": "dig", "run_in_background": true}}]}}),
            json!({"type": "user", "sessionId": "old-1", "cwd": cwd,
                   "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "a1"},
                   "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_bg", "content": "Async agent launched"}]}}),
        ]),
    )?;
    std::fs::write(
        subs.join("agent-a1.jsonl"),
        lines(
            &[json!({"type": "user", "isSidechain": true, "agentId": "a1",
                       "message": {"role": "user", "content": "dig"}})],
        ),
    )?;
    std::fs::write(
        subs.join("agent-a1.meta.json"),
        json!({"agentType": "Explore", "toolUseId": "toolu_bg"}).to_string(),
    )?;
    let e = Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider": "claude", "session_id": "old-1", "workspace_id": WS}),
        )
        .await?,
    )?;
    let list = e.call("agent.subagents", json!({"id": a.id})).await?;
    assert_eq!(list["subagents"][0]["status"], "running", "{list}");
    #[cfg(unix)]
    assert_idle_holder_busy(&e, &a).await?;
    let procs = || -> i64 {
        e.ctx
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))
            .unwrap_or(-1)
    };
    assert_eq!(procs(), 1);
    e.call("agent.idle_cleanup.patch", json!({"force":true}))
        .await?;
    // Past the idle timeout (1s) and the runtime's OWN_WRITE_GRACE (3s), the
    // adapter writes a subagent's notification to the parent transcript.
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    assert_eq!(
        procs(),
        1,
        "the idle sweep stopped an adapter with running subagents"
    );
    let mut f = std::fs::OpenOptions::new().append(true).open(&transcript)?;
    std::io::Write::write_all(
        &mut f,
        lines(&[json!({"type": "user", "sessionId": "old-1", "cwd": cwd,
                       "message": {"role": "user", "content": "subagent progress"}})])
        .as_bytes(),
    )?;
    drop(f);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(procs(), 1, "the adapter's own write stopped it");
    assert!(
        !e.items(&a.id)
            .await?
            .iter()
            .any(|i| i.data["text"] == "subagent progress"),
        "the adapter's own write was imported as an outside turn"
    );

    // Once the subagent finishes on a delivered handback (TS `readChildOutcome`),
    // the adapter idles out as usual.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(subs.join("agent-a1.jsonl"))?;
    std::io::Write::write_all(
        &mut f,
        lines(&[
            json!({"type": "assistant", "isSidechain": true, "agentId": "a1",
                   "message": {"role": "assistant", "stop_reason": "tool_use", "content": [
                       {"type": "tool_use", "id": "hb", "name": "SubagentHandback", "input": {"message": "done"}}]}}),
            json!({"type": "user", "isSidechain": true, "agentId": "a1",
                   "message": {"content": [{"type": "tool_result", "tool_use_id": "hb", "content": "OK"}]}}),
        ])
        .as_bytes(),
    )?;
    drop(f);
    std::fs::write(
        subs.join("agent-a1.meta.json"),
        json!({"agentType": "Explore", "toolUseId": "toolu_bg", "finished": true}).to_string(),
    )?;
    until("idle adapter stopped", || procs() == 0).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn idle_release_hook_runs_once_after_the_last_runtime_exits() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        std::fs::read_to_string(&cfg)?.replacen(
            "[agents]\n",
            "[agents]\nidle_stop_secs = 1\nidle_release_hook = \"echo released >> idle-release.log\"\n",
            1,
        ),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let hook_log = e.dir.path().join("idle-release.log");
    let count = || {
        e.ctx
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT count(*) FROM agent_processes", [], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })
            .unwrap_or(-1)
    };

    let busy = e.create(Some("hang")).await?;
    until("busy agent prompt", || {
        e.log()
            .iter()
            .any(|m| m["params"]["prompt"][0]["text"] == "hang")
    })
    .await?;
    let idle = e.create(Some("hi")).await?;
    e.wait(&idle.id).await?;
    assert_eq!(count(), 2);

    until("first runtime released", || count() == 1).await?;
    assert!(!hook_log.exists(), "another agent was still running");
    let pid: u32 = e
        .ctx
        .db
        .with(|c| Ok(c.query_row("SELECT pid FROM agent_processes", [], |r| r.get(0))?))?;
    e.call("agent.cancel", json!({"id": busy.id})).await?;
    e.wait(&busy.id).await?;
    until("idle release hook", || {
        std::fs::read_to_string(&hook_log).as_deref().ok() == Some("released\n")
    })
    .await?;
    let still_running = tokio::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .await?
        .success();
    assert!(!still_running, "adapter still running when hook fired");
    until("released process record cleared", || count() == 0).await?;

    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents installed");
    agents.stop_idle().await;
    assert_eq!(std::fs::read_to_string(&hook_log)?, "released\n");

    e.call("agent.prompt", json!({"id": idle.id, "text": "again"}))
        .await?;
    e.wait(&idle.id).await?;
    until("idle release hook after reopening", || {
        std::fs::read_to_string(&hook_log).as_deref().ok() == Some("released\nreleased\n")
    })
    .await?;
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// `agent.sessions.list` reads Claude Code and Codex transcripts under the
/// provider's HOME, for the workspace's directory, newest first, without
/// sessions already adopted by an agent.
#[tokio::test]
async fn sessions_list_reads_provider_transcripts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let home = dir.path().join("home");
    let repo = std::fs::canonicalize(dir.path().join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut toml = std::fs::read_to_string(dir.path().join("config.toml"))?;
    for id in ["claude", "codex"] {
        toml.push_str(&format!(
            "\n[agents.providers.{id}]\ncommand = {bin:?}\nenv = {{ HOME = {:?}, FAKE_ACP_LOG = {:?} }}\n",
            home.to_string_lossy(),
            dir.path().join("acp.log").to_string_lossy(),
        ));
    }
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let cwd = repo.to_string_lossy().into_owned();
    let other = "/somewhere/else";

    // Claude Code: ~/.claude/projects/<cwd with non-alphanumerics as '-'>/<id>.jsonl
    let project = home
        .join(".claude/projects")
        .join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    std::fs::create_dir_all(&project)?;
    let lines = |v: &[Value]| -> String { v.iter().map(|l| format!("{l}\n")).collect() };
    let write = |path: &Path, body: String, age_secs: u64| -> anyhow::Result<()> {
        std::fs::write(path, body)?;
        let t = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(t)?;
        Ok(())
    };
    write(
        &project.join("c-titled.jsonl"),
        lines(&[
            json!({"type": "user", "sessionId": "c-titled", "cwd": cwd, "isMeta": true,
                   "message": {"role": "user", "content": "<command-name>/init</command-name>"}}),
            json!({"type": "user", "sessionId": "c-titled", "cwd": cwd,
                   "message": {"role": "user", "content": "fix   the\nbuild"}}),
            json!({"type": "user", "sessionId": "c-titled", "cwd": cwd, "isSidechain": true,
                   "message": {"role": "user", "content": "subagent prompt"}}),
            json!({"type": "user", "sessionId": "c-titled", "cwd": cwd,
                   "message": {"role": "user", "content": [{"type": "text", "text": "and the tests"}]}}),
            json!({"type": "custom-title", "sessionId": "c-titled", "customTitle": "Build fixes"}),
        ]) + "not json\n",
        30,
    )?;
    write(
        &project.join("c-adopted.jsonl"),
        lines(
            &[json!({"type": "user", "sessionId": "c-adopted", "cwd": cwd,
                       "message": {"role": "user", "content": "adopted already"}})],
        ),
        10,
    )?;
    // Another directory's session that encodes to the same folder is skipped.
    write(
        &project.join("c-elsewhere.jsonl"),
        lines(&[
            json!({"type": "user", "sessionId": "c-elsewhere", "cwd": other,
                       "message": {"role": "user", "content": "elsewhere"}}),
        ]),
        5,
    )?;

    // Codex: ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl, any cwd.
    let day = home.join(".codex/sessions/2026/11/29");
    std::fs::create_dir_all(&day)?;
    write(
        &day.join("rollout-2026-11-29T10-00-00-x-new.jsonl"),
        lines(&[
            json!({"type": "session_meta", "payload": {"id": "x-new", "cwd": cwd}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "<environment_context>cwd</environment_context>"}]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "add a flag"}]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
                   "content": [{"type": "output_text", "text": "done"}]}}),
        ]),
        20,
    )?;
    write(
        &day.join("rollout-2026-11-29T09-00-00-x-other.jsonl"),
        lines(&[json!({"type": "session_meta", "payload": {"id": "x-other", "cwd": other}})]),
        1,
    )?;
    write(
        &day.join("rollout-2026-11-29T08-00-00-x-old.jsonl"),
        lines(&[
            json!({"type": "session_meta", "payload": {"id": "x-old", "cwd": cwd}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "first"}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "second"}}),
        ]),
        60,
    )?;

    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    e.call(
        "agent.import",
        json!({"provider": "claude", "session_id": "c-adopted", "workspace_id": WS}),
    )
    .await?;
    let recent = e
        .ctx
        .call_internal::<Value>(
            "agent.sessions.recent",
            json!({"providers":["codex"],"since":0}),
        )
        .await?;
    let sessions = recent["sessions"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing sessions"))?;
    assert_eq!(sessions.iter().filter(|s| s["cwd"] == cwd).count(), 2);
    assert!(
        sessions
            .iter()
            .all(|s| s["provider"] == "codex" && s.get("title").is_none())
    );
    let empty = e
        .ctx
        .call_internal::<Value>(
            "agent.sessions.recent",
            json!({"providers":["claude"],"since":i64::MAX}),
        )
        .await?;
    assert_eq!(empty["sessions"], json!([]));
    assert!(
        e.call("agent.sessions.recent", json!({"since":0}))
            .await
            .is_err()
    );
    // Import checks the session ran in the workspace's directory.
    for (provider, id) in [
        ("claude", "c-elsewhere"),
        ("codex", "x-other"),
        ("claude", "missing"),
        ("codex", "missing"),
    ] {
        let err = e
            .call(
                "agent.import",
                json!({"provider": provider, "session_id": id, "workspace_id": WS}),
            )
            .await
            .err();
        assert_eq!(
            err.map(|e| e.code),
            Some("bad_request".into()),
            "{provider} {id}"
        );
    }
    // A refused import leaves no agent behind: only the adopted session has one.
    let agents = e.call("agent.list", json!({})).await?;
    let sessions: Vec<_> = agents
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| a["session_id"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(sessions, ["c-adopted"], "{agents}");

    let list = e
        .call("agent.sessions.list", json!({"workspace_id": WS}))
        .await?;
    let ids: Vec<_> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| s["session_id"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(ids, ["x-new", "c-titled", "x-old"], "{list}");
    assert_eq!(
        list[0],
        json!({"provider": "codex", "session_id": "x-new", "cwd": cwd, "title": "add a flag",
               "first_prompt": "add a flag", "last_prompt": "add a flag",
               "last_activity_at": list[0]["last_activity_at"]})
    );
    assert_eq!(list[1]["provider"], "claude");
    assert_eq!(list[1]["title"], "Build fixes");
    assert_eq!(list[1]["first_prompt"], "fix the build");
    assert_eq!(list[1]["last_prompt"], "and the tests");
    assert_eq!(list[2]["first_prompt"], "first");
    assert_eq!(list[2]["last_prompt"], "second");
    assert!(list[0]["last_activity_at"].as_i64() > list[1]["last_activity_at"].as_i64());

    // By cwd, one provider, limited.
    let one = e
        .call(
            "agent.sessions.list",
            json!({"cwd": cwd, "provider": "codex", "limit": 1}),
        )
        .await?;
    assert_eq!(one.as_array().map(Vec::len), Some(1));
    assert_eq!(one[0]["session_id"], "x-new");
    let none = e
        .call(
            "agent.sessions.list",
            json!({"cwd": other, "provider": "fake"}),
        )
        .await?;
    assert_eq!(none, json!([]));

    let missing = e.call("agent.sessions.list", json!({})).await;
    assert_eq!(missing.err().map(|e| e.code), Some("bad_request".into()));
    // A Viewer reads a workspace's sessions, not prompts from any host
    // directory: that needs `workspace.write` (docs/rs-accounts.md).
    let viewer = Caller::Client {
        name: "viewer".into(),
        account_id: paseo_core::auth::OWNER_ACCOUNT.into(),
        grants: paseo_core::permissions::preset("viewer"),
    };
    let listed = call_as(
        &e.ctx,
        &viewer,
        "agent.sessions.list",
        json!({"workspace_id": WS}),
    )
    .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(3));
    let denied = call_as(
        &e.ctx,
        &viewer,
        "agent.sessions.list",
        json!({"cwd": other}),
    )
    .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    // The import sheet is a client feature: agents may not read other
    // sessions' prompts.
    let agent = Caller::Agent {
        name: "x".into(),
        agent_id: "agt_x".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = call_as(
        &e.ctx,
        &agent,
        "agent.sessions.list",
        json!({"workspace_id": WS}),
    )
    .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// `agent.subagents` and `agent.subagent.timeline` read an imported
/// session's subagents from the provider's transcripts: Claude Code's
/// `<session>/subagents/agent-*.jsonl` files and Codex child rollouts.
#[tokio::test]
async fn subagents_read_provider_transcripts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let home = dir.path().join("home");
    let repo = std::fs::canonicalize(dir.path().join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut toml = std::fs::read_to_string(dir.path().join("config.toml"))?;
    for id in ["claude", "codex"] {
        toml.push_str(&format!(
            "\n[agents.providers.{id}]\ncommand = {bin:?}\nenv = {{ HOME = {:?}, FAKE_ACP_LOG = {:?} }}\n",
            home.to_string_lossy(),
            dir.path().join("acp.log").to_string_lossy(),
        ));
    }
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let cwd = repo.to_string_lossy().into_owned();
    let lines = |v: &[Value]| -> String { v.iter().map(|l| format!("{l}\n")).collect() };

    let project = home
        .join(".claude/projects")
        .join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    std::fs::create_dir_all(project.join("c-1/subagents"))?;
    std::fs::write(
        project.join("c-1.jsonl"),
        lines(&[
            json!({"type": "user", "sessionId": "c-1", "cwd": cwd, "timestamp": "2026-12-01T10:00:00Z",
                   "message": {"role": "user", "content": "explore the repo"}}),
            json!({"type": "assistant", "sessionId": "c-1", "cwd": cwd, "timestamp": "2026-12-01T10:00:01Z",
                   "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Task",
                     "input": {"subagent_type": "Explore", "description": "Map the crates", "prompt": "map"}}]}}),
            json!({"type": "user", "sessionId": "c-1", "cwd": cwd, "timestamp": "2026-12-01T10:00:09Z",
                   "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}}),
        ]),
    )?;
    std::fs::write(
        project.join("c-1/subagents/agent-a1.jsonl"),
        lines(&[
            json!({"type": "user", "isSidechain": true, "agentId": "a1", "timestamp": "2026-12-01T10:00:02Z",
                   "message": {"role": "user", "content": "map"}}),
            json!({"type": "assistant", "isSidechain": true, "agentId": "a1", "timestamp": "2026-12-01T10:00:05Z",
                   "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "three crates"}]}}),
        ]),
    )?;
    std::fs::write(
        project.join("c-1/subagents/agent-a1.meta.json"),
        json!({"agentType": "Explore", "toolUseId": "toolu_1", "finished": true}).to_string(),
    )?;

    let day = home.join(".codex/sessions/2026/12/01");
    std::fs::create_dir_all(&day)?;
    let (root, kid) = (
        "01a219ef-f9dc-71b0-aaa4-5b582437e98b",
        "01a219ff-b552-7e43-bf9c-0d703707b3ad",
    );
    std::fs::write(
        day.join(format!("rollout-2026-12-01T10-00-00-{root}.jsonl")),
        lines(&[
            json!({"type": "session_meta", "payload": {"id": root, "cwd": cwd}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "split the work"}}),
            json!({"type": "event_msg", "timestamp": "2026-12-01T10:00:01Z", "payload": {"type": "item_completed",
                   "item": {"type": "SubAgentActivity", "kind": "started", "id": "call_1",
                            "agent_thread_id": kid, "agent_path": "/root/worker"}}}),
        ]),
    )?;
    std::fs::write(
        day.join(format!("rollout-2026-12-01T10-00-01-{kid}.jsonl")),
        lines(&[
            json!({"type": "session_meta", "payload": {"id": kid, "cwd": cwd, "parent_thread_id": root,
                   "agent_path": "/root/worker"}}),
            json!({"type": "event_msg", "timestamp": "2026-12-01T10:00:02Z", "payload": {"type": "task_started"}}),
            json!({"type": "event_msg", "payload": {"type": "item_completed",
                   "item": {"type": "AgentMessage", "content": [{"type": "Text", "text": "working"}]}}}),
        ]),
    )?;

    let db_path = dir.path().join("subagents.db");
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx };
    let claude = e
        .call(
            "agent.import",
            json!({"provider": "claude", "session_id": "c-1", "workspace_id": WS}),
        )
        .await?;
    let list = e
        .call("agent.subagents", json!({"id": claude["id"]}))
        .await?;
    assert_eq!(list["active"], false);
    let subs = list["subagents"].as_array().cloned().unwrap_or_default();
    assert_eq!(subs.len(), 1, "{list}");
    assert_eq!(subs[0]["id"], "toolu_1");
    assert_eq!(subs[0]["title"], "Explore");
    assert_eq!(subs[0]["description"], "Map the crates");
    assert_eq!(subs[0]["status"], "completed");
    let archive = "agent.provider_subagents.archive";
    let id = &claude["id"];
    for filter in [
        json!({"id":id,"subagent_ids":[]}),
        json!({"id":id,"parent_subagent_id":"nested"}),
    ] {
        assert_eq!(e.call(archive, filter).await?["archived"], json!([]));
    }
    let result = e
        .call(
            archive,
            json!({"id":id,"parent_subagent_id":null,"subagent_ids":["toolu_1","missing"]}),
        )
        .await?;
    let stamp = &result["archived"][0]["archived_at"];
    assert!(stamp.is_i64());
    assert_eq!(
        result["archived"],
        json!([{"subagent_id":"toolu_1","archived_at":stamp}])
    );
    let Env { dir, ctx } = e;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx };
    assert_eq!(e.call(archive, json!({"id":id})).await?, result);
    assert_eq!(
        e.call("agent.subagents", json!({"id":id})).await?["subagents"],
        json!([])
    );
    let all = e
        .call("agent.subagents", json!({"id":id,"include_archived":true}))
        .await?;
    assert_eq!(&all["subagents"][0]["archived_at"], stamp);
    let tl = e
        .call(
            "agent.subagent.timeline",
            json!({"id": claude["id"], "subagent": "toolu_1"}),
        )
        .await?;
    assert_eq!(tl["descriptor"], all["subagents"][0]);
    let texts: Vec<_> = tl["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| (i["kind"].clone(), i["data"]["text"].clone()))
        .collect();
    assert_eq!(
        texts,
        [
            (json!("user_message"), json!("map")),
            (json!("assistant_message"), json!("three crates"))
        ]
    );
    let missing = e
        .call(
            "agent.subagent.timeline",
            json!({"id": claude["id"], "subagent": "toolu_x"}),
        )
        .await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

    let codex = e
        .call(
            "agent.import",
            json!({"provider": "codex", "session_id": root, "workspace_id": WS}),
        )
        .await?;
    let list = e
        .call("agent.subagents", json!({"id": codex["id"]}))
        .await?;
    assert_eq!(list["active"], true, "the child is still running");
    assert_eq!(
        e.call(archive, json!({"id":codex["id"]})).await?,
        json!({"archived":[],"skipped_ids":[kid]})
    );
    assert_eq!(list["subagents"][0]["id"], kid);
    assert_eq!(list["subagents"][0]["title"], "worker");
    assert_eq!(list["subagents"][0]["tool_call_id"], "call_1");
    let tl = e
        .call(
            "agent.subagent.timeline",
            json!({"id": codex["id"], "subagent": kid}),
        )
        .await?;
    assert_eq!(tl["items"][0]["data"]["text"], "working");

    let append = |status: &str| -> anyhow::Result<()> {
        use std::io::Write;
        let path = day.join(format!("rollout-2026-12-01T10-00-01-{kid}.jsonl"));
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        writeln!(
            file,
            "{}",
            json!({"type":"event_msg","payload":{"type":status}})
        )?;
        Ok(())
    };
    let params = json!({"id":codex["id"]});
    append("turn_aborted")?;
    assert_eq!(
        e.call(archive, params.clone()).await?["archived"][0]["subagent_id"],
        kid
    );
    append("task_complete")?;
    assert_eq!(
        e.call("agent.subagents", params.clone()).await?["subagents"],
        json!([])
    );
    append("task_started")?;
    let resumed = e.call("agent.subagents", params.clone()).await?;
    assert_eq!(resumed["subagents"][0]["status"], "running");
    append("task_complete")?;
    let finished = e.call("agent.subagents", params.clone()).await?;
    assert_eq!(finished["subagents"][0]["status"], "completed");
    assert!(finished["subagents"][0]["archived_at"].is_null());

    // It runs in the agent's provider process, so the next daemon finds none running.
    append("task_started")?;
    let Env { dir, ctx } = e;
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx };
    let after = e.call("agent.subagents", params).await?;
    assert_eq!(after["subagents"][0]["status"], "canceled", "{after}");
    assert_eq!(after["active"], false);
    Ok(())
}

#[tokio::test]
async fn cold_plugin_session_listing() -> anyhow::Result<()> {
    let log = tempfile::NamedTempFile::new()?;
    let dir = antigravity_home(&format!(
        "FAKE_ACP_LIST = '1', FAKE_ACP_LOG = {:?}",
        log.path()
    ))?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let caller = phone();
    let list = || {
        call_as(
            &ctx,
            &caller,
            "agent.sessions.list",
            json!({"workspace_id": WS,"limit":1,"provider":"antigravity"}),
        )
    };
    let (first, second) = tokio::join!(list(), list());
    let mut rows = first?;
    assert_eq!(rows, second?);
    // The temp folder can sit behind a symlink (macOS `/var`).
    let cwd = Path::new(rows[0]["cwd"].as_str().unwrap_or_default()).canonicalize()?;
    rows[0]["cwd"] = json!(cwd);
    assert_eq!(
        rows,
        json!([{"provider":"antigravity","session_id":"agy-saved","cwd":dir.path().join("repo").canonicalize()?,"title":"Latest","last_activity_at":2000}])
    );
    let lines = std::fs::read_to_string(log.path())?;
    assert_eq!(lines.matches("\"initialize\"").count(), 1);
    assert!(!lines.contains("session/new"));
    import_antigravity(&ctx).await?;
    assert_eq!(list().await?[0]["session_id"], "old");
    Ok(())
}

#[tokio::test]
async fn cold_plugin_session_listing_checks_capabilities_and_status() -> anyhow::Result<()> {
    for (env, connects) in [("", true), ("FAKE_ACP_VERSION = '1.5.0',", false)] {
        let log = tempfile::NamedTempFile::new()?;
        let dir = antigravity_home(&format!("{env} FAKE_ACP_LOG = {:?}", log.path()))?;
        let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
        for _ in 0..2 {
            let rows = call_as(
                &ctx,
                &phone(),
                "agent.sessions.list",
                json!({"workspace_id": WS, "provider":"antigravity"}),
            )
            .await?;
            assert_eq!(rows, json!([]));
        }
        let lines = std::fs::read_to_string(log.path())?;
        assert_eq!(
            lines.matches("\"initialize\"").count(),
            usize::from(connects)
        );
        assert!(!lines.contains("session/list"));
    }
    Ok(())
}

#[tokio::test]
async fn cold_plugin_session_listing_retries_status_and_stops_on_shutdown() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Gated {
        checks: AtomicUsize,
        started: tokio::sync::Notify,
    }
    #[async_trait]
    impl paseo_plugin::ProviderPlugin for Gated {
        fn id(&self) -> &str {
            "gated"
        }
        fn name(&self) -> &str {
            "Gated"
        }
        fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
            let mut launch =
                paseo_plugin::ProviderLaunch::new(env!("CARGO_BIN_EXE_paseo-fake-acp"), &[]);
            launch.env.insert("FAKE_ACP_LIST".into(), "1".into());
            vec![launch]
        }
        async fn status(
            &self,
            _: Option<&paseo_plugin::ProviderLaunch>,
        ) -> paseo_plugin::ProviderStatus {
            let check = self.checks.fetch_add(1, Ordering::SeqCst);
            if check >= 2 {
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            paseo_plugin::ProviderStatus {
                available: check == 1,
                diagnostic: None,
            }
        }
    }
    let dir = antigravity_home("")?;
    let gate = Arc::new(Gated::default());
    let (ctx, _) = boot_with(dir.path(), Db::open_in_memory()?, vec![gate.clone()]).await?;
    // Enabling providers checks status before the first session listing.
    gate.checks.store(0, Ordering::SeqCst);
    let caller = phone();
    let list = || {
        call_as(
            &ctx,
            &caller,
            "agent.sessions.list",
            json!({"provider":"gated","workspace_id":WS}),
        )
    };
    assert_eq!(list().await?, json!([]));
    assert_eq!(list().await?[0]["session_id"], "agy-saved");
    let stop = async {
        gate.started.notified().await;
        paseo_agents::shutdown(&ctx).await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(list(), stop) }).await?;
    assert!(result.is_err());
    Ok(())
}

#[tokio::test]
async fn cold_plugin_session_listing_import_restores_agy_and_follows_children() -> anyhow::Result<()>
{
    use std::io::Write;
    let data = tempfile::tempdir()?;
    let dir = antigravity_home(&format!(
        "ANTIGRAVITY_HOME = {:?}, FAKE_ACP_LIST = '1'",
        data.path()
    ))?;
    let append = |id: &str, records: &[Value]| -> anyhow::Result<()> {
        let logs = data
            .path()
            .join("brain")
            .join(id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs)?;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(logs.join("transcript.jsonl"))?;
        for row in records {
            writeln!(file, "{row}")?;
        }
        Ok(())
    };
    let launch = |id: &str, prompt: &str| {
        append(
            "agy-saved",
            &[
                json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"invoke_subagent","args":{"Prompt":prompt,"Role":"Scout"}}]}),
                json!({"type":"GENERIC","content":format!("Created the following subagent: {}",json!({"conversationId":id}))}),
            ],
        )
    };
    launch("past", "earlier")?;
    append(
        "past",
        &[json!({"type":"PLANNER_RESPONSE","content":"previous result","status":"DONE"})],
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let caller = phone();
    let saved = call_as(
        &ctx,
        &caller,
        "agent.sessions.list",
        json!({"workspace_id":WS,"provider":"antigravity"}),
    )
    .await?;
    assert_eq!(saved[0]["session_id"], "agy-saved");
    let agent = import_antigravity(&ctx).await?;
    let id = &agent["id"];
    let list = || call_as(&ctx, &caller, "agent.subagents", json!({"id":id}));
    let past = list().await?;
    assert_eq!(past["subagents"][0]["status"], "completed", "{past}");
    let history = call_as(
        &ctx,
        &caller,
        "agent.subagent.timeline",
        json!({"id":id,"subagent":"past"}),
    )
    .await?;
    assert_eq!(history["items"][0]["data"]["text"], "previous result");
    call_as(
        &ctx,
        &caller,
        "agent.prompt",
        json!({"id":id,"text":"Delegate and relay"}),
    )
    .await?;
    call_as(
        &ctx,
        &caller,
        "agent.wait",
        json!({"id":id,"timeout_ms":10000}),
    )
    .await?;
    launch("live", "check host")?;
    let live = list().await?;
    assert_eq!(
        live["subagents"][1]["tool_call_id"], "call_14389259621460517779",
        "{live}"
    );
    assert_eq!(live["subagents"][1]["status"], "running");
    append(
        "agy-saved",
        &[
            json!({"type":"SYSTEM_MESSAGE","content":"sender=system content=Subagent live has gone idle."}),
        ],
    )?;
    assert_eq!(list().await?["subagents"][1]["status"], "completed");
    Ok(())
}

/// An agent may archive itself (TS `archive_agent`), once its turn has ended.
#[tokio::test]
async fn an_agent_archives_itself_after_its_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let archive = |id: String| {
        let me = agent_caller(&e, &id);
        e.ctx
            .call_local(me, "agent.archive", json!({"id": id}), None, None)
    };
    let a = e.create(Some("slow please")).await?;
    let kept = e.create(Some("slow first")).await?;
    let stopped = e.create(Some("slow please")).await?;
    for id in [&a.id, &kept.id, &stopped.id] {
        assert_eq!(archive(id.clone()).await?["archived"], false);
    }
    // Another prompt or Stop keeps the agent.
    e.call("agent.prompt", json!({"id": kept.id, "text": "more"}))
        .await?;
    e.call("agent.cancel", json!({"id": stopped.id})).await?;

    let get = |id: String| {
        let e = &e;
        async move {
            anyhow::Ok(serde_json::from_value::<Agent>(
                e.call("agent.get", json!({"id": id})).await?,
            )?)
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !get(a.id.clone()).await?.archived {
        assert!(tokio::time::Instant::now() < deadline, "never archived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let items = e.items(&a.id).await?;
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(ends[0].data["reason"], "end_turn", "{items:?}");
    e.wait(&kept.id).await?;
    e.wait(&stopped.id).await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!get(kept.id).await?.archived);
    assert!(!get(stopped.id).await?.archived);
    Ok(())
}

/// Agents stop only their own children, unless the user asked for another one.
#[tokio::test]
async fn agents_stop_others_only_when_the_user_asked() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    let other = e.create(Some("slow please")).await?;
    e.wait(&a.id).await?;
    let me = agent_caller(&e, &a.id);
    let call = |method: &'static str, params: Value| {
        e.ctx.call_local(me.clone(), method, params, None, None)
    };
    for method in ["agent.cancel", "agent.archive"] {
        let err = call(method, json!({"id": other.id})).await.err();
        assert!(
            err.is_some_and(|e| e.code == "forbidden" && e.message.contains("user_requested")),
            "{method}"
        );
    }
    let asked = json!({"id": other.id, "user_requested": true});
    call("agent.cancel", asked.clone()).await?;
    assert_eq!(
        call("agent.archive", asked.clone()).await?["archived"],
        true
    );
    // Not a way to delete another agent.
    let err = call("agent.delete", asked).await.err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// The provider can take a while to open a session. A workspace archived meanwhile gets no agent.
#[tokio::test]
async fn an_import_into_a_workspace_archived_meanwhile_is_refused() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gate = dir.path().join("go");
    write_config_with(
        dir.path(),
        &format!(", FAKE_ACP_INIT_GATE = {:?}", gate.to_string_lossy()),
    )?;
    std::fs::create_dir_all(dir.path().join("repo4"))?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let import = e.call(
        "agent.import",
        json!({"provider": "fake", "session_id": "old-1", "workspace_id": "wks_4"}),
    );
    let archive = async {
        while e.log().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::write(e.dir.path().join("repo4.archived"), "")?;
        std::fs::write(&gate, "")
    };
    let (imported, archived) = tokio::join!(import, archive);
    archived?;
    let refused = imported.err().map(|e| (e.code, e.message));
    let message = "workspace is no longer active".to_string();
    assert_eq!(refused, Some(("conflict".into(), message)));
    assert_eq!(e.call("agent.list", json!({})).await?, json!([]));
    let running: i64 = e
        .ctx
        .db
        .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))?;
    assert_eq!(running, 0);
    Ok(())
}
