//! Real adapters. Ignored unless asked for.

use super::*;

struct Real {
    provider: &'static str,
    /// Cheap model to run with.
    model: &'static str,
    /// A mode that asks before editing files.
    ask_mode: &'static str,
    /// Another mode, for `set_mode`.
    other_mode: &'static str,
    /// Another model, for `set_model`.
    other_model: &'static str,
}

async fn real_call(ctx: &Ctx, method: &str, params: Value) -> anyhow::Result<Value> {
    Ok(ctx.call_local(phone(), method, params, None, None).await?)
}

async fn real_items(ctx: &Ctx, id: &str) -> anyhow::Result<Vec<TimelineItem>> {
    Ok(serde_json::from_value(
        real_call(ctx, "agent.timeline.get", json!({"id": id, "limit": 1000})).await?,
    )?)
}

async fn real_wait(ctx: &Ctx, id: &str) -> anyhow::Result<Agent> {
    let a: Agent = serde_json::from_value(
        real_call(ctx, "agent.wait", json!({"id": id, "timeout_ms": 240_000})).await?,
    )?;
    let items = real_items(ctx, id).await?;
    assert_eq!(a.status, AgentStatus::Idle, "{items:#?}");
    Ok(a)
}

/// The assistant text of the last turn, lowercased.
async fn last_reply(ctx: &Ctx, id: &str) -> anyhow::Result<String> {
    let items = real_items(ctx, id).await?;
    let start = items
        .iter()
        .rposition(|i| i.kind == TimelineKind::UserMessage)
        .unwrap_or(0);
    Ok(items[start..]
        .iter()
        .filter(|i| i.kind == TimelineKind::AssistantMessage)
        .filter_map(|i| i.data["text"].as_str())
        .collect::<String>()
        .to_lowercase())
}

async fn real_turns(r: Real) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("repo"))?;
    std::fs::write(dir.path().join("config.toml"), "")?;
    let db_path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;

    // 1. Plain turn, created with a model and mode.
    let a: Agent = serde_json::from_value(
        real_call(
            &ctx,
            "agent.create",
            json!({"workspace_id": WS, "provider": r.provider, "model": r.model, "mode": r.ask_mode,
                   "prompt": "Reply with the single word: pong"}),
        )
        .await?,
    )?;
    let done = real_wait(&ctx, &a.id).await?;
    eprintln!("[{}] after turn 1: {done:?}", r.provider);
    assert!(last_reply(&ctx, &a.id).await?.contains("pong"));
    assert_eq!(done.model.as_deref(), Some(r.model));
    assert_eq!(done.mode.as_deref(), Some(r.ask_mode));
    for cap in ["set_mode", "set_model"] {
        assert!(done.capabilities.contains(&cap.to_string()), "{cap}");
    }
    let providers = real_call(&ctx, "provider.list", Value::Null).await?;
    let p = providers
        .as_array()
        .and_then(|l| l.iter().find(|p| p["id"] == r.provider))
        .cloned()
        .unwrap_or_default();
    eprintln!("[{}] provider.list: {p}", r.provider);
    assert_eq!(p["available"], true);
    for (list, want) in [
        ("models", r.model),
        ("models", r.other_model),
        ("modes", r.ask_mode),
        ("modes", r.other_mode),
    ] {
        assert!(
            p[list]
                .as_array()
                .is_some_and(|l| l.iter().any(|c| c["id"] == want)),
            "{list} lacks {want}"
        );
    }

    // 2. A file edit that asks first.
    real_call(
        &ctx,
        "agent.prompt",
        json!({"id": a.id, "text": "Create a file named hello.txt in the current directory containing the word hi. Use your file editing tool, no shell. Do not explain."}),
    )
    .await?;
    let mut perm = None;
    for _ in 0..1200 {
        let items = real_items(&ctx, &a.id).await?;
        perm = items
            .into_iter()
            .find(|i| i.kind == TimelineKind::Permission && !i.done);
        let ag: Agent =
            serde_json::from_value(real_call(&ctx, "agent.get", json!({"id": a.id})).await?)?;
        if perm.is_some() || !matches!(ag.status, AgentStatus::Running | AgentStatus::Starting) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(perm) = perm else {
        anyhow::bail!("no permission asked: {:#?}", real_items(&ctx, &a.id).await?);
    };
    eprintln!("[{}] permission: {}", r.provider, perm.data);
    let ag: Agent =
        serde_json::from_value(real_call(&ctx, "agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(ag.status, AgentStatus::Blocked);
    let allow = perm.data["options"]
        .as_array()
        .and_then(|o| o.iter().find(|o| o["kind"] == "allow_once"))
        .and_then(|o| o["id"].as_str())
        .ok_or_else(|| anyhow::anyhow!("no allow_once option"))?
        .to_string();
    real_call(
        &ctx,
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": allow}),
    )
    .await?;
    real_wait(&ctx, &a.id).await?;
    let file = dir.path().join("repo/hello.txt");
    assert!(
        std::fs::read_to_string(&file).is_ok_and(|t| t.contains("hi")),
        "{:#?}",
        real_items(&ctx, &a.id).await?
    );

    // 3. set_mode / set_model on the live session.
    let set: Agent = serde_json::from_value(
        real_call(
            &ctx,
            "agent.set_mode",
            json!({"id": a.id, "mode": r.other_mode}),
        )
        .await?,
    )?;
    assert_eq!(set.mode.as_deref(), Some(r.other_mode));
    for m in [r.other_model, r.model] {
        let set: Agent = serde_json::from_value(
            real_call(&ctx, "agent.set_model", json!({"id": a.id, "model": m})).await?,
        )?;
        assert_eq!(set.model.as_deref(), Some(m));
    }
    real_call(
        &ctx,
        "agent.set_mode",
        json!({"id": a.id, "mode": r.ask_mode}),
    )
    .await?;

    // 4. Cancel mid-turn.
    real_call(
        &ctx,
        "agent.prompt",
        json!({"id": a.id, "text": "Write the numbers from 1 to 300, one per line, nothing else."}),
    )
    .await?;
    for _ in 0..600 {
        if real_items(&ctx, &a.id)
            .await?
            .last()
            .is_some_and(|i| i.kind == TimelineKind::AssistantMessage)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    real_call(&ctx, "agent.cancel", json!({"id": a.id})).await?;
    let t0 = std::time::Instant::now();
    real_wait(&ctx, &a.id).await?;
    let items = real_items(&ctx, &a.id).await?;
    let end = items
        .iter()
        .rev()
        .find(|i| i.kind == TimelineKind::TurnEnd)
        .map(|i| i.data["reason"].clone());
    eprintln!(
        "[{}] cancel took {:?}, turn end {end:?}",
        r.provider,
        t0.elapsed()
    );
    assert_eq!(end, Some(json!("cancelled")));
    assert!(
        !items.iter().any(|i| i.kind == TimelineKind::Error),
        "{items:#?}"
    );

    // 5. Image.
    real_call(
        &ctx,
        "agent.prompt",
        json!({"id": a.id, "text": "What color is this image? Answer with one word.",
               "images": [{"mime": "image/png", "base64": RED_PNG}]}),
    )
    .await?;
    real_wait(&ctx, &a.id).await?;
    let reply = last_reply(&ctx, &a.id).await?;
    assert!(reply.contains("red"), "{reply}");
    let items = real_items(&ctx, &a.id).await?;
    assert!(
        !items.iter().any(|i| i.kind == TimelineKind::System),
        "{items:#?}"
    );

    // 6. Daemon restart; the next prompt resumes the session.
    let before = items.len();
    let session = done.session_id.clone();
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    drop(ctx);
    let ctx = boot(dir.path(), Db::open(&db_path)?).await?;
    real_call(
        &ctx,
        "agent.prompt",
        json!({"id": a.id, "text": "What single word did you reply with in your first answer in this conversation? One word."}),
    )
    .await?;
    let back = real_wait(&ctx, &a.id).await?;
    assert_eq!(back.session_id, session);
    let reply = last_reply(&ctx, &a.id).await?;
    assert!(reply.contains("pong"), "{reply}");
    let items = real_items(&ctx, &a.id).await?;
    // History replayed by `session/load` is not duplicated, and nothing complained.
    assert_eq!(
        items[before..]
            .iter()
            .filter(|i| i.kind == TimelineKind::UserMessage)
            .count(),
        1,
        "{:#?}",
        &items[before..]
    );
    assert!(
        !items[before..]
            .iter()
            .any(|i| matches!(i.kind, TimelineKind::System | TimelineKind::Error)),
        "{:#?}",
        &items[before..]
    );
    eprintln!("[{}] final: {back:?}", r.provider);
    for i in &items {
        let d = i.data.to_string();
        let d: String = d.chars().take(300).collect();
        eprintln!("[{}] {:?} done={} {d}", r.provider, i.kind, i.done);
    }
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// Needs `claude-agent-acp` on `PATH` and a logged-in Claude Code.
#[tokio::test]
#[ignore = "talks to the real Claude Code adapter"]
async fn real_claude_turn() -> anyhow::Result<()> {
    real_turns(Real {
        provider: "claude",
        model: "haiku",
        ask_mode: "default",
        other_mode: "acceptEdits",
        other_model: "sonnet",
    })
    .await
}

/// Needs a logged-in Codex CLI on `PATH`.
#[tokio::test]
#[ignore = "talks to the real Codex adapter"]
async fn real_codex_turn() -> anyhow::Result<()> {
    real_turns(Real {
        provider: "codex",
        model: "gpt-6.2-sol[low]",
        ask_mode: "read-only",
        other_mode: "workspace-write",
        other_model: "gpt-6.2-sol[medium]",
    })
    .await
}
