//! Idempotent creates and prompts, images and provider switches.

use super::*;

#[tokio::test]
async fn create_with_op_is_idempotent() -> anyhow::Result<()> {
    let e = env().await?;
    let params = json!({"workspace_id": WS, "provider": "fake", "prompt": "hi", "op": "op-1"});
    let (first, concurrent) = tokio::try_join!(
        e.call("agent.create", params.clone()),
        e.call("agent.create", params.clone()),
    )?;
    let first: Agent = serde_json::from_value(first)?;
    assert_eq!(concurrent["id"], first.id);
    e.wait(&first.id).await?;
    let retry: Agent = serde_json::from_value(e.call("agent.create", params).await?)?;
    assert_eq!(first.id, retry.id);
    e.wait(&first.id).await?;
    let list = e.call("agent.list", json!({"workspace_id": WS})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    let log = e.log();
    let count = |m: &str| log.iter().filter(|l| l["method"] == m).count();
    assert_eq!(count("session/new"), 1, "one agent started");
    assert_eq!(count("session/prompt"), 1, "the retry sends no prompt");
    let other: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "op": "op-2"}),
        )
        .await?,
    )?;
    assert_ne!(other.id, first.id);
    Ok(())
}

#[tokio::test]
async fn create_sends_images_with_the_first_prompt() -> anyhow::Result<()> {
    let e = env().await?;
    let image = json!([{"mime": "image/png", "base64": RED_PNG}]);
    let image_blocks = |log: &[Value], nth: usize| -> Vec<Value> {
        log.iter()
            .filter(|m| m["method"] == "session/prompt")
            .nth(nth)
            .and_then(|m| m["params"]["prompt"].as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b["type"] == "image")
            .collect()
    };

    // A new chat's first message with a photo attached.
    let with_text: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "what is this?", "images": image}),
        )
        .await?,
    )?;
    e.wait(&with_text.id).await?;
    let blocks = image_blocks(&e.log(), 0);
    assert_eq!(blocks.len(), 1, "{:#?}", e.log());
    assert_eq!(blocks[0]["mimeType"], "image/png");
    assert_eq!(blocks[0]["data"], RED_PNG);
    let items = e.items(&with_text.id).await?;
    let user = items
        .iter()
        .find(|i| i.kind == TimelineKind::UserMessage)
        .ok_or_else(|| anyhow::anyhow!("no user message"))?;
    assert_eq!(user.data["text"], "what is this?");
    // Session create records inline images on the first user message, as TS
    // does: saved as uploaded files, the item names each file.
    assert_recorded_image(&e, &user.data);

    // A photo with no text still makes the first prompt.
    let image_only: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "images": image}),
        )
        .await?,
    )?;
    e.wait(&image_only.id).await?;
    assert_eq!(image_blocks(&e.log(), 1).len(), 1, "{:#?}", e.log());
    let items = e.items(&image_only.id).await?;
    assert_recorded_image(&e, &of_kind(&items, TimelineKind::UserMessage)[0].data);
    Ok(())
}

#[tokio::test]
async fn idle_prompt_saves_inline_images_once_across_retries() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let params = json!({"id":a.id,"text":"photo","op":"photo-1","images":[{"mime":"image/png","base64":RED_PNG}]});
    let receipt = e.call("agent.prompt", params.clone()).await?;
    e.wait(&a.id).await?;
    assert_eq!(e.call("agent.prompt", params).await?, receipt);
    let items = e.items(&a.id).await?;
    let users = of_kind(&items, TimelineKind::UserMessage);
    assert_eq!(users.len(), 1);
    assert_recorded_image(&e, &users[0].data);
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("uploads"))?.count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn prompt_with_op_is_idempotent() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let call = |ctx: &Ctx, m: &'static str, p: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let a: Agent = serde_json::from_value(
        call(
            &ctx1,
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake"}),
        )
        .await?,
    )?;
    let prompt = json!({"id": a.id, "text": "hi", "op": "p-1"});
    let (first, concurrent) = tokio::try_join!(
        call(&ctx1, "agent.prompt", prompt.clone()),
        call(&ctx1, "agent.prompt", prompt.clone()),
    )?;
    assert_eq!(first, concurrent);
    call(&ctx1, "agent.wait", json!({"id": a.id})).await?;
    let retry = call(&ctx1, "agent.prompt", prompt.clone()).await?;
    assert_eq!(first, retry);
    call(&ctx1, "agent.wait", json!({"id": a.id})).await?;
    // The op outlives a daemon restart.
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);
    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let after = call(&ctx2, "agent.prompt", prompt).await?;
    assert_eq!(first, after);
    let prompts = || {
        read_log(dir.path())
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
    };
    assert_eq!(prompts(), 1, "retries send nothing");
    let items: Vec<TimelineItem> =
        serde_json::from_value(call(&ctx2, "agent.timeline.get", json!({"id": a.id})).await?)?;
    assert_eq!(of_kind(&items, TimelineKind::UserMessage).len(), 1);
    // A different op is another prompt.
    call(
        &ctx2,
        "agent.prompt",
        json!({"id": a.id, "text": "hi", "op": "p-2"}),
    )
    .await?;
    call(&ctx2, "agent.wait", json!({"id": a.id})).await?;
    assert_eq!(prompts(), 2);
    Ok(())
}

#[tokio::test]
async fn prompt_op_reused_for_another_prompt_is_refused() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let prompts = || {
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
    };
    let first = e
        .call(
            "agent.prompt",
            json!({"id": a.id, "text": "hang", "op": "p-1"}),
        )
        .await?;
    assert_eq!(first["queued"], false);
    // Sent right away, then queued behind that turn: both receipts check
    // the input.
    let queued = e
        .call(
            "agent.prompt",
            json!({"id": a.id, "text": "later", "op": "p-2"}),
        )
        .await?;
    assert_eq!(queued["queued"], true);
    for (op, text) in [("p-1", "something else"), ("p-2", "hang")] {
        let reused = e
            .call("agent.prompt", json!({"id": a.id, "text": text, "op": op}))
            .await;
        assert_eq!(
            reused.err().map(|e| e.code),
            Some("conflict".into()),
            "{op} with other text"
        );
    }
    let image = json!([{"mime": "image/png", "base64": RED_PNG}]);
    let reused = e
        .call(
            "agent.prompt",
            json!({"id": a.id, "text": "hang", "images": image, "op": "p-1"}),
        )
        .await;
    assert_eq!(reused.err().map(|e| e.code), Some("conflict".into()));
    // The same input is still a retry.
    let retry = e
        .call(
            "agent.prompt",
            json!({"id": a.id, "text": "hang", "op": "p-1"}),
        )
        .await?;
    assert_eq!(retry, first);
    let retry = e
        .call(
            "agent.prompt",
            json!({"id": a.id, "text": "later", "op": "p-2"}),
        )
        .await?;
    assert_eq!(retry, queued);
    let queue = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue.as_array().map(Vec::len), Some(1), "{queue}");
    until("hang prompt", || prompts() == 1).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(prompts(), 1, "refused reuses send nothing");
    // Stop pauses the queue, so nothing else is sent.
    e.call("agent.cancel", json!({"id": a.id})).await?;
    e.wait(&a.id).await?;
    assert_eq!(prompts(), 1);
    Ok(())
}

#[tokio::test]
async fn prompt_op_receipt_without_fingerprint_still_answers_retries() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        ctx.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake"}),
            None,
            None,
        )
        .await?,
    )?;
    // A receipt an earlier build saved: the bare result.
    let old = json!({"prompt": "prm_old", "queued": false, "position": 0});
    rusqlite::Connection::open(&db_path)?.execute(
        "INSERT INTO prompt_ops (agent_id, op, result, created_at) VALUES (?1, 'p-old', ?2, ?3)",
        rusqlite::params![a.id, old.to_string(), paseo_core::ids::now_ms()],
    )?;
    let retry = ctx
        .call_local(
            phone(),
            "agent.prompt",
            json!({"id": a.id, "text": "anything", "op": "p-old"}),
            None,
            None,
        )
        .await?;
    assert_eq!(retry, old);
    assert!(
        read_log(dir.path())
            .iter()
            .all(|m| m["method"] != "session/prompt")
    );
    Ok(())
}

/// The daemon stops after admitting an op-keyed prompt and before the
/// provider has it. The prompt and its receipt were saved first, so the next
/// daemon sends it once, and a retry gets the receipt and sends nothing.
/// (`holder_process` covers SIGKILL at both points.)
#[tokio::test]
async fn prompt_op_admitted_before_a_crash_is_sent_once() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"2000\"")?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let call = |ctx: &Ctx, m: &'static str, p: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let a: Agent = serde_json::from_value(
        call(
            &ctx1,
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake"}),
        )
        .await?,
    )?;
    let prompt = json!({"id": a.id, "text": "hi", "op": "p-crash"});
    let first = call(&ctx1, "agent.prompt", prompt.clone()).await?;
    assert_eq!(first["queued"], false);
    let home = dir.path().to_path_buf();
    until("adapter starting", || {
        read_log(&home).iter().any(|m| m["method"] == "initialize")
    })
    .await?;
    let prompts = || {
        read_log(dir.path())
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
    };
    assert_eq!(prompts(), 0, "still initializing");
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    write_config(dir.path())?;
    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let back: Agent =
        serde_json::from_value(call(&ctx2, "agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(back.status, AgentStatus::Idle);
    assert_eq!(prompts(), 1, "sent after the restart");
    let items: Vec<TimelineItem> =
        serde_json::from_value(call(&ctx2, "agent.timeline.get", json!({"id": a.id})).await?)?;
    assert_eq!(
        of_kind(&items, TimelineKind::UserMessage).len(),
        1,
        "{items:#?}"
    );
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(ends.len(), 1, "{items:#?}");
    assert_eq!(ends[0].data["reason"], "end_turn");
    assert!(
        !attention(&ctx2)
            .await?
            .contains(&(AttentionKind::AgentError, a.id.clone()))
    );
    let sent = prompts();
    let retry = call(&ctx2, "agent.prompt", prompt).await?;
    assert_eq!(retry, first);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(prompts(), sent, "the retry sends nothing");
    let other = call(
        &ctx2,
        "agent.prompt",
        json!({"id": a.id, "text": "other", "op": "p-crash"}),
    )
    .await;
    assert_eq!(other.err().map(|e| e.code), Some("conflict".into()));
    Ok(())
}

/// [`write_config`] plus a second fake provider, `fake2`, logging to
/// `acp2.log`, with `extra_env` in its env.
fn write_config_with_fake2(home: &Path, extra_env: &str) -> anyhow::Result<()> {
    write_config(home)?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut config = std::fs::read_to_string(home.join("config.toml"))?;
    config.push_str(&format!(
        "\n[agents.providers.fake2]\ncommand = {bin:?}\nname = \"Fake 2\"\nenv = {{ FAKE_ACP_LOG = {:?}{extra_env} }}\n",
        home.join("acp2.log").to_string_lossy()
    ));
    std::fs::write(home.join("config.toml"), config)?;
    Ok(())
}

fn user_messages(items: &[TimelineItem]) -> Vec<(String, Value)> {
    of_kind(items, TimelineKind::UserMessage)
        .into_iter()
        .map(|i| {
            (
                i.data["text"].as_str().unwrap_or_default().to_owned(),
                i.data["prompt"].clone(),
            )
        })
        .collect()
}

/// `agent.provider.switch` with a prompt on an idle agent admits the prompt
/// before the switch. The daemon stops after the switch and before the new
/// provider has the prompt: the next daemon sends it once, to the new
/// provider, without switching again or repeating its message.
#[tokio::test]
async fn immediate_switch_prompt_survives_a_stop_before_dispatch() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    write_config_with_fake2(&home, ", FAKE_ACP_INIT_DELAY_MS = \"2000\"")?;
    let db_path = home.join("paseo.db");
    let ctx1 = boot(&home, Db::open(&db_path)?).await?;
    let call = |ctx: &Ctx, m: &'static str, p: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let a: Agent = serde_json::from_value(
        call(
            &ctx1,
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "first ask"}),
        )
        .await?,
    )?;
    call(&ctx1, "agent.wait", json!({"id": a.id})).await?;
    let switched = call(
        &ctx1,
        "agent.provider.switch",
        json!({"id": a.id, "provider": "fake2", "prompt": "after switch"}),
    )
    .await?;
    assert_eq!(switched["prompt"]["queued"], false, "{switched}");
    let id = switched["prompt"]["prompt"].clone();
    let log2 = home.join("acp2.log");
    until("fake2 starting", || {
        std::fs::read_to_string(&log2).is_ok_and(|l| l.contains("\"initialize\""))
    })
    .await?;
    assert!(
        last_texts(&home, "acp2.log").is_empty(),
        "still initializing"
    );
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    write_config_with_fake2(&home, "")?;
    let ctx2 = boot(&home, Db::open(&db_path)?).await?;
    let back: Agent =
        serde_json::from_value(call(&ctx2, "agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(back.provider, "fake2");
    assert_eq!(back.status, AgentStatus::Idle);
    assert_eq!(last_texts(&home, "acp2.log"), ["after switch"]);
    assert_eq!(last_texts(&home, "acp.log"), ["first ask"]);
    let items: Vec<TimelineItem> =
        serde_json::from_value(call(&ctx2, "agent.timeline.get", json!({"id": a.id})).await?)?;
    let shown = user_messages(&items);
    assert_eq!(shown.len(), 2, "{items:#?}");
    assert_eq!(shown[1], ("after switch".into(), id), "{items:#?}");
    let markers = of_kind(&items, TimelineKind::System)
        .into_iter()
        .filter(|i| i.data.get("provider_switch").is_some())
        .count();
    assert_eq!(markers, 1, "switched once: {items:#?}");
    let ends: Vec<&Value> = of_kind(&items, TimelineKind::TurnEnd)
        .into_iter()
        .map(|i| &i.data["reason"])
        .collect();
    assert_eq!(ends, [&json!("end_turn"), &json!("end_turn")]);
    Ok(())
}

/// A switch waiting for a turn to end is saved: the next daemon runs it.
#[tokio::test]
async fn a_waiting_switch_survives_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    write_config_with_fake2(&home, "")?;
    let db_path = home.join("paseo.db");
    let ctx1 = boot(&home, Db::open(&db_path)?).await?;
    let a = call_as(
        &ctx1,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake", "prompt": "hang"}),
    )
    .await?;
    until("the first prompt", || {
        !last_texts(&home, "acp.log").is_empty()
    })
    .await?;
    let r = call_as(
        &ctx1,
        &phone(),
        "agent.provider.switch_many",
        json!({"from": "fake", "to": "fake2", "apply": true, "ids": [a["id"]],
               "map": {"rules": [{"model": "m1", "to_model": "m2"}, {"to_model": "m2"}],
                       "modes": {"default": "default"}}}),
    )
    .await?;
    assert_eq!(r["agents"][0]["state"], "waiting", "{r}");
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    let ctx2 = boot(&home, Db::open(&db_path)?).await?;
    for _ in 0..200 {
        let now = call_as(&ctx2, &phone(), "agent.get", json!({"id": a["id"]})).await?;
        if now["provider"] == "fake2" && now["status"] == "idle" {
            assert_eq!(now["model"], "m2");
            let queue = call_as(&ctx2, &phone(), "agent.queue", json!({"id": a["id"]})).await?;
            assert_eq!(queue, json!([]));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("the waiting switch did not run after the restart")
}

/// A queued switch that fails goes back to the front of the queue under the
/// same id, with no user message. Once the switch works, the prompt is sent
/// once and its message shown once.
#[tokio::test]
async fn failed_queued_switch_requeues_under_the_same_id() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let flag = dir.path().join("fail-set-mode");
    write_config_with(
        dir.path(),
        &format!(", FAKE_ACP_FAIL_SET_MODE = {:?}", flag.to_string_lossy()),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "slow first"}))
        .await?;
    std::fs::write(&flag, "")?;
    let queued = e
        .call(
            "agent.provider.switch",
            json!({"id": a.id, "provider": "fake", "mode": "plan", "prompt": "after mode"}),
        )
        .await?;
    assert_eq!(queued["prompt"]["queued"], true, "{queued}");
    let id = queued["prompt"]["prompt"].clone();
    let home = e.dir.path().to_path_buf();
    until("the switch to fail", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/set_mode")
    })
    .await?;
    e.wait(&a.id).await?;
    let queue = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue.as_array().map(Vec::len), Some(1), "{queue}");
    assert_eq!(queue[0]["id"], id, "{queue}");
    assert_eq!(queue[0]["switch_to"], "fake", "{queue}");
    let items = e.items(&a.id).await?;
    let errors = of_kind(&items, TimelineKind::Error);
    assert!(
        errors.iter().any(|i| i.data["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("Could not switch to fake"))),
        "{items:#?}"
    );
    let texts: Vec<String> = user_messages(&items).into_iter().map(|(t, _)| t).collect();
    assert_eq!(
        texts,
        ["hello", "slow first"],
        "no message for the failed switch"
    );

    // The next turn's end tries the switch again; now it works.
    std::fs::remove_file(&flag)?;
    e.call("agent.prompt", json!({"id": a.id, "text": "next"}))
        .await?;
    until("the switched prompt", || {
        last_texts(&home, "acp.log").len() == 4
    })
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.mode.as_deref(), Some("plan"));
    assert_eq!(
        last_texts(&home, "acp.log"),
        ["hello", "slow first", "next", "after mode"]
    );
    let shown = user_messages(&e.items(&a.id).await?);
    let texts: Vec<&str> = shown.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(texts, ["hello", "slow first", "next", "after mode"]);
    assert_eq!(shown[3].1, id, "the same prompt id");
    assert!(
        e.call("agent.queue", json!({"id": a.id}))
            .await?
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    Ok(())
}
