use super::*;

#[tokio::test]
async fn restart_recovers_interrupted_agents() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        ctx1.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hello"}),
            None,
            None,
        )
        .await?,
    )?;
    ctx1.call_local(phone(), "agent.wait", json!({"id": a.id}), None, None)
        .await?;
    ctx1.call_local(
        phone(),
        "agent.prompt",
        json!({"id": a.id, "text": "hang"}),
        None,
        None,
    )
    .await?;
    let home = dir.path().to_path_buf();
    until("hang prompt", || {
        read_log(&home)
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
            == 2
    })
    .await?;
    let session = ctx1
        .call_local(phone(), "agent.get", json!({"id": a.id}), None, None)
        .await?["session_id"]
        .clone();
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    let (ctx2, mut events) = boot_watching(dir.path(), Db::open(&db_path)?).await?;
    let call = |m: &'static str, p: Value| {
        let ctx = ctx2.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let back: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(back.status, AgentStatus::Idle);
    assert_eq!(back.session_id.as_deref(), session.as_str());
    let loads = || {
        read_log(dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/load")
            .collect::<Vec<_>>()
    };
    let prompts = || {
        read_log(dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
    };
    assert!(loads().is_empty());
    let items: Vec<TimelineItem> =
        serde_json::from_value(call("agent.timeline.get", json!({"id": a.id})).await?)?;
    let n = items.len();
    assert!(n >= 2, "{items:#?}");
    assert_eq!(items[n - 2].kind, TimelineKind::System);
    assert_eq!(items[n - 1].kind, TimelineKind::TurnEnd);
    assert_eq!(items[n - 1].data["reason"], "interrupted");
    assert!(items.iter().all(|i| i.done));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(prompts(), 2);
    assert!(loads().is_empty());
    assert!(
        attention(&ctx2)
            .await?
            .contains(&(AttentionKind::AgentError, a.id.clone()))
    );
    let mut errors = vec![];
    loop {
        use tokio::sync::broadcast::error::TryRecvError;
        match events.try_recv() {
            Ok(ev) if ev.kind == "agent.error" => errors.push(ev.data["agent_id"].clone()),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    assert_eq!(errors, vec![json!(a.id)]);
    let before = items.len();

    call("agent.prompt", json!({"id": a.id, "text": "after restart"})).await?;
    let done: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert_eq!(loads().len(), 1);
    assert_eq!(loads()[0]["params"]["sessionId"], session);
    assert_eq!(prompts(), 3);
    let items: Vec<TimelineItem> =
        serde_json::from_value(call("agent.timeline.get", json!({"id": a.id})).await?)?;
    assert!(!items.iter().any(|i| i.data["text"] == "earlier answer"));
    assert!(items.len() > before);
    ctx2.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn stop_holds_queue_across_restart_until_promoted_or_prompted() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let db_path = home.join("paseo.db");
    write_config(home)?;
    let ctx = boot(home, Db::open(&db_path)?).await?;
    let agent = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
    )
    .await?;
    let id = &agent["id"];
    let params = json!({"id": id});
    until("initial prompt", || {
        read_log(home)
            .iter()
            .any(|entry| entry["method"] == "session/prompt")
    })
    .await?;
    for text in ["first", "second", "third"] {
        call_as(
            &ctx,
            &phone(),
            "agent.prompt",
            json!({"id":id, "text":text}),
        )
        .await?;
    }
    call_as(&ctx, &phone(), "agent.cancel", params.clone()).await?;
    call_as(&ctx, &phone(), "agent.wait", params.clone()).await?;
    let held = call_as(&ctx, &phone(), "agent.queue", params.clone()).await?;
    assert_eq!(queue_texts(&held), ["first", "second", "third"]);
    assert_eq!(held[0]["held"], true);
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    let ctx = boot(home, Db::open(&db_path)?).await?;
    call_as(&ctx, &phone(), "agent.wait", params.clone()).await?;
    assert_eq!(
        call_as(&ctx, &phone(), "agent.queue", params.clone()).await?,
        held
    );
    call_as(
        &ctx,
        &phone(),
        "agent.queue.promote",
        json!({"id":id,"prompt":held[1]["id"]}),
    )
    .await?;
    call_as(&ctx, &phone(), "agent.wait", params.clone()).await?;
    call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id":id, "text":"/help"}),
    )
    .await?;
    call_as(&ctx, &phone(), "agent.wait", params.clone()).await?;
    let rest = call_as(&ctx, &phone(), "agent.queue", params.clone()).await?;
    assert_eq!(queue_texts(&rest), ["third"]);
    assert_eq!(rest[0]["held"], true);
    call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id":id, "text":"/tmp/log.txt"}),
    )
    .await?;
    call_as(&ctx, &phone(), "agent.wait", params.clone()).await?;
    assert_eq!(
        call_as(&ctx, &phone(), "agent.queue", params).await?,
        json!([])
    );
    let sent: Vec<_> = read_log(home)
        .into_iter()
        .filter(|entry| entry["method"] == "session/prompt")
        .map(|entry| entry["params"]["prompt"][0]["text"].clone())
        .collect();
    assert_eq!(
        sent,
        ["hang", "first", "second", "/help", "/tmp/log.txt", "third"]
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn restart_recovers_queued_prompts_in_order() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let db_path = home.join("paseo.db");
    write_config(home)?;
    let ctx = boot(home, Db::open(&db_path)?).await?;
    let agent = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
    )
    .await?;
    let id = &agent["id"];
    until("initial prompt", || {
        read_log(home)
            .iter()
            .any(|entry| entry["method"] == "session/prompt")
    })
    .await?;

    let first = json!({"id": id, "text": "first queued prompt", "op": "first"});
    let accepted = call_as(&ctx, &phone(), "agent.prompt", first.clone()).await?;
    assert_eq!(accepted["queued"], true);
    let removed = call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id": id, "text": "removed queued prompt"}),
    )
    .await?;
    call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id": id, "text": "last queued prompt"}),
    )
    .await?;
    call_as(
        &ctx,
        &phone(),
        "agent.queue.remove",
        json!({"id": id, "prompt": removed["prompt"]}),
    )
    .await?;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    let ctx = boot(home, Db::open(&db_path)?).await?;
    assert_eq!(
        call_as(&ctx, &phone(), "agent.prompt", first).await?,
        accepted
    );
    let done = call_as(&ctx, &phone(), "agent.wait", json!({"id": id})).await?;
    assert_eq!(done["status"], "idle");
    let sent: Vec<_> = read_log(home)
        .into_iter()
        .filter(|entry| entry["method"] == "session/prompt")
        .map(|entry| entry["params"]["prompt"][0]["text"].clone())
        .collect();
    assert_eq!(
        sent,
        [
            json!("hang"),
            json!("first queued prompt"),
            json!("last queued prompt")
        ]
    );
    assert_eq!(
        call_as(&ctx, &phone(), "agent.queue", json!({"id": id})).await?,
        json!([])
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn restart_cancels_pending_permission_in_history() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let agent: Agent = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "needs permission"}),
        )
        .await?,
    )?;
    let blocked: Agent = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.wait", json!({"id": agent.id})).await?,
    )?;
    assert_eq!(blocked.status, AgentStatus::Blocked);
    assert!(
        attention(&ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, agent.id.clone()))
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let permissions = of_kind(&items, TimelineKind::Permission);
    assert_eq!(permissions.len(), 1);
    assert!(permissions[0].done);
    assert_eq!(permissions[0].data["answer"], "cancelled");
    assert_eq!(
        call_as(&ctx, &phone(), "agent.permissions", json!({"id": agent.id})).await?,
        json!([])
    );
    assert!(
        !attention(&ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, agent.id.clone()))
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn restart_closes_an_idle_agents_async_question() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let agent: Agent = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "late form"}),
        )
        .await?,
    )?;
    let idle: Agent = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.wait", json!({"id": agent.id})).await?,
    )?;
    assert_eq!(idle.status, AgentStatus::Idle);
    let mut raised = false;
    for _ in 0..200 {
        if attention(&ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, agent.id.clone()))
        {
            raised = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(raised, "no async question");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let permissions = of_kind(&items, TimelineKind::Permission);
    assert_eq!(permissions.len(), 1);
    assert!(permissions[0].done);
    assert_eq!(permissions[0].data["answer"], "cancelled");
    assert!(
        !attention(&ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, agent.id.clone()))
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn restart_reports_failed_resume_without_replacing_session() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    write_config(home)?;
    let db_path = home.join("paseo.db");
    let ctx = boot(home, Db::open(&db_path)?).await?;
    let agent: Agent = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
        )
        .await?,
    )?;
    until("first prompt", || {
        read_log(home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let before: Agent = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.get", json!({"id": agent.id})).await?,
    )?;
    assert!(before.session_id.is_some());
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    write_config_with(home, ", FAKE_ACP_FAIL_LOAD = \"1\"")?;
    let config = home.join("config.toml");
    let body = std::fs::read_to_string(&config)?;
    std::fs::write(
        &config,
        body.replacen("[agents]\n", "[agents]\nresume_on_startup = true\n", 1),
    )?;
    let (ctx, mut events) = boot_watching(home, Db::open(&db_path)?).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await?;
            if event.kind == "agent.error" && event.data["agent_id"] == json!(agent.id) {
                assert!(
                    event.data["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("saved session is unavailable"))
                );
                break Ok::<(), anyhow::Error>(());
            }
        }
    })
    .await??;
    let after: Agent = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.wait", json!({"id": agent.id})).await?,
    )?;
    assert_eq!(after.session_id, before.session_id);
    let log = read_log(home);
    for method in ["session/new", "session/prompt", "session/load"] {
        assert_eq!(
            log.iter().filter(|m| m["method"] == method).count(),
            1,
            "{method}"
        );
    }
    assert!(
        attention(&ctx)
            .await?
            .contains(&(AttentionKind::AgentError, agent.id.clone()))
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn restart_sends_the_resume_prompt_when_configured() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let cfg = dir.path().join("config.toml");
    let body = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        body.replacen(
            "[agents]\n",
            "[agents]\nresume_on_startup = true\nresume_prompt = \"Carry on.\"\n",
            1,
        ),
    )?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        ctx1.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
            None,
            None,
        )
        .await?,
    )?;
    let home = dir.path().to_path_buf();
    until("hang prompt", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    until("resume prompt", || {
        read_log(&home).iter().any(|m| {
            m["method"] == "session/prompt" && m["params"]["prompt"][0]["text"] == "Carry on."
        })
    })
    .await?;
    let done: Agent = serde_json::from_value(
        ctx2.call_local(phone(), "agent.wait", json!({"id": a.id}), None, None)
            .await?,
    )?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items: Vec<TimelineItem> = serde_json::from_value(
        ctx2.call_local(
            phone(),
            "agent.timeline.get",
            json!({"id": a.id}),
            None,
            None,
        )
        .await?,
    )?;
    let ends: Vec<_> = of_kind(&items, TimelineKind::TurnEnd)
        .iter()
        .map(|i| i.data["reason"].clone())
        .collect();
    assert_eq!(ends, vec![json!("interrupted"), json!("end_turn")]);
    assert!(
        !attention(&ctx2)
            .await?
            .iter()
            .any(|(k, t)| *k == AttentionKind::AgentError && *t == a.id)
    );
    let users = of_kind(&items, TimelineKind::UserMessage);
    assert_eq!(
        users.last().map(|u| u.data["sender"].clone()),
        Some(json!("daemon"))
    );
    assert_eq!(
        read_log(&home)
            .iter()
            .filter(|m| m["method"] == "session/load")
            .count(),
        1
    );
    ctx2.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn cancel_during_startup_resume_skips_the_resume_prompt() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    let resume = |extra: &str| -> anyhow::Result<()> {
        write_config_with(&home, extra)?;
        let cfg = home.join("config.toml");
        let body = std::fs::read_to_string(&cfg)?;
        let body = body.replacen("[agents]\n", "[agents]\nresume_on_startup = true\n", 1);
        Ok(std::fs::write(&cfg, body)?)
    };
    resume("")?;
    let db_path = home.join("paseo.db");
    let ctx1 = boot(&home, Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        ctx1.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
            None,
            None,
        )
        .await?,
    )?;
    until("hang prompt", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    resume(", FAKE_ACP_INIT_DELAY_MS = \"500\"")?;
    let ctx2 = boot(&home, Db::open(&db_path)?).await?;
    let call = |m: &'static str, p: Value| {
        let ctx = ctx2.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let mut status = AgentStatus::Idle;
    for _ in 0..100 {
        let got: Agent = serde_json::from_value(call("agent.get", json!({"id": a.id})).await?)?;
        status = got.status;
        if status == AgentStatus::Starting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status, AgentStatus::Starting);
    until("the second adapter", || {
        let starts = read_log(&home);
        starts
            .iter()
            .filter(|m| m["method"] == "initialize")
            .count()
            == 2
    })
    .await?;
    call("agent.cancel", json!({"id": a.id})).await?;
    until("session/load", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/load")
    })
    .await?;
    let done: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(done.status, AgentStatus::Idle);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let prompts = read_log(&home)
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .count();
    assert_eq!(prompts, 1, "only the original prompt");
    ctx2.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn restart_resumes_four_agents_at_a_time() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    let config = |fake_env: &str| -> anyhow::Result<()> {
        write_config_with(&home, fake_env)?;
        let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
        let path = home.join("config.toml");
        let body = std::fs::read_to_string(&path)?.replacen(
            "[agents]\n",
            "[agents]\nresume_on_startup = true\n",
            1,
        );
        let log2 = home.join("acp2.log");
        Ok(std::fs::write(
            &path,
            format!(
                "{body}\n[agents.providers.fake2]\ncommand = {bin:?}\nname = \"Fake 2\"\nenv = {{ FAKE_ACP_LOG = {log2:?} }}\n"
            ),
        )?)
    };
    let starts = |log: &str| {
        std::fs::read_to_string(home.join(log))
            .unwrap_or_default()
            .matches("\"initialize\"")
            .count()
    };
    config("")?;
    let db_path = home.join("paseo.db");
    let ctx = boot(&home, Db::open(&db_path)?).await?;
    let mut ids = vec![];
    for (provider, prompt) in [
        ("fake", "hang 1"),
        ("fake", "hang 2"),
        ("fake", "hang 3"),
        ("fake", "hang 4"),
        ("fake2", "hang prompted"),
        ("fake2", "hang stopped"),
        ("fake2", "hang command"),
        ("fake2", "hang queued"),
        ("fake2", "hang waiting"),
    ] {
        let a = call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": provider, "prompt": prompt}),
        )
        .await?;
        ids.push(a["id"].as_str().unwrap_or_default().to_string());
    }
    until("every first prompt", || {
        last_texts(&home, "acp.log").len() == 4 && last_texts(&home, "acp2.log").len() == 5
    })
    .await?;
    call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id": ids[7], "text": "Report from before"}),
    )
    .await?;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    config(", FAKE_ACP_INIT_DELAY_MS = \"60000\"")?;
    let ctx = boot(&home, Db::open(&db_path)?).await?;
    until("four starts", || starts("acp.log") == 8).await?;
    let status = async |id: &str| -> anyhow::Result<Value> {
        Ok(call_as(&ctx, &phone(), "agent.get", json!({"id": id})).await?["status"].clone())
    };
    for id in &ids[4..] {
        assert_eq!(status(id).await?, "starting");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(starts("acp2.log"), 5, "a fifth session started");
    let agents = ctx
        .services
        .get::<paseo_agents::Agents>()
        .ok_or_else(|| anyhow::anyhow!("no agent runtime"))?;
    assert_eq!(agents.busy(), 4, "an upgrade waits for a queued resume");

    let [prompted, stopped, command, queued, waiting] = &ids[4..] else {
        anyhow::bail!("five agents wait")
    };
    call_as(&ctx, &phone(), "agent.cancel", json!({"id": stopped})).await?;
    let done = call_as(
        &ctx,
        &phone(),
        "agent.wait",
        json!({"id": stopped, "timeout_ms": 5000}),
    )
    .await?;
    assert_eq!(done["status"], "idle");
    assert_eq!(starts("acp2.log"), 5, "Stop started a session");

    for (id, text) in [(prompted, "Do something else"), (command, "/status")] {
        call_as(
            &ctx,
            &phone(),
            "agent.prompt",
            json!({"id": id, "text": text}),
        )
        .await?;
        let done = call_as(
            &ctx,
            &phone(),
            "agent.wait",
            json!({"id": id, "timeout_ms": 5000}),
        )
        .await?;
        assert_eq!(done["status"], "idle", "{text} waited for a slot");
    }
    let rows = call_as(&ctx, &phone(), "agent.queue", json!({"id": queued})).await?;
    call_as(
        &ctx,
        &phone(),
        "agent.queue.promote",
        json!({"id": queued, "prompt": rows[0]["id"]}),
    )
    .await?;
    let done = call_as(
        &ctx,
        &phone(),
        "agent.wait",
        json!({"id": queued, "timeout_ms": 5000}),
    )
    .await?;
    assert_eq!(done["status"], "idle", "Send now waited for a slot");
    assert_eq!(
        last_texts(&home, "acp2.log")[5..],
        [
            "Do something else",
            "/status",
            "Resume working.",
            "Report from before"
        ]
    );
    assert_eq!(status(waiting).await?, "starting");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    config("")?;
    let ctx = boot(&home, Db::open(&db_path)?).await?;
    for id in &ids {
        let done = call_as(
            &ctx,
            &phone(),
            "agent.wait",
            json!({"id": id, "timeout_ms": 10_000}),
        )
        .await?;
        assert_eq!(done["status"], "idle");
    }
    assert_eq!(last_texts(&home, "acp.log")[4..], ["Resume working."; 4]);
    assert_eq!(last_texts(&home, "acp2.log")[9..], ["Resume working."]);
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

#[tokio::test]
async fn a_switch_queued_while_an_agent_resumes_waits_for_the_resumed_work() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    let config = |fake_env: &str| -> anyhow::Result<()> {
        write_config_with(&home, fake_env)?;
        let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
        let path = home.join("config.toml");
        let body = std::fs::read_to_string(&path)?.replacen(
            "[agents]\n",
            "[agents]\nresume_on_startup = true\n",
            1,
        );
        let log2 = home.join("acp2.log");
        Ok(std::fs::write(
            &path,
            format!(
                "{body}\n[agents.providers.fake2]\ncommand = {bin:?}\nname = \"Fake 2\"\nenv = {{ FAKE_ACP_LOG = {log2:?} }}\n"
            ),
        )?)
    };
    config("")?;
    let db_path = home.join("paseo.db");
    let ctx = boot(&home, Db::open(&db_path)?).await?;
    let a = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake", "prompt": "hang on"}),
    )
    .await?;
    let id = a["id"].clone();
    until("the first prompt", || {
        last_texts(&home, "acp.log").len() == 1
    })
    .await?;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);

    config(", FAKE_ACP_INIT_DELAY_MS = \"2000\"")?;
    let ctx = boot(&home, Db::open(&db_path)?).await?;
    let agent = call_as(&ctx, &phone(), "agent.get", json!({"id": id})).await?;
    assert_eq!(agent["status"], "starting");
    let r = call_as(
        &ctx,
        &phone(),
        "agent.provider.switch_many",
        json!({"from": "fake", "to": "fake2", "apply": true, "ids": [id],
               "map": {"rules": [{"model": "m1", "to_model": "m2"}], "modes": {"default": "default"}}}),
    )
    .await?;
    assert!(r.to_string().contains("\"waiting\""), "{r}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let agent = call_as(&ctx, &phone(), "agent.get", json!({"id": id})).await?;
        if agent["provider"] == "fake2" {
            break;
        }
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "no switch: {agent}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last_texts(&home, "acp.log"), ["hang on", "Resume working."]);
    assert_eq!(last_texts(&home, "acp2.log"), Vec::<String>::new());
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}
