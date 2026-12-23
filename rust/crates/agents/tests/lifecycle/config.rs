//! Agent options, profiles and idle release.

use super::*;

/// Spec 2.18: an adapter idle for `agents.idle_stop_secs` is stopped; the
/// next prompt starts a new one and resumes the session with `session/load`.
#[tokio::test]
async fn idle_adapters_are_stopped_and_resume_on_the_next_prompt() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let cfg = dir.path().join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        toml.replacen("[agents]\n", "[agents]\nidle_stop_secs = 1\n", 1),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let procs = || -> i64 {
        e.ctx
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))
            .unwrap_or(-1)
    };

    let a = e.create(Some("hi")).await?;
    let a = e.wait(&a.id).await?;
    assert_eq!(a.status, AgentStatus::Idle);
    assert_eq!(procs(), 1);
    until("idle adapter stopped", || procs() == 0).await?;
    // Stopping an idle adapter is not an error.
    let after = e.wait(&a.id).await?;
    assert_eq!(after.status, AgentStatus::Idle);
    assert!(of_kind(&e.items(&a.id).await?, TimelineKind::Error).is_empty());
    assert!(!e.log().iter().any(|m| m["method"] == "session/load"));

    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let loads: Vec<_> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/load")
        .collect();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], json!(a.session_id));
    let items = e.items(&a.id).await?;
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 2);
    // The replayed history is dropped, not duplicated.
    assert_eq!(of_kind(&items, TimelineKind::UserMessage).len(), 2);
    Ok(())
}

/// An agent whose adapter reports the mode and model as config options only, in mode `plan`,
/// after its idle adapter was stopped.
async fn asleep_config_agent() -> anyhow::Result<(Env, Agent)> {
    let dir = tempfile::tempdir()?;
    write_config_with(
        dir.path(),
        ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_MODE_OPTION = \"only\", FAKE_ACP_M2_EFFORT = \"1\"",
    )?;
    let cfg = dir.path().join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        toml.replacen("[agents]\n", "[agents]\nidle_stop_secs = 1\n", 1),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "mode": "plan", "prompt": "hi"}),
        )
        .await?,
    )?;
    let a = e.wait(&a.id).await?;
    assert_eq!(a.mode.as_deref(), Some("plan"));
    assert_eq!(a.model.as_deref(), Some("m1"));
    until("idle adapter stopped", || {
        e.ctx
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))
            .unwrap_or(-1)
            == 0
    })
    .await?;
    Ok((e, a))
}

/// `(mode, model, effort)` as the agent and its options show them.
async fn shown_config(e: &Env, id: &str) -> anyhow::Result<[Option<String>; 3]> {
    let a: Agent = serde_json::from_value(e.call("agent.get", json!({"id": id})).await?)?;
    let options = e.call("agent.options.list", json!({"id": id})).await?;
    let current = |id: &str| {
        options["options"]
            .as_array()
            .and_then(|o| o.iter().find(|o| o["id"] == id))
            .and_then(|o| o["current"].as_str())
            .map(String::from)
    };
    assert_eq!(current("mode"), a.mode, "{options}");
    assert_eq!(current("model"), a.model, "{options}");
    Ok([a.mode, a.model, current("effort")])
}

/// TS "asleep set ... wake zero sessions": an option set after the mode keeps the new mode.
#[tokio::test]
async fn an_option_set_on_an_idle_agent_keeps_its_new_mode() -> anyhow::Result<()> {
    let (e, a) = asleep_config_agent().await?;
    e.call("agent.set_mode", json!({"id": a.id, "mode": "default"}))
        .await?;
    e.call(
        "agent.set_option",
        json!({"id": a.id, "key": "effort", "value": "high"}),
    )
    .await?;
    assert_eq!(
        shown_config(&e, &a.id).await?,
        config("default", "m1", "high")
    );
    // Nothing woke the provider; the next session gets the settings.
    assert!(!e.log().iter().any(|m| m["method"] == "session/load"));
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    assert_eq!(
        shown_config(&e, &a.id).await?,
        config("default", "m1", "high")
    );
    Ok(())
}

#[tokio::test]
async fn config_applied_to_an_idle_agent_keeps_its_mode_and_model() -> anyhow::Result<()> {
    let (e, a) = asleep_config_agent().await?;
    e.call(
        "agent.config.apply",
        json!({"id": a.id, "provider": "fake", "model": "m2", "mode": "default",
               "options": {"thought_level": "max"}}),
    )
    .await?;
    assert_eq!(
        shown_config(&e, &a.id).await?,
        config("default", "m2", "max")
    );
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    assert_eq!(
        shown_config(&e, &a.id).await?,
        config("default", "m2", "max")
    );
    Ok(())
}

/// The stored choices are the old model's (TS clears a sleeping agent's controls when its model
/// changes), so the next session checks the effort.
#[tokio::test]
async fn an_idle_agents_new_model_takes_its_own_effort() -> anyhow::Result<()> {
    let (e, a) = asleep_config_agent().await?;
    // The model the agent already has keeps its choices.
    e.call("agent.set_model", json!({"id": a.id, "model": "m1"}))
        .await?;
    let max = json!({"id": a.id, "key": "effort", "value": "max"});
    let err = e.call("agent.set_option", max.clone()).await.unwrap_err();
    assert_eq!(err.code, "bad_request");

    e.call("agent.set_model", json!({"id": a.id, "model": "m2"}))
        .await?;
    e.call("agent.set_option", max).await?;
    assert_eq!(shown_config(&e, &a.id).await?, config("plan", "m2", "max"));
    let catalog = e.call("provider.list", Value::Null).await?;
    let fake = catalog
        .as_array()
        .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(fake["models"][0]["thinking_options"][0]["id"], "low");

    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    assert_eq!(shown_config(&e, &a.id).await?, config("plan", "m2", "max"));
    Ok(())
}

/// TS "applyAgentConfig rejects an archived agent without resuming it".
#[tokio::test]
async fn archived_agents_take_no_config_edits() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    let a = e.wait(&a.id).await?;
    e.call("agent.archive", json!({"id": a.id})).await?;
    for (method, params) in [
        ("agent.set_mode", json!({"id": a.id, "mode": "plan"})),
        ("agent.set_model", json!({"id": a.id, "model": "m2"})),
        (
            "agent.set_option",
            json!({"id": a.id, "key": "mode", "value": "plan"}),
        ),
        (
            "agent.config.apply",
            json!({"id": a.id, "provider": "fake", "model": "m2", "mode": "plan"}),
        ),
    ] {
        let err = e.call(method, params).await.expect_err(method);
        assert_eq!(err.code, "conflict", "{method}: {err}");
        assert!(err.message.contains("archived"), "{method}: {err}");
    }
    let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!((after.mode, after.model), (a.mode, a.model));
    Ok(())
}

/// TS "empty or whitespace modeId rejects identically on awake and asleep sessions".
#[tokio::test]
async fn blank_modes_are_rejected_awake_and_asleep() -> anyhow::Result<()> {
    let e = env().await?;
    let asleep = e.create(None).await?;
    let awake = e.create(Some("hi")).await?;
    let awake = e.wait(&awake.id).await?;
    for a in [asleep, awake] {
        for mode in ["", "   "] {
            for (method, params) in [
                ("agent.set_mode", json!({"id": a.id, "mode": mode})),
                (
                    "agent.config.apply",
                    json!({"id": a.id, "provider": "fake", "model": "m2", "mode": mode}),
                ),
            ] {
                let err = e.call(method, params).await.expect_err(method);
                assert_eq!(err.code, "bad_request", "{method}: {err}");
                assert!(err.message.contains("Mode ID cannot be empty"), "{err}");
            }
        }
        let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
        assert_eq!((after.mode, after.model), (a.mode, a.model));
    }
    Ok(())
}

#[tokio::test]
async fn agent_profile_metadata_and_instructions_reach_the_provider() -> anyhow::Result<()> {
    let e = env().await?;
    let profile = json!({
        "id": "advisor", "name": "Advisor", "provider": "fake",
        "model": "m2", "mode": "plan", "thinking_option_id": "high",
        "notes": "Independent advice", "system_prompt": "Inspect the logs and explain.",
        "launch_options": {"feature": true},
    });
    let apply = |profiles| e.call("provider.profiles.replace", json!({"profiles": profiles}));
    let saved = apply(vec![profile.clone()]).await?;
    assert_eq!(saved[0]["id"], "advisor");
    assert!(apply(vec![profile.clone(), profile]).await.is_err());
    let listed = e.call("profiles.list", json!({})).await?;
    assert_eq!(listed["profiles"][0]["notes"], "Independent advice");
    assert_eq!(listed["profiles"][0]["thinkingOptionId"], "high");
    assert_eq!(listed["profiles"][0]["options"], json!({"feature": true}));

    let out = e
        .call(
            "agent.create",
            json!({
                "workspace_id": WS, "provider": "fake", "profile": "Advisor",
                "prompt": "Review the branch"
            }),
        )
        .await?;
    let id = out["id"].as_str().expect("agent id");
    e.wait(id).await?;
    let log = e.log();
    let prompt = log
        .iter()
        .find(|m| m["method"] == "session/prompt")
        .expect("provider received a prompt");
    let blocks = prompt["params"]["prompt"]
        .as_array()
        .expect("prompt blocks");
    assert!(
        blocks[0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("Inspect the logs and explain."))
    );
    assert_eq!(blocks[1]["text"], "Review the branch");
    let rows = e.items(id).await?;
    assert_eq!(
        of_kind(&rows, TimelineKind::UserMessage)[0].data["text"],
        "Review the branch"
    );
    Ok(())
}

#[tokio::test]
async fn create_applies_a_provider_profile_under_explicit_params() -> anyhow::Result<()> {
    let env = env().await?;
    let p = env
        .call(
            "provider.profiles.set",
            json!({"provider": "fake", "name": " deep ", "model": "big", "mode": "plan",
                   "options": {"thought_level": "high", "effort": "max"}}),
        )
        .await?;
    assert_eq!(p["name"], "deep");
    assert!(
        env.call(
            "provider.profiles.set",
            json!({"provider": "nope", "name": "x"})
        )
        .await
        .is_err()
    );
    let list = env
        .call("provider.profiles.list", json!({"provider": "fake"}))
        .await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1));

    let from_profile: Agent = serde_json::from_value(
        env.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "profile": "deep"}),
        )
        .await?,
    )?;
    assert_eq!(from_profile.model.as_deref(), Some("big"));
    assert_eq!(from_profile.mode.as_deref(), Some("plan"));

    let explicit: Agent = serde_json::from_value(
        env.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "profile": "deep",
                   "model": "small", "options": {"thought_level": "low"}}),
        )
        .await?,
    )?;
    assert_eq!(explicit.model.as_deref(), Some("small"));
    assert_eq!(explicit.mode.as_deref(), Some("plan"));
    let options: String = env.ctx.db.with(|c| {
        Ok(c.query_row(
            "SELECT options FROM agents WHERE id=?1",
            [&explicit.id],
            |r| r.get(0),
        )?)
    })?;
    let options: Value = serde_json::from_str(&options)?;
    assert_eq!(options, json!({"thought_level": "low", "effort": "max"}));

    let missing = env
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "profile": "nope"}),
        )
        .await;
    assert!(missing.is_err());
    env.call(
        "provider.profiles.delete",
        json!({"provider": "fake", "name": "deep"}),
    )
    .await?;
    assert!(
        env.call(
            "provider.profiles.delete",
            json!({"provider": "fake", "name": "deep"})
        )
        .await
        .is_err()
    );
    Ok(())
}
