//! Antigravity sessions, modes and relayed subagent calls.

use super::*;

#[tokio::test]
async fn antigravity_provider_opens_an_acp_session() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    std::fs::create_dir(home.join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.antigravity]\ncommand = {bin:?}\nargs = [\"acp\"]\n"
        ),
    )?;
    let ctx = boot_defaults(home, Db::open_in_memory()?).await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { call_as(&ctx, &phone(), method, params).await }
    };
    let provider = |list: Value| -> anyhow::Result<Value> {
        list.as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["id"] == "antigravity")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Antigravity missing from provider.list"))
    };
    let entry = provider(call("provider.list", json!({ "probe": false })).await?)?;
    assert_eq!(entry["name"], "Antigravity");
    assert_eq!(entry["available"], true);
    // A plugin's provider starts off.
    assert_eq!(entry["enabled"], false);
    call(
        "provider.settings.set_enabled",
        json!({"providers": {"antigravity": true}}),
    )
    .await?;

    let agent = call(
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "hello"}),
    )
    .await?;
    let done = call("agent.wait", json!({"id": agent["id"]})).await?;
    assert_eq!(done["status"], "idle");
    assert!(done["session_id"].is_string());
    let entry = provider(call("provider.list", json!({ "probe": false })).await?)?;
    assert_eq!(entry["models"][0]["id"], "m1");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// A phone can read a provider's installation; a provider with no CLI to read reports none.
#[tokio::test]
async fn provider_installation_inspect_is_a_client_method() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let answer = call_as(
        &ctx,
        &phone(),
        "provider.installation.inspect.request",
        json!({ "provider": "no-such-provider" }),
    )
    .await?;
    assert_eq!(answer, json!({ "inspection": null, "can_update": false }));
    Ok(())
}

/// A built-in provider reports the adapter and CLI pair it was verified against.
#[tokio::test]
async fn provider_installation_inspect_reports_the_verified_pair() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    for (provider, adapter) in [
        ("claude", "claude stream-json"),
        ("codex", "codex app-server"),
    ] {
        let answer = call_as(
            &ctx,
            &phone(),
            "provider.installation.inspect.request",
            json!({ "provider": provider }),
        )
        .await?;
        let verified = &answer["verified"];
        assert!(
            verified["adapter"]
                .as_str()
                .is_some_and(|a| a.contains(adapter)),
            "{answer}"
        );
        assert!(
            verified["cli"].as_str().is_some_and(|c| !c.is_empty()),
            "{answer}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn antigravity_older_than_1_5_1_is_unavailable() -> anyhow::Result<()> {
    let dir = antigravity_home("FAKE_ACP_VERSION = \"1.5.0\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let list = call_as(&ctx, &phone(), "provider.list", json!({ "probe": false })).await?;
    let entry = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["id"] == "antigravity")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Antigravity missing from provider.list"))?;
    assert_eq!(entry["available"], false);
    let diagnostic = entry["diagnostic"].as_str().unwrap_or_default();
    assert!(
        diagnostic.contains("1.5.0 is older than 1.5.1"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("SSH session:"), "{diagnostic}");

    let created = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "hello"}),
    )
    .await;
    let failed = match created {
        Err(e) => e.to_string().contains("older than 1.5.1"),
        Ok(agent) => {
            let done = call_as(&ctx, &phone(), "agent.wait", json!({"id": agent["id"]})).await?;
            done["status"] == "error" || done.to_string().contains("older than 1.5.1")
        }
    };
    assert!(failed, "an agy older than 1.5.1 must not start");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// agy over ACP v1 ends a prompt while a background `run_command` still runs; the turn stays
/// open until the call completes and agy replies.
#[tokio::test]
async fn antigravity_background_tool_keeps_the_turn_open() -> anyhow::Result<()> {
    let dir = antigravity_home("")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let run = |prompt: &'static str| {
        let ctx = ctx.clone();
        async move {
            let agent = call_as(
                &ctx,
                &phone(),
                "agent.create",
                json!({"workspace_id": WS, "provider": "antigravity", "prompt": prompt}),
            )
            .await?;
            let done = call_as(
                &ctx,
                &phone(),
                "agent.wait",
                json!({"id": agent["id"], "timeout_ms": 10_000}),
            )
            .await?;
            assert_eq!(done["status"], "idle");
            let items: Vec<TimelineItem> = serde_json::from_value(
                call_as(
                    &ctx,
                    &phone(),
                    "agent.timeline.get",
                    json!({"id": agent["id"]}),
                )
                .await?,
            )?;
            anyhow::Ok(items)
        }
    };

    let items = run("background build").await?;
    let tool = items
        .iter()
        .find(|i| i.kind == TimelineKind::ToolCall)
        .ok_or_else(|| anyhow::anyhow!("no tool call"))?;
    assert_eq!(tool.data["detail"]["type"], "shell");
    assert_eq!(tool.data["detail"]["command"], "sleep 1");
    assert_eq!(tool.data["detail"]["output"], "built");
    assert!(
        items
            .iter()
            .any(|i| i.kind == TimelineKind::AssistantMessage
                && i.data["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Build finished.")),
        "the turn ended before agy's reply: {items:?}"
    );

    // A daemon (`IsDaemon`) runs on after the turn.
    let started = std::time::Instant::now();
    let items = run("background daemon").await?;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!items.iter().any(|i| {
        i.data["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Build finished.")
    }));
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// agy ends a failed turn with `end_turn` and the error in its reply: the turn fails with it.
#[tokio::test]
async fn antigravity_error_reply_fails_the_turn() -> anyhow::Result<()> {
    let dir = antigravity_home("")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let agent = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "out of quota"}),
    )
    .await?;
    let done = call_as(
        &ctx,
        &phone(),
        "agent.wait",
        json!({"id": agent["id"], "timeout_ms": 10_000}),
    )
    .await?;
    assert_eq!(done["status"], "error");
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent["id"]}),
        )
        .await?,
    )?;
    let error = items
        .iter()
        .find(|i| i.kind == TimelineKind::Error)
        .ok_or_else(|| anyhow::anyhow!("no error item: {items:?}"))?;
    assert_eq!(
        error.data["message"],
        "RESOURCE_EXHAUSTED (code 429): Quota exceeded for model."
    );
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// [`antigravity_home`] whose fake agy logs every message it receives to `acp.log`.
fn antigravity_logged_home() -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.antigravity]\ncommand = {bin:?}\nargs = [\"acp\"]\nenv = {{ FAKE_ACP_LOG = {:?} }}\n",
            dir.path().join("acp.log")
        ),
    )?;
    Ok(dir)
}

/// The answers the fake agy got to its `session/request_permission`s.
fn permission_answers(home: &Path) -> Vec<Value> {
    read_log(home)
        .into_iter()
        .filter(|m| m.get("method").is_none() && m["result"]["outcome"].is_object())
        .map(|m| m["result"]["outcome"].clone())
        .collect()
}

/// agy 1.5.21 relays a subagent's approval-gated tool call onto the parent session as
/// `<child-session-uuid>:<call-id>`. It stays off the parent's timeline, yet still backs the
/// permission it asks for (`default` mode) or is approved unasked (Full access). TS: "keeps
/// relayed subagent tool calls off the parent timeline in $mode mode".
async fn relayed_subagent_call(mode: &str) -> anyhow::Result<()> {
    let asks = mode == "default";
    let dir = antigravity_logged_home()?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { call_as(&ctx, &phone(), method, params).await }
    };
    let agent = call(
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "Delegate and relay",
               "mode": mode}),
    )
    .await?;
    let id = agent["id"].clone();
    if asks {
        let blocked = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
        assert_eq!(blocked["status"], "blocked");
        let items: Vec<TimelineItem> =
            serde_json::from_value(call("agent.timeline.get", json!({"id": id})).await?)?;
        let perm = items
            .iter()
            .find(|i| i.kind == TimelineKind::Permission)
            .ok_or_else(|| anyhow::anyhow!("no permission: {items:?}"))?;
        // The request sent only the call's id: the rest is the relayed call's own data.
        assert_eq!(perm.data["title"], "Run cat /etc/hostname");
        assert_eq!(perm.data["kind"], "execute");
        assert_eq!(perm.data["input"]["CommandLine"], "cat /etc/hostname");
        let request_id = perm.data["request_id"].clone();
        call(
            "agent.permission.respond",
            json!({"id": id, "request_id": request_id, "option_id": "allow_once"}),
        )
        .await?;
    }
    let done = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    assert_eq!(done["status"], "idle");
    assert_eq!(done["mode"], mode);
    assert_eq!(
        permission_answers(dir.path()),
        [json!({"outcome": "selected", "optionId": "allow_once"})]
    );

    let items: Vec<TimelineItem> =
        serde_json::from_value(call("agent.timeline.get", json!({"id": id})).await?)?;
    assert_eq!(
        items.iter().any(|i| i.kind == TimelineKind::Permission),
        asks,
        "{items:?}"
    );
    let calls: Vec<&str> = items
        .iter()
        .filter(|i| i.kind == TimelineKind::ToolCall)
        .filter_map(|i| i.data["tool_call_id"].as_str())
        .collect();
    assert_eq!(calls, ["call_14389259621460517779"], "{items:?}");
    let text: String = items
        .iter()
        .filter(|i| i.kind == TimelineKind::AssistantMessage)
        .filter_map(|i| i.data["text"].as_str())
        .collect();
    assert_eq!(
        text,
        "Compare against [local.txt](file:///tmp/agy-probe-11541/local.txt) after `SIGINT`."
    );
    // A permission item ends the first part of the reply (TS shows permissions outside the
    // timeline, so its reply stays one message). The relayed call adds no split of its own.
    let messages = items
        .iter()
        .filter(|i| i.kind == TimelineKind::AssistantMessage)
        .count();
    assert_eq!(messages, if asks { 2 } else { 1 }, "{items:?}");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// A daemon whose agents run in the holder advertises capabilities from
/// `METHOD_CAPABILITIES`, since the holder's method table carries none. Every
/// capability the runtime registers must be there, keyed to methods it serves.
#[tokio::test]
async fn every_runtime_capability_reaches_a_holder_front() -> anyhow::Result<()> {
    let env = env().await?;
    let mut base = env.ctx.new_registry();
    paseo_agents::register_profiles(&env.ctx, &mut base)?;
    let reg = env.ctx.registry();
    let table: HashMap<&str, &[&str]> = paseo_agents::METHOD_CAPABILITIES.iter().copied().collect();
    for cap in &reg.capabilities {
        if let Some((_, topic)) = paseo_agents::TOPIC_CAPABILITIES
            .iter()
            .find(|(name, _)| *name == cap)
        {
            assert!(reg.topics.contains_key(*topic));
            continue;
        }
        if base.capabilities.contains(cap) {
            continue;
        }
        let methods = table
            .get(cap.as_str())
            .unwrap_or_else(|| panic!("{cap} is missing from METHOD_CAPABILITIES"));
        for m in *methods {
            assert!(reg.methods.contains_key(*m), "{cap}: {m} is not registered");
        }
    }
    for (cap, _) in paseo_agents::METHOD_CAPABILITIES {
        assert!(
            reg.capabilities.iter().any(|c| c == cap),
            "{cap} is not registered"
        );
    }
    Ok(())
}

#[tokio::test]
async fn antigravity_relayed_subagent_calls_stay_off_the_timeline() -> anyhow::Result<()> {
    relayed_subagent_call("default").await
}

#[tokio::test]
async fn antigravity_relayed_subagent_calls_are_approved_in_full_access() -> anyhow::Result<()> {
    relayed_subagent_call("full-access").await
}

/// Antigravity's Full access (TS `autoAcceptMode`): listed last and as the default, with the
/// app's danger styling; a new agent starts in it with agy in its `default` mode. It approves
/// `allow_once` unasked, still asks questions, and is entered or left only between turns.
#[tokio::test]
async fn antigravity_full_access_mode() -> anyhow::Result<()> {
    let dir = antigravity_logged_home()?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { call_as(&ctx, &phone(), method, params).await }
    };
    let agent = call(
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "needs permission"}),
    )
    .await?;
    let id = agent["id"].clone();
    let done = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    assert_eq!(done["status"], "idle");
    assert_eq!(done["mode"], "full-access");
    assert_eq!(
        permission_answers(dir.path()),
        [json!({"outcome": "selected", "optionId": "allow"})]
    );

    let list = call("provider.list", json!({ "probe": false })).await?;
    let entry = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["id"] == "antigravity")
        .cloned()
        .unwrap_or_default();
    // The app starts new agents in it too (`defaultModeId`).
    assert_eq!(entry["default_mode"], "full-access");
    let modes = entry["modes"].clone();
    assert_eq!(
        modes,
        json!([
            {"id": "default", "name": "Default", "icon": "Shield",
             "permission_tier": "safe"},
            {"id": "plan", "name": "Plan", "icon": "ShieldEllipsis", "permission_tier": "safe"},
            {"id": "full-access", "name": "Full access",
             "description": "Approve tool requests without asking.", "is_default": true,
             "icon": "ShieldOff", "color_tier": "dangerous",
             "permission_tier": "dangerous", "is_unattended": true},
        ])
    );

    // Questions are still asked.
    call("agent.prompt", json!({"id": id, "text": "question"})).await?;
    let blocked = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    assert_eq!(blocked["status"], "blocked");
    // Not while a permission waits, nor while a turn runs.
    let refused = call("agent.set_mode", json!({"id": id, "mode": "plan"})).await;
    assert!(refused.is_err(), "{refused:?}");
    call("agent.cancel", json!({"id": id})).await?;
    call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    call("agent.prompt", json!({"id": id, "text": "hang"})).await?;
    let home = dir.path().to_path_buf();
    // The create prompt, "question", then "hang".
    until("hang prompt", || {
        read_log(&home)
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count()
            == 3
    })
    .await?;
    let refused = call("agent.set_mode", json!({"id": id, "mode": "plan"})).await;
    assert!(refused.is_err(), "{refused:?}");
    call("agent.cancel", json!({"id": id})).await?;
    call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;

    // Between turns: out of it and back. Out of it, permissions are asked.
    let left = call("agent.set_mode", json!({"id": id, "mode": "plan"})).await?;
    assert_eq!(left["mode"], "plan");
    let back = call("agent.set_mode", json!({"id": id, "mode": "full-access"})).await?;
    assert_eq!(back["mode"], "full-access");
    let set: Vec<Value> = read_log(dir.path())
        .into_iter()
        .filter(|m| m["method"] == "session/set_mode")
        .map(|m| m["params"]["modeId"].clone())
        .collect();
    assert_eq!(set, [json!("plan"), json!("default")]);
    call("agent.set_mode", json!({"id": id, "mode": "default"})).await?;
    call(
        "agent.prompt",
        json!({"id": id, "text": "needs permission"}),
    )
    .await?;
    let blocked = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(permission_answers(dir.path()).len(), 1);
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// agy can ask for a permission while `session/set_mode` is still on its way back: the session
/// already runs in the new mode, so Full access must not approve it.
#[tokio::test]
async fn antigravity_full_access_approves_nothing_while_leaving() -> anyhow::Result<()> {
    let dir = antigravity_home("FAKE_ACP_PERMISSION_ON_SET_MODE = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { call_as(&ctx, &phone(), method, params).await }
    };
    let agent = call(
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "hi"}),
    )
    .await?;
    let id = agent["id"].clone();
    let done = call("agent.wait", json!({"id": id, "timeout_ms": 10_000})).await?;
    assert_eq!(done["mode"], "full-access");
    let left = call("agent.set_mode", json!({"id": id, "mode": "plan"})).await?;
    assert_eq!(left["mode"], "plan");
    let items: Vec<TimelineItem> =
        serde_json::from_value(call("agent.timeline.get", json!({"id": id})).await?)?;
    let perm = items
        .iter()
        .find(|i| i.kind == TimelineKind::Permission)
        .ok_or_else(|| anyhow::anyhow!("approved unasked: {items:?}"))?;
    assert_eq!(perm.data["title"], "Run ls");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// Full access is Antigravity's default, but it approves unasked: only an agent that runs
/// unattended itself gets a child in it by naming no mode (TS "cannot inherit mode").
#[tokio::test]
async fn antigravity_child_of_an_unattended_agent_starts_in_full_access() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let mut parents = vec![];
    for mode in ["default", "bypassPermissions"] {
        let made = call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "claude", "mode": mode}),
        )
        .await?;
        parents.push(serde_json::from_value::<Agent>(made)?);
    }
    let child = |parent: &Agent| {
        let me = as_agent(&ctx, parent);
        let ctx = &ctx;
        let p = json!({"workspace_id": WS, "provider": "antigravity", "prompt": "hi"});
        async move { call_as(ctx, &me, "agent.create", p).await }
    };
    let refused = child(&parents[0]).await;
    assert_eq!(refused.err().map(|e| e.code), Some("bad_request".into()));
    let made = child(&parents[1]).await?;
    let done = call_as(
        &ctx,
        &phone(),
        "agent.wait",
        json!({"id": made["id"], "timeout_ms": 10_000}),
    )
    .await?;
    assert!(
        done["parent"]
            .as_str()
            .is_some_and(|p| p.ends_with(&parents[1].id)),
        "{done}"
    );
    assert_eq!(done["mode"], "full-access");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// Moving agents to another provider is no way around the permission prompts: an agent that asks
/// cannot move one that asks, itself included, to a mode that does not. The user can.
#[tokio::test]
async fn an_asking_agent_cannot_switch_agents_to_an_unattended_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let mut made = vec![];
    for mode in ["default", "bypassPermissions"] {
        let a = call_as(
            &ctx,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "claude", "mode": mode}),
        )
        .await?;
        made.push(serde_json::from_value::<Agent>(a)?);
    }
    let (asks, free) = (&made[0], &made[1]);
    for (caller, blocked) in [
        (as_agent(&ctx, asks), true),
        (as_agent(&ctx, free), false),
        (phone(), false),
    ] {
        let r = call_as(
            &ctx,
            &caller,
            "agent.provider.switch_many",
            json!({"from": "claude", "to": "antigravity", "map": {
                "rules": [{"to_model": "m1"}],
                "modes": {"default": "full-access", "bypassPermissions": "full-access"}}}),
        )
        .await?;
        let state = |a: &Agent| {
            let all = r["agents"].as_array().into_iter().flatten();
            all.filter(|e| e["id"] == json!(a.id))
                .map(|e| e["state"] == "blocked")
                .next()
        };
        assert_eq!(state(asks), Some(blocked), "{r}");
        assert_eq!(state(free), Some(false), "it never asked: {r}");
    }
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// agy streams a loaded session's history after its `session/load` reply. The resumed turn
/// waits it out instead of taking it for the turn's output (TS `loadReplayQuietPeriodMs`).
#[tokio::test]
async fn antigravity_history_streamed_after_load_is_not_duplicated() -> anyhow::Result<()> {
    let dir = antigravity_home("FAKE_ACP_REPLAY_AFTER_LOAD = \"1\"")?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let agent = call_as(
        &ctx1,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "antigravity", "prompt": "hello"}),
    )
    .await?;
    let id = agent["id"].clone();
    call_as(&ctx1, &phone(), "agent.wait", json!({"id": id})).await?;
    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    call_as(
        &ctx2,
        &phone(),
        "agent.prompt",
        json!({"id": id, "text": "after restart"}),
    )
    .await?;
    let done = call_as(
        &ctx2,
        &phone(),
        "agent.wait",
        json!({"id": id, "timeout_ms": 10_000}),
    )
    .await?;
    assert_eq!(done["status"], "idle");
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(&ctx2, &phone(), "agent.timeline.get", json!({"id": id})).await?,
    )?;
    let replayed: Vec<&TimelineItem> = items
        .iter()
        .filter(|i| {
            let t = i.data["text"].as_str().unwrap_or_default();
            t.contains("earlier question") || t.contains("earlier answer")
        })
        .collect();
    assert!(
        replayed.is_empty(),
        "replayed history in the timeline: {replayed:?}"
    );
    ctx2.cancel.cancel();
    paseo_agents::shutdown(&ctx2).await;
    Ok(())
}

/// Status updates (`session_info_update`) after `session/load` do not extend the replay's
/// quiet period, or an adapter sending them often would hold the session open for good. TS:
/// "does not extend the load replay wait for session_info_update notifications".
#[tokio::test]
async fn antigravity_status_updates_do_not_hold_the_load_replay_open() -> anyhow::Result<()> {
    let dir = antigravity_home("FAKE_ACP_STATUS_AFTER_LOAD = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let agent = import_antigravity(&ctx).await?;
    assert_eq!(agent["status"], "idle");
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}

/// History agy replays after the quiet period is skipped until the next prompt, as TS does
/// (`replayWindow = "skip"`); it does not reach the timeline as stray output.
#[tokio::test]
async fn antigravity_late_replay_after_the_quiet_period_is_skipped() -> anyhow::Result<()> {
    let dir = antigravity_home("FAKE_ACP_REPLAY_AFTER_LOAD = \"pause\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let agent = import_antigravity(&ctx).await?;
    let id = agent["id"].clone();
    // The second history item comes 500ms after the first, long after the quiet period.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let texts = |items: &[TimelineItem]| -> Vec<String> {
        items
            .iter()
            .filter_map(|i| i.data["text"].as_str().map(String::from))
            .collect()
    };
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.timeline.get", json!({"id": id})).await?,
    )?;
    let seen = texts(&items);
    assert!(seen.iter().any(|t| t == "earlier question"), "{seen:?}");
    assert!(!seen.iter().any(|t| t == "earlier answer"), "{seen:?}");

    // The next prompt's reply is not skipped.
    call_as(
        &ctx,
        &phone(),
        "agent.prompt",
        json!({"id": id, "text": "hello"}),
    )
    .await?;
    let done = call_as(
        &ctx,
        &phone(),
        "agent.wait",
        json!({"id": id, "timeout_ms": 10_000}),
    )
    .await?;
    assert_eq!(done["status"], "idle");
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(&ctx, &phone(), "agent.timeline.get", json!({"id": id})).await?,
    )?;
    assert!(
        items
            .iter()
            .any(|i| i.kind == TimelineKind::AssistantMessage),
        "{items:?}"
    );
    assert!(!texts(&items).iter().any(|t| t == "earlier answer"));
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    Ok(())
}
