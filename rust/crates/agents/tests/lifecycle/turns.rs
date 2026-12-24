//! A turn from prompt to end: streaming, permissions, Stop and crashes.

use super::*;

#[tokio::test]
async fn results_are_objects() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
    let mut reg = paseo_core::Registry::default();
    paseo_agents::init(&ctx, &mut reg).await?;
    assert_eq!(reg.scalar_results(), Vec::<&str>::new());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn holder_reads_the_same_agent_after_controller_replacement() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use paseo_agents::{Agents, holder};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let env = env().await?;
    let agent = env.create(None).await?;
    let agents = env.ctx.services.get::<Agents>().expect("agent runtime");
    let listener = holder::Listener::bind(agents.clone())?;
    assert!(holder::Listener::bind(agents).is_err());

    let home = env.dir.path();
    let endpoint = home.join("agent-holder");
    let record = endpoint.join("endpoint.json");
    let socket = endpoint.join("s");
    let mode = |path: &Path| Ok::<_, std::io::Error>(path.metadata()?.permissions().mode() & 0o777);
    assert_eq!(mode(&endpoint)?, 0o700);
    assert_eq!(mode(&record)?, 0o600);
    assert_eq!(mode(&socket)?, 0o600);

    let serving = tokio::spawn(listener.serve());
    let mut original = holder::Controller::connect(home).await?;
    let expected = env.call("agent.get", json!({ "id": agent.id })).await?;
    assert_eq!(
        serde_json::to_value(original.get(&agent.id).await?)?,
        expected
    );
    let missing = original
        .get("agt_missing")
        .await
        .expect_err("unknown agent");
    assert_eq!(
        missing
            .downcast_ref::<ApiError>()
            .map(|error| error.code.as_str()),
        Some("not_found")
    );

    let hello: Value = serde_json::from_slice(&std::fs::read(record)?)?;
    for invalid in [
        json!({ "op": "get", "id": agent.id }),
        json!({ "protocol": hello["protocol"], "secret": "wrong" }),
        json!({ "protocol": 0, "secret": hello["secret"] }),
    ] {
        let mut stream = UnixStream::connect(&socket).await?;
        let payload = serde_json::to_vec(&invalid)?;
        stream.write_u32(payload.len() as u32).await?;
        stream.write_all(&payload).await?;
        let closed = tokio::time::timeout(Duration::from_secs(2), stream.read_u8()).await?;
        assert_eq!(
            closed.expect_err("no unauthenticated response").kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }
    assert_eq!(original.get(&agent.id).await?.id, agent.id);

    let mut replacement = holder::Controller::connect(home).await?;
    assert!(original.get(&agent.id).await.is_err());

    env.call(
        "agent.rename",
        json!({ "id": agent.id, "title": "Renamed through the daemon" }),
    )
    .await?;
    assert_eq!(
        replacement.get(&agent.id).await?.title,
        "Renamed through the daemon"
    );

    drop(replacement);
    let mut reconnected = holder::Controller::connect(home).await?;
    assert_eq!(
        reconnected.get(&agent.id).await?.title,
        "Renamed through the daemon"
    );

    serving.abort();
    assert!(serving.await.expect_err("fixture stopped").is_cancelled());
    assert!(!endpoint.exists());
    Ok(())
}

#[tokio::test]
async fn full_turn_streams_into_timeline() -> anyhow::Result<()> {
    let e = env().await?;
    let mut events = e.ctx.events.subscribe();
    let mut agents_sub = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    assert_eq!(agents_sub.snapshot, Some(json!([])));

    let a = e.create(Some("hello there\nsecond line")).await?;
    // No adapter yet: Starting until it is up, then Running.
    assert_eq!(a.status, AgentStatus::Starting);
    assert_eq!(a.title, "hello there");
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert!(done.session_id.is_some());
    assert_eq!(done.mode.as_deref(), Some("default"));
    assert_eq!(done.model.as_deref(), Some("m1"));
    assert!(done.capabilities.contains(&"set_mode".to_string()));

    let items = e.items(&a.id).await?;
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TimelineKind::UserMessage,
            TimelineKind::Thought,
            TimelineKind::AssistantMessage,
            TimelineKind::ToolCall,
            TimelineKind::Plan,
            TimelineKind::AssistantMessage,
            TimelineKind::TurnEnd,
        ]
    );
    assert!(items.iter().all(|i| i.done), "{items:?}");
    assert_eq!(items[0].data["sender"], "phone");
    assert_eq!(items[2].data["text"], "Echo: hello there\nsecond line");
    assert_eq!(items[3].data["status"], "completed");
    assert_eq!(items[3].data["input"], json!({"path": "README.md"}));
    assert_eq!(items[6].data["reason"], "end_turn");
    let indexes: Vec<_> = items.iter().map(|i| i.index).collect();
    assert_eq!(indexes, (0..7).collect::<Vec<u64>>());

    // after/limit paging.
    let page: Vec<TimelineItem> = serde_json::from_value(
        e.call(
            "agent.timeline.get",
            json!({"id": a.id, "after": 1, "limit": 2}),
        )
        .await?,
    )?;
    assert_eq!(page.iter().map(|i| i.index).collect::<Vec<_>>(), vec![2, 3]);

    // Nobody watched: finished attention + event.
    raised(&e.ctx, AttentionKind::AgentFinished, &a.id).await?;
    let ev = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ev) = events.recv().await
                && ev.kind == "agent.finished"
            {
                return ev;
            }
        }
    })
    .await?;
    assert_eq!(ev.data["agent_id"], json!(a.id));
    assert_eq!(ev.data["workspace_id"], WS);

    // `agents` topic carried upserts.
    let first = tokio::time::timeout(Duration::from_secs(5), agents_sub.events.next()).await?;
    assert!(
        matches!(first, Some(SubEvent::Delta { delta, .. }) if delta["item"]["id"] == json!(a.id))
    );

    // The adapter got our MCP endpoint with the agent's own token.
    let log = e.log();
    let new = log
        .iter()
        .find(|m| m["method"] == "session/new")
        .ok_or_else(|| anyhow::anyhow!("no session/new"))?;
    let paseo = &new["params"]["mcpServers"][0];
    assert_eq!(paseo["type"], "http");
    assert_eq!(paseo["url"], format!("http://{UNUSED_ADDRESS}/mcp"));
    let bearer = paseo["headers"][0]["value"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches("Bearer ");
    match e.ctx.auth.verify(bearer).await? {
        Some(Caller::Agent {
            agent_id,
            workspace_id,
            ..
        }) => {
            assert_eq!(agent_id, a.id);
            assert_eq!(workspace_id, WS);
        }
        other => anyhow::bail!("token did not verify as the agent: {other:?}"),
    }
    let init = log
        .iter()
        .find(|m| m["method"] == "initialize")
        .ok_or_else(|| anyhow::anyhow!("no initialize"))?;
    assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);

    // Next prompt reuses the process and clears the finished attention.
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    assert_eq!(r["queued"], false);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::AgentFinished, a.id.clone()))
    );
    e.wait(&a.id).await?;
    assert_eq!(
        e.log()
            .iter()
            .filter(|m| m["method"] == "initialize")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn disabling_host_mcp_injection_omits_only_the_paseo_server_from_new_sessions()
-> anyhow::Result<()> {
    let e = env().await?;
    assert_eq!(
        e.call("daemon.mcp_injection.get", json!({})).await?["enabled"],
        json!(true)
    );
    e.call("daemon.mcp_injection.set", json!({"enabled": false}))
        .await?;
    assert_eq!(
        e.call("daemon.mcp_injection.get", json!({})).await?["enabled"],
        json!(false)
    );
    let agent = e.create(Some("start with host MCP disabled")).await?;
    e.wait(&agent.id).await?;
    let new = e
        .log()
        .into_iter()
        .find(|m| m["method"] == "session/new")
        .ok_or_else(|| anyhow::anyhow!("no session/new"))?;
    let servers = new["params"]["mcpServers"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no MCP server list"))?;
    assert!(servers.iter().all(|server| server["name"] != "paseo"));
    Ok(())
}

#[tokio::test]
/// A watched agent still raises `agent_finished`: an open subscription is
/// no sign the user is looking (the app clears the item when they are).
async fn watched_agent_streams_deltas_and_still_asks_for_attention() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.timeline", json!({"id": a.id}), None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));
    assert_eq!(sub.watch.as_deref(), Some(a.id.as_str()));
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    e.wait(&a.id).await?;
    let mut seen = vec![];
    while let Ok(Some(SubEvent::Delta { delta, .. })) =
        tokio::time::timeout(Duration::from_millis(300), sub.events.next()).await
    {
        seen.push(delta);
    }
    assert!(
        seen.iter().any(|d| d["item"]["kind"] == "turn_end"),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|d| d["item"]["kind"] == "assistant_message" && d["item"]["done"] == true)
    );
    raised(&e.ctx, AttentionKind::AgentFinished, &a.id).await?;
    assert_eq!(
        attention(&e.ctx).await?,
        [(AttentionKind::AgentFinished, a.id.clone())]
    );
    Ok(())
}

#[tokio::test]
async fn permission_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    let blocked = e.wait(&a.id).await?;
    assert_eq!(blocked.status, AgentStatus::Blocked);
    raised(&e.ctx, AttentionKind::PermissionPending, &a.id).await?;

    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    assert!(!perm.done);
    assert_eq!(perm.data["title"], "Edit main.rs");
    // From the earlier `tool_call` update and from the request itself.
    assert_eq!(perm.data["kind"], "edit");
    assert_eq!(perm.data["input"], json!({"path": "main.rs"}));
    assert_eq!(perm.data["content"][0]["type"], "diff");
    assert_eq!(
        perm.data["detail"],
        json!({"type": "edit", "file_path": "main.rs", "old_string": "a", "new_string": "b"})
    );
    let request_id = perm.data["request_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    let bad = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": request_id, "option_id": "nope"}),
        )
        .await;
    assert_eq!(bad.err().map(|e| e.code), Some("bad_request".into()));

    // Agents cannot answer permissions.
    let agent_caller = Caller::Agent {
        name: "x".into(),
        agent_id: "agt_x".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = e
        .ctx
        .call_local(
            agent_caller,
            "agent.permission.respond",
            json!({"id": a.id, "request_id": request_id, "option_id": "allow"}),
            None,
            None,
        )
        .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));

    // The pending request is listed, for this agent and across agents.
    let one = e.call("agent.permissions", json!({"id": a.id})).await?;
    let all = e.call("agent.permissions", json!({})).await?;
    assert_eq!(one, all);
    assert_eq!(one.as_array().map(Vec::len), Some(1), "{one}");
    assert_eq!(one[0]["agent_id"], json!(a.id));
    assert_eq!(one[0]["request_id"], json!(request_id));
    assert_eq!(one[0]["title"], "Edit main.rs");
    assert_eq!(one[0]["item_id"], json!(perm.id));
    assert_eq!(one[0]["options"][0]["id"], "allow");
    assert!(one[0]["options"][0]["kind"].is_string(), "{one}");
    // Out-of-scope callers see none of it.
    let other_ws = Caller::Agent {
        name: "y".into(),
        agent_id: "agt_y".into(),
        workspace_id: "wsp_other".into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    assert!(one[0].get("review").is_none());
    assert!(
        e.ctx
            .subscribe_local(other_ws.clone(), "agents", Value::Null, None)
            .await
            .is_err()
    );
    let directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let snapshot = directory.snapshot.unwrap_or_default();
    let request = &snapshot[0]["pending_permissions"][0];
    assert_eq!(request["request_id"], request_id);
    assert_eq!(request["review"]["data"]["detail"], perm.data["detail"]);
    let hidden = call_as(&e.ctx, &other_ws, "agent.permissions", json!({})).await?;
    assert_eq!(hidden, json!([]));

    let answered: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.decide",
            json!({"id": a.id, "request_id": request_id, "behavior": "allow"}),
        )
        .await?,
    )?;
    assert!(answered.done);
    let duplicate = e
        .call(
            "agent.permission.respond",
            json!({"id":a.id,"request_id":request_id,"option_id":"allow"}),
        )
        .await;
    assert!(duplicate.is_err());
    let mut resumed = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, Some(directory.seq))
        .await?;
    assert!(resumed.snapshot.is_none());
    let event = tokio::time::timeout(Duration::from_secs(5), resumed.events.next()).await?;
    assert!(
        matches!(event,Some(SubEvent::Delta{delta,..}) if delta["item"]["id"]==a.id && delta["item"].get("pending_permissions").is_none())
    );
    assert_eq!(answered.data["answered_by"], "phone");
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    let items = e.items(&a.id).await?;
    assert_eq!(
        of_kind(&items, TimelineKind::ToolCall)[0].data["status"],
        "completed"
    );
    assert_eq!(
        of_kind(&items, TimelineKind::Permission)[0].data["answer"],
        "allow"
    );
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "edited"
    );
    Ok(())
}

#[tokio::test]
async fn reload_resumes_session_and_runs_queued_prompt_after_interrupted_turn() -> anyhow::Result<()>
{
    let e = env().await?;
    let a = e.create(Some("hang")).await?;
    until("first prompt reached provider", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let before: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert!(before.session_id.is_some());
    let queued = e
        .call("agent.prompt", json!({"id": a.id, "text": "after reload"}))
        .await?;
    assert_eq!(queued["queued"], true);

    e.call("agent.session.reload", json!({"id": a.id})).await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert_eq!(done.session_id, before.session_id);
    assert_eq!(e.call("agent.queue", json!({"id": a.id})).await?, json!([]));
    assert_eq!(
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/load")
            .count(),
        1
    );
    let items = e.items(&a.id).await?;
    let turns = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].data["reason"], "cancelled");
    assert_eq!(turns[1].data["reason"], "end_turn");
    Ok(())
}

/// Voice mode (TS `voice-config.ts`): while it talks to the agent, `speak` is approved unasked;
/// when it stops, its instructions go ahead of the agent's next prompt, once.
#[tokio::test]
async fn voice_mode_approves_speak_and_tells_the_agent_when_it_ends() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let voice = |params: Value| {
        e.ctx
            .call_local(Caller::Internal, "agent.voice_mode.set", params, None, None)
    };
    voice(json!({"id": a.id, "enabled": true})).await?;
    e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "speak permission"}),
    )
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "edited"
    );
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());

    const OFF: &str = "<paseo_voice_mode>\nPaseo voice mode is now off. Ignore any earlier Paseo voice mode instructions in this thread.\n</paseo_voice_mode>";
    voice(json!({"id": a.id, "enabled": false, "instructions": OFF})).await?;
    for text in ["hello", "again"] {
        e.call("agent.prompt", json!({"id": a.id, "text": text}))
            .await?;
        e.wait(&a.id).await?;
    }
    let prompts: Vec<Value> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| m["params"]["prompt"].clone())
        .collect();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[1][0], json!({"type": "text", "text": OFF}));
    assert!(
        !prompts[2].to_string().contains("paseo_voice_mode"),
        "{}",
        prompts[2]
    );

    // Off again, speak asks like any tool.
    e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "speak permission"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    Ok(())
}

#[tokio::test]
async fn cancel_ends_the_turn() -> anyhow::Result<()> {
    cancel_ends_the_turn_for("hang").await
}

/// An adapter that fails the prompt in answer to `session/cancel` still ends
/// the turn as cancelled, not as an agent error.
#[tokio::test]
async fn cancel_answered_with_an_error_ends_the_turn() -> anyhow::Result<()> {
    cancel_ends_the_turn_for("hang fail-on-cancel").await
}

async fn cancel_ends_the_turn_for(prompt: &str) -> anyhow::Result<()> {
    let e = env().await?;
    let mut events = e.ctx.events.subscribe();
    let a = e.create(Some(prompt)).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert_eq!(
        of_kind(&items, TimelineKind::TurnEnd)[0].data["reason"],
        "cancelled"
    );
    assert!(of_kind(&items, TimelineKind::Error).is_empty());
    assert_eq!(
        of_kind(&items, TimelineKind::TurnEnd)[0].data["cancelled_by"],
        "phone"
    );
    assert!(e.log().iter().any(|m| m["method"] == "session/cancel"));
    // A cancelled turn is not "finished" work: no badge, no agent.finished.
    // It still ends a turn, so the `turn_finished` hook fires with `cancelled`.
    assert!(attention(&e.ctx).await?.is_empty());
    let mut turn_reasons = vec![];
    while let Ok(ev) = events.try_recv() {
        assert_ne!(ev.kind, "agent.finished", "{ev:?}");
        assert_ne!(ev.kind, "agent.error", "{ev:?}");
        if ev.kind == "agent.turn_finished" && ev.data["agent_id"] == a.id.as_str() {
            turn_reasons.push(ev.data["reason"].clone());
        }
    }
    assert_eq!(turn_reasons, vec![json!("cancelled")]);
    Ok(())
}

#[tokio::test]
async fn crash_becomes_an_error() -> anyhow::Result<()> {
    let e = env().await?;
    let mut events = e.ctx.events.subscribe();
    let a = e.create(Some("crash now")).await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    let items = e.items(&a.id).await?;
    let err = of_kind(&items, TimelineKind::Error)[0];
    assert!(
        err.data["message"]
            .as_str()
            .is_some_and(|m| m.contains("boom")),
        "{err:?}"
    );
    raised(&e.ctx, AttentionKind::AgentError, &a.id).await?;
    let ev = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ev) = events.recv().await
                && ev.kind == "agent.error"
            {
                return ev;
            }
        }
    })
    .await?;
    assert_eq!(ev.data["agent_id"], json!(a.id));

    // The next prompt starts a fresh process and resumes the session.
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert!(e.log().iter().any(|m| m["method"] == "session/load"));
    Ok(())
}
