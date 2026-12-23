//! Providers, models, modes and the probes behind them.

use super::*;

#[tokio::test]
async fn modes_models_and_provider_list() -> anyhow::Result<()> {
    let e = env().await?;
    let providers = e.call("provider.list", Value::Null).await?;
    let fake = providers
        .as_array()
        .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(fake["available"], true);
    assert_eq!(fake["name"], "Fake");

    let a = e.create(None).await?;
    // Before any session: remembered and applied at session start.
    let set: Agent = serde_json::from_value(
        e.call("agent.set_mode", json!({"id": a.id, "mode": "plan"}))
            .await?,
    )?;
    assert_eq!(set.mode.as_deref(), Some("plan"));
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.mode.as_deref(), Some("plan"));
    assert!(
        e.log()
            .iter()
            .any(|m| m["method"] == "session/set_mode" && m["params"]["modeId"] == "plan")
    );

    let set: Agent = serde_json::from_value(
        e.call("agent.set_model", json!({"id": a.id, "model": "m2"}))
            .await?,
    )?;
    assert_eq!(set.model.as_deref(), Some("m2"));
    assert!(
        e.log()
            .iter()
            .any(|m| m["method"] == "session/set_model" && m["params"]["modelId"] == "m2")
    );

    let providers = e.call("provider.list", Value::Null).await?;
    let fake = providers
        .as_array()
        .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        fake["models"],
        json!([
            {"id": "m1", "name": "Model One", "is_default": true},
            {"id": "m2", "name": "Model Two"}
        ])
    );
    assert_eq!(fake["modes"].as_array().map(Vec::len), Some(2));
    Ok(())
}

/// Adapters don't inherit the daemon's `PASEO_*` variables; the provider's
/// own `env` still reaches them. Reruns this test binary with a `PASEO_*`
/// variable set (the environment of this process can't be changed safely).
#[test]
fn adapters_do_not_inherit_paseo_env() -> anyhow::Result<()> {
    let out = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "catalog::paseo_env_is_stripped", "--nocapture"])
        .env("PASEO_RS_LEAK_TEST", "1")
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("1 passed"), "{stdout}");
    Ok(())
}

/// Run by [`adapters_do_not_inherit_paseo_env`]; does nothing on its own.
#[tokio::test]
async fn paseo_env_is_stripped() -> anyhow::Result<()> {
    if std::env::var_os("PASEO_RS_LEAK_TEST").is_none() {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", PASEO_WANTED = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let envs: Vec<Value> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "_env")
        .map(|m| m["params"]["paseo"].clone())
        .collect();
    assert!(!envs.is_empty());
    for names in envs {
        let mut keys = names
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, ["PASEO_AGENT_ID", "PASEO_WANTED"]);
    }
    Ok(())
}

/// A model the adapter doesn't offer fails before the agent can run on its default.
#[tokio::test]
async fn unknown_model_is_reported() -> anyhow::Result<()> {
    let e = env().await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "model": "m9", "prompt": "hi"}),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    assert_eq!(done.model.as_deref(), Some("m9"));
    assert!(!e.log().iter().any(|m| m["method"] == "session/set_model"));
    let items = e.items(&a.id).await?;
    assert!(
        items.iter().any(|i| i.kind == TimelineKind::Error
            && i.data
                .to_string()
                .contains("Model m9 is not offered by provider fake")
            && i.data.to_string().contains("m1")),
        "{items:#?}"
    );
    Ok(())
}

/// Claude runs models its list leaves out, such as an older one (TS passes any id to the SDK): at
/// create, on resume and after a provider switch. One the adapter refuses is an error.
#[tokio::test]
async fn claude_runs_a_model_it_does_not_list() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    write_config(home)?;
    let cfg = home.join("config.toml");
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        format!(
            "{toml}\n[agents.providers.claude]\ncommand = {bin:?}\nenv = {{ FAKE_ACP_LOG = {:?}, FAKE_ACP_REJECT_MODEL = \"bogus\", CLAUDE_CONFIG_DIR = {:?} }}\n",
            home.join("acp.log").to_string_lossy(),
            home.join("claude").to_string_lossy(),
        ),
    )?;
    let ctx = boot(home, Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let sets = || {
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/set_model" && m["params"]["modelId"] == "old-model")
            .count()
    };
    let create = async |provider: &str, model: Option<&str>| -> anyhow::Result<Agent> {
        let a: Agent = serde_json::from_value(
            e.call(
                "agent.create",
                json!({"workspace_id": WS, "provider": provider, "model": model, "prompt": "hi"}),
            )
            .await?,
        )?;
        e.wait(&a.id).await
    };

    let a = create("claude", Some("old-model")).await?;
    assert_eq!(a.status, AgentStatus::Idle, "{:#?}", e.items(&a.id).await?);
    assert_eq!(a.model.as_deref(), Some("old-model"));
    assert_eq!(sets(), 1);

    e.call("agent.session.reload", json!({"id": a.id})).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    let resumed = e.wait(&a.id).await?;
    assert_eq!(resumed.status, AgentStatus::Idle);
    assert_eq!(resumed.model.as_deref(), Some("old-model"));
    assert_eq!(sets(), 2);

    let b = create("fake", None).await?;
    e.call(
        "agent.provider.switch",
        json!({"id": b.id, "provider": "claude", "model": "old-model", "prompt": "go on"}),
    )
    .await?;
    let switched = e.wait(&b.id).await?;
    assert_eq!(switched.status, AgentStatus::Idle);
    assert_eq!(switched.model.as_deref(), Some("old-model"));
    assert_eq!(sets(), 3);

    let refused = create("claude", Some("bogus")).await?;
    assert_eq!(refused.status, AgentStatus::Error);
    let items = e.items(&refused.id).await?;
    assert!(
        items.iter().any(|i| i.kind == TimelineKind::Error
            && i.data.to_string().contains("bogus")
            && i.data.to_string().contains("no such model here")),
        "{items:#?}"
    );
    assert!(!e.log().iter().any(|m| m["method"] == "session/prompt"
        && m["params"]["sessionId"] == json!(refused.session_id)));
    Ok(())
}

/// claude-agent-acp reports models only as a `model` config option.
#[tokio::test]
async fn models_from_config_options() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_CONFIG_MODELS = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "model": "m2", "prompt": "hi"}),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.model.as_deref(), Some("m2"));
    assert!(done.capabilities.contains(&"set_model".to_string()));
    let fake = e.call("provider.list", Value::Null).await?;
    let fake = fake
        .as_array()
        .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
        .cloned()
        .unwrap_or_default();
    let thinking = json!([
        {"id": "low", "name": "Low"},
        {"id": "medium", "name": "Medium", "is_default": true},
        {"id": "high", "name": "High"}
    ]);
    assert_eq!(
        fake["models"],
        json!([
            {"id": "m1", "name": "Model One", "is_default": true,
             "thinking_options": thinking, "default_thinking_option_id": "medium"},
            {"id": "m2", "name": "Model Two",
             "thinking_options": thinking, "default_thinking_option_id": "medium"}
        ])
    );
    let set: Agent = serde_json::from_value(
        e.call("agent.set_model", json!({"id": a.id, "model": "m1"}))
            .await?,
    )?;
    assert_eq!(set.model.as_deref(), Some("m1"));
    let sets: Vec<_> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/set_config_option")
        .map(|m| m["params"]["value"].clone())
        .collect();
    assert_eq!(sets, vec![json!("m2"), json!("m1")]);
    assert!(!e.log().iter().any(|m| m["method"] == "session/set_model"));
    Ok(())
}

/// The `session/set_config_option` calls of the structured-generation
/// session that started last: `(configId, value)`, up to its prompt.
fn generation_sets(log: &[Value]) -> Vec<(String, String)> {
    let start = log
        .iter()
        .rposition(|m| {
            m["method"] == "session/new"
                && m["params"]["cwd"]
                    .as_str()
                    .is_some_and(|c| c.contains("paseo-llm-"))
        })
        .expect("a generation session");
    log[start..]
        .iter()
        .take_while(|m| m["method"] != "session/prompt")
        .filter(|m| m["method"] == "session/set_config_option")
        .map(|m| {
            let p = &m["params"];
            let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
            (s(&p["configId"]), s(&p["value"]))
        })
        .collect()
}

/// TS names a workspace with the launched agent's model and thinking
/// option (#13752): generation on the agent's provider runs on the agent's
/// model and its current thinking level, else the one it was created with.
#[tokio::test]
async fn generation_on_the_agents_provider_uses_its_model_and_thinking_level() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_CONFIG_MODELS = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let schema = json!({"type": "object", "properties": {"title": {"type": "string"}}});
    let generate = |id: String| {
        let (ctx, schema) = (e.ctx.clone(), schema.clone());
        async move {
            ctx.generate_json(Some(&id), "Name this task", "fix the login bug", schema)
                .await
        }
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());

    // Created with a model and a thinking level; its session has not run.
    let fresh: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "model": "m2",
                   "options": {"thought_level": "high"}}),
        )
        .await?,
    )?;
    generate(fresh.id.clone()).await?;
    assert_eq!(
        generation_sets(&e.log()),
        [pair("model", "m2"), pair("effort", "high")]
    );

    // A running session's level wins over the one it was created with.
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "model": "m2",
                   "options": {"thought_level": "high"}, "prompt": "hi"}),
        )
        .await?,
    )?;
    e.wait(&a.id).await?;
    e.call(
        "agent.set_option",
        json!({"id": a.id, "key": "thought_level", "value": "low"}),
    )
    .await?;
    generate(a.id.clone()).await?;
    assert_eq!(
        generation_sets(&e.log()),
        [pair("model", "m2"), pair("effort", "low")]
    );

    // Already on the defaults: nothing to set.
    let plain = e.create(None).await?;
    generate(plain.id.clone()).await?;
    assert!(generation_sets(&e.log()).is_empty());
    Ok(())
}

/// The session's `available_commands_update` is served by
/// `agent.commands.list`, and to drafts of the same provider.
#[tokio::test]
async fn slash_commands_from_the_session() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_COMMANDS = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let draft = json!({"provider": "fake", "cwd": e.dir.path().join("repo")});
    assert_eq!(
        e.call("agent.commands.list", draft.clone()).await?,
        json!({"commands": []})
    );
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let want = json!({"commands": [
        {"name": "review", "description": "Review a change", "argument_hint": "<pr>", "kind": "command"},
        {"name": "paseo", "description": "Paseo reference", "argument_hint": "", "kind": "skill"},
    ]});
    // The update follows the `session/new` reply, so it may land after the turn.
    let mut listed = Value::Null;
    for _ in 0..200 {
        listed = e.call("agent.commands.list", json!({"id": a.id})).await?;
        if listed == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(listed, want);
    assert_eq!(e.call("agent.commands.list", draft).await?, want);
    let other = json!({"provider": "fake", "cwd": "/elsewhere"});
    assert_eq!(e.call("agent.commands.list", other).await?, want);
    let none = json!({"provider": "claude", "cwd": "/elsewhere"});
    assert_eq!(
        e.call("agent.commands.list", none).await?,
        json!({"commands": []})
    );
    assert!(e.call("agent.commands.list", json!({})).await.is_err());
    Ok(())
}

#[tokio::test]
async fn provider_list_probes_uncached_catalogs() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let model_file = dir.path().join("models");
    write_config_with(
        dir.path(),
        &format!(
            ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_MODEL_FILE = {:?}",
            model_file.to_string_lossy(),
        ),
    )?;
    let cfg = dir.path().join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    // Probe on; the built-ins point at nothing installed, so only `fake` runs.
    std::fs::write(
        &cfg,
        toml.replacen("probe = false", "probe = true", 1)
            + "\n[agents.providers.claude]\ncommand = \"paseo-no-such-adapter\"\n\
               \n[agents.providers.codex]\ncommand = \"paseo-no-such-adapter\"\n",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let fake = |list: Value| {
        list.as_array()
            .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
            .cloned()
            .unwrap_or_default()
    };
    // No agent ever ran.
    let p = fake(e.call("provider.list", Value::Null).await?);
    assert_eq!(p["models"].as_array().map(Vec::len), Some(2), "{p}");
    assert_eq!(p["modes"].as_array().map(Vec::len), Some(2), "{p}");
    let started = |e: &Env| {
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/new")
            .count()
    };
    assert_eq!(started(&e), 1);
    // Cached now: no second probe.
    e.call("provider.list", Value::Null).await?;
    assert_eq!(started(&e), 1);
    std::fs::write(&model_file, "m3")?;
    let refreshed = e
        .call("provider.catalog.refresh", json!({"providers": ["fake"]}))
        .await?;
    assert_eq!(fake(refreshed)["models"][1]["id"], "m3");
    assert_eq!(started(&e), 2);
    e.call("provider.catalog.refresh", json!({"providers": ["fake"]}))
        .await?;
    assert_eq!(started(&e), 3);
    Ok(())
}

#[tokio::test]
async fn workspace_probe_preserves_existing_project_transcripts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo)?;
    let state = home.join("claude");
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = true\n[agents.providers.claude]\ncommand = {bin:?}\nenv = {{ CLAUDE_CONFIG_DIR = {state:?}, FAKE_ACP_CWD_MODELS = '1' }}\n[agents.providers.codex]\ncommand = 'paseo-no-such-adapter'\n"
        ),
    )?;
    let folder: String = repo
        .canonicalize()?
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let project = state.join("projects").join(folder);
    std::fs::create_dir_all(&project)?;
    let existing = project.join("earlier.jsonl");
    std::fs::write(&existing, "earlier session")?;
    let ctx = boot(home, Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let agent: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "claude"}),
        )
        .await?,
    )?;
    let list = e
        .ctx
        .call_local(
            agent_caller(&e, &agent.id),
            "provider.list",
            json!({}),
            None,
            None,
        )
        .await?;
    let claude = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["id"] == "claude")
        .expect("Claude provider");
    assert_eq!(claude["models"][1]["id"], "model-for-repo");
    assert_eq!(std::fs::read_to_string(existing)?, "earlier session");
    Ok(())
}

/// TS `list_models uses the caller's workspace and keeps top-level discovery
/// global` (#13728): an agent's `provider.list` reads the catalog of a session
/// opened in its own folder; a client's stays host-wide.
#[tokio::test]
async fn provider_list_shows_an_agent_the_models_of_its_workspace() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_probe_config(dir.path(), r#", FAKE_ACP_CWD_MODELS = "1""#)?;
    std::fs::create_dir_all(dir.path().join("repo4"))?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let mut ids = vec![];
    for ws in [WS, "wks_4"] {
        let a: Agent = serde_json::from_value(
            e.call(
                "agent.create",
                json!({"workspace_id": ws, "provider": "fake"}),
            )
            .await?,
        )?;
        ids.push((ws, a.id));
    }
    let model_ids = |list: Value| -> Vec<String> {
        fake_provider(&list)["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect()
    };
    for ((ws, id), folder) in ids.iter().zip(["repo", "repo4"]) {
        let caller = Caller::Agent {
            name: "x".into(),
            agent_id: id.clone(),
            workspace_id: (*ws).into(),
            host: e.ctx.host_id.clone(),
            account_id: None,
            grants: None,
        };
        let list = e
            .ctx
            .call_local(caller, "provider.list", json!({}), None, None)
            .await?;
        assert_eq!(
            model_ids(list),
            ["m1".to_string(), format!("model-for-{folder}")]
        );
    }
    let global = model_ids(e.call("provider.list", json!({})).await?);
    assert_eq!(global.len(), 2, "{global:?}");
    assert!(
        global[1].starts_with("model-for-paseo-probe-"),
        "{global:?}"
    );
    // The workspace probes became no agents.
    assert_eq!(
        e.call("agent.list", json!({}))
            .await?
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    Ok(())
}

#[tokio::test]
async fn draft_controls_follow_model_and_launch_without_changing_defaults() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(
        dir.path(),
        r#", FAKE_ACP_CONFIG_MODELS = "1", FAKE_ACP_SPEED = "1", FAKE_ACP_MODE_OPTION = "1""#,
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let draft = json!({"provider":"fake", "mode":"plan", "model":"m2", "thought_level":"high"});
    let list = e.call("provider.controls.list", draft.clone()).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    assert_eq!(list[0]["id"], "speed");
    assert_eq!(list[0]["current"], "normal");
    assert_eq!(list[0]["choices"][1]["id"], "fast");
    assert_eq!(e.call("agent.list", json!({})).await?, json!([]));
    assert!(
        e.call("provider.controls.list", json!({"provider":"missing"}))
            .await
            .is_err()
    );
    let created = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider":"fake", "mode":"plan",
        "model":"m2", "options":{"thought_level":"high", "speed":"fast"}, "prompt":"hello"}),
        )
        .await?;
    let id = created["id"].as_str().unwrap();
    let done = e.wait(id).await?;
    assert_eq!(done.mode.as_deref(), Some("plan"));
    assert_eq!(done.model.as_deref(), Some("m2"));
    let session = e.call("agent.options.list", json!({"id":id})).await?;
    for (id, expected) in [("speed", "fast"), ("effort", "high")] {
        assert!(
            session["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["id"] == id && o["current"] == expected),
            "{session}"
        );
    }
    assert_eq!(e.call("provider.controls.list", draft).await?, list);
    assert_eq!(
        e.call(
            "provider.controls.list",
            json!({"provider":"fake", "model":"m1"})
        )
        .await?,
        json!([])
    );
    Ok(())
}

/// A plugin's provider (Antigravity) starts disabled until the user turns it on; the built-in
/// providers and ones written into `[agents.providers]` start enabled.
#[tokio::test]
async fn plugin_providers_start_disabled_and_enabling_one_persists() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db = Db::open_in_memory()?;
    let ctx = boot_defaults(dir.path(), db.clone()).await?;
    let e = Env { dir, ctx };
    let enabled = |list: &Value, id: &str| {
        list.as_array()
            .and_then(|a| a.iter().find(|p| p["id"] == id))
            .map(|p| p["enabled"].clone())
            .unwrap_or(Value::Null)
    };

    let list = e.call("provider.list", json!({"probe": false})).await?;
    assert_eq!(enabled(&list, "antigravity"), false, "{list}");
    assert_eq!(enabled(&list, "claude"), true, "{list}");
    assert_eq!(enabled(&list, "fake"), true, "{list}");

    let list = e
        .call(
            "provider.settings.set_enabled",
            json!({"providers": {"antigravity": true}}),
        )
        .await?;
    assert_eq!(enabled(&list, "antigravity"), true, "{list}");

    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, .. } = e;
    let ctx = boot_defaults(dir.path(), db).await?;
    let e = Env { dir, ctx };
    let list = e.call("provider.list", json!({"probe": false})).await?;
    assert_eq!(enabled(&list, "antigravity"), true, "{list}");
    let list = e
        .call(
            "provider.settings.set_enabled",
            json!({"providers": {"antigravity": false}}),
        )
        .await?;
    assert_eq!(enabled(&list, "antigravity"), false, "{list}");
    Ok(())
}

#[tokio::test]
async fn provider_toggle_persists_and_blocks_new_agents() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db = Db::open_in_memory()?;
    let ctx = boot(dir.path(), db.clone()).await?;
    let e = Env { dir, ctx };

    let list = e
        .call(
            "provider.settings.set_enabled",
            json!({"providers": {"fake": false}}),
        )
        .await?;
    assert_eq!(fake_provider(&list)["enabled"], false);
    assert!(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake"})
        )
        .await
        .is_err()
    );
    assert!(
        e.call("provider.catalog.refresh", json!({"providers": ["fake"]}))
            .await
            .is_err()
    );

    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, .. } = e;
    let ctx = boot(dir.path(), db).await?;
    let e = Env { dir, ctx };
    let list = e.call("provider.list", json!({"probe": false})).await?;
    assert_eq!(fake_provider(&list)["enabled"], false);
    let list = e
        .call(
            "provider.settings.set_enabled",
            json!({"providers": {"fake": true}}),
        )
        .await?;
    assert_eq!(fake_provider(&list)["enabled"], true);
    e.call(
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake"}),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn thinking_level_from_config_options() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_CONFIG_MODELS = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    // Asked for at create, by category: applied at session start.
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi",
                   "options": {"thought_level": "high"}}),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert!(done.capabilities.contains(&"set_option".to_string()));
    let effort = |list: Value| {
        list["options"]
            .as_array()
            .and_then(|l| l.iter().find(|o| o["id"] == "effort"))
            .cloned()
            .unwrap_or_default()
    };
    let opt = effort(e.call("agent.options.list", json!({"id": a.id})).await?);
    assert_eq!(opt["category"], "thought_level");
    assert_eq!(opt["current"], "high");
    assert_eq!(opt["choices"].as_array().map(Vec::len), Some(3));

    let mut directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let initial = directory.snapshot.take().unwrap_or_default();
    assert_eq!(
        effort(json!({"options":initial[0]["controls"]}))["current"],
        "high"
    );
    // Changed later, by id.
    e.call(
        "agent.set_option",
        json!({"id": a.id, "key": "effort", "value": "low"}),
    )
    .await?;
    let opt = effort(e.call("agent.options.list", json!({"id": a.id})).await?);
    assert_eq!(opt["current"], "low");
    let updated = tokio::time::timeout(Duration::from_secs(5), directory.events.next()).await?;
    assert!(
        matches!(updated,Some(SubEvent::Delta{delta,..}) if effort(json!({"options":delta["item"]["controls"]}))["current"]=="low")
    );
    for (key, value) in [("effort", "extreme"), ("nope", "low")] {
        let r = e
            .call(
                "agent.set_option",
                json!({"id": a.id, "key": key, "value": value}),
            )
            .await;
        assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()), "{key}");
    }
    let sets: Vec<_> = e
        .log()
        .into_iter()
        .filter(|m| {
            m["method"] == "session/set_config_option" && m["params"]["configId"] == "effort"
        })
        .map(|m| m["params"]["value"].clone())
        .collect();
    assert_eq!(sets, vec![json!("high"), json!("low")]);
    Ok(())
}

/// Probe on, with only `fake` installed; `extra_env` for the fake agent.
fn write_probe_config(home: &Path, extra_env: &str) -> anyhow::Result<()> {
    write_config_with(home, extra_env)?;
    let cfg = home.join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        toml.replacen("probe = false", "probe = true", 1)
            + "\n[agents.providers.claude]\ncommand = \"paseo-no-such-adapter\"\n\
               \n[agents.providers.codex]\ncommand = \"paseo-no-such-adapter\"\n",
    )?;
    Ok(())
}

fn fake_provider(list: &Value) -> Value {
    list.as_array()
        .and_then(|p| p.iter().find(|p| p["id"] == "fake"))
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn startup_probe_fills_the_catalog_in_a_temp_dir() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_probe_config(
        dir.path(),
        ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_INIT_DELAY_MS = \"1500\"",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    // `probe: false` answers from the cache at once.
    let t = std::time::Instant::now();
    let p = fake_provider(&e.call("provider.list", json!({"probe": false})).await?);
    assert!(t.elapsed() < Duration::from_secs(1));
    assert_eq!(p["models"].as_array().map(Vec::len).unwrap_or(0), 0, "{p}");
    // The probe started with the daemon.
    let mut models = 0;
    for _ in 0..200 {
        let p = fake_provider(&e.call("provider.list", json!({"probe": false})).await?);
        models = p["models"].as_array().map_or(0, Vec::len);
        if models > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(models, 2);
    let news: Vec<Value> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/new")
        .collect();
    assert_eq!(news.len(), 1);
    // In an empty temp dir, not the Paseo home, removed afterwards.
    let cwd = PathBuf::from(news[0]["params"]["cwd"].as_str().unwrap_or_default());
    assert!(!cwd.starts_with(e.dir.path()), "{cwd:?}");
    assert!(
        cwd.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("paseo-probe-")),
        "{cwd:?}"
    );
    until("probe dir removed", || !cwd.exists()).await?;
    // Cached: probing again starts nothing.
    e.call("provider.list", Value::Null).await?;
    let news = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/new")
        .count();
    assert_eq!(news, 1);
    Ok(())
}

/// A host that already saved a model list for each of `ids`, whose CLI is
/// `<home>/<id>.sh` (run by `sh`, see [`install_cli`]).
#[cfg(unix)]
async fn boot_saved(ids: &[&str], cli: &str) -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    write_config(&home)?;
    let db = Db::open_in_memory()?;
    let ctx = boot(&home, db.clone()).await?;
    let saved: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    db.call(move |c| {
        for id in saved {
            c.execute(
                "INSERT INTO provider_cache (provider, json) VALUES (?1, ?2)",
                [
                    id,
                    json!({"models": [{"id": "gone", "name": "Gone"}, {"id": "m1", "name": "Old"}],
                           "modes": [{"id": "default", "name": "Default"}]})
                    .to_string(),
                ],
            )?;
        }
        Ok(())
    })
    .await?;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;

    let mut config = "[agents]\nprobe = true\n".to_string();
    for id in ["claude", "codex", "fake"] {
        if !ids.contains(&id) {
            config += &format!("[agents.providers.{id}]\ncommand = \"paseo-no-such-adapter\"\n");
            continue;
        }
        install_cli(&home, id, cli)?;
        config += &format!(
            "[agents.providers.{id}]\ncommand = \"/bin/sh\"\nargs = [{:?}]\n\
             env = {{ CLAUDE_CONFIG_DIR = {home:?}, CODEX_HOME = {home:?} }}\n",
            home.join(format!("{id}.sh"))
        );
    }
    std::fs::write(home.join("config.toml"), config)?;
    let ctx = boot(&home, db).await?;
    Ok(Env { dir, ctx })
}

/// Installs provider `id`'s CLI: `body`, a shell script that sees the fake
/// agent as `$FAKE`. The agent logs to `<id>.log` and takes its second model's
/// name from the file `models`.
#[cfg(unix)]
fn install_cli(home: &Path, id: &str, body: &str) -> anyhow::Result<()> {
    let script = format!(
        "export FAKE={:?} FAKE_ACP_LOG={:?} FAKE_ACP_CONFIG_MODELS=1 FAKE_ACP_MODEL_FILE={:?}\n{body}\n",
        env!("CARGO_BIN_EXE_paseo-fake-acp"),
        home.join(format!("{id}.log")),
        home.join("models"),
    );
    // Renamed into place: a probe never reads half a script.
    let next = home.join(format!("{id}.next"));
    std::fs::write(&next, script)?;
    Ok(std::fs::rename(next, home.join(format!("{id}.sh")))?)
}

/// A saved list goes stale: every provider's is read again once per run.
#[cfg(unix)]
#[tokio::test]
async fn startup_refreshes_saved_catalogs_of_every_provider() -> anyhow::Result<()> {
    let ids = ["claude", "codex", "fake"];
    let e = boot_saved(&ids, "exec \"$FAKE\"").await?;
    for id in ids {
        // `gone` left the list and `m2` joined it.
        e.until_models(id, ["m1", "m2"]).await?;
    }
    for id in ids {
        e.models(id, json!({})).await?;
        assert_eq!(e.sessions(id), 1, "{id}");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_saved_catalog_is_served_while_its_probe_runs() -> anyhow::Result<()> {
    let gated = "FAKE_ACP_INIT_GATE=\"$FAKE_ACP_MODEL_FILE.go\" exec \"$FAKE\"";
    let e = boot_saved(&["fake"], gated).await?;
    // The probe cannot answer before the gate opens, so this read did not wait for it.
    let read = tokio::time::timeout(Duration::from_secs(30), e.models("fake", json!({})));
    assert_eq!(read.await??, ["gone", "m1"]);
    std::fs::write(e.dir.path().join("models.go"), "")?;
    e.until_models("fake", ["m1", "m2"]).await
}

/// Upgrading a provider's CLI while the daemon runs: the next read probes
/// again, reads that share the change share the probe, and an unchanged CLI is
/// left alone.
#[cfg(unix)]
#[tokio::test]
async fn a_changed_cli_is_probed_again() -> anyhow::Result<()> {
    let e = boot_saved(&["claude", "fake"], "exec \"$FAKE\"").await?;
    for id in ["claude", "fake"] {
        e.until_models(id, ["m1", "m2"]).await?;
    }
    std::fs::write(e.dir.path().join("models"), "m3")?;
    e.models("fake", json!({})).await?;
    assert_eq!((e.sessions("claude"), e.sessions("fake")), (1, 1));

    install_cli(e.dir.path(), "fake", "exec \"$FAKE\" # 2")?;
    let reads = (0..5).map(|_| e.models("fake", json!({})));
    futures::future::try_join_all(reads).await?;
    e.until_models("fake", ["m1", "m3"]).await?;
    e.models("fake", json!({})).await?;
    assert_eq!((e.sessions("claude"), e.sessions("fake")), (1, 2));
    Ok(())
}

/// The workspace catalogs of a changed CLI go with it: the folder shows the
/// host catalog until its own probe answers, and nothing waits.
#[cfg(unix)]
#[tokio::test]
async fn a_changed_cli_outdates_its_workspace_catalogs() -> anyhow::Result<()> {
    let e = boot_saved(&["fake"], "exec \"$FAKE\"").await?;
    e.until_models("fake", ["m1", "m2"]).await?;
    let agent = e.create(None).await?;
    let list = |params: Value| {
        let (ctx, caller) = (e.ctx.clone(), agent_caller(&e, &agent.id));
        async move {
            let list = ctx
                .call_local(caller, "provider.list", params, None, None)
                .await?;
            anyhow::Ok(fake_provider(&list)["models"][1]["id"].clone())
        }
    };
    assert_eq!(list(json!({})).await?, "m2");
    std::fs::write(e.dir.path().join("models"), "m3")?;
    assert_eq!(list(json!({})).await?, "m2");

    let slow = "FAKE_ACP_INIT_DELAY_MS=2000 exec \"$FAKE\"";
    install_cli(e.dir.path(), "fake", slow)?;
    let before = e.sessions("fake");
    let started = std::time::Instant::now();
    assert_eq!(list(json!({})).await?, "m2");
    assert!(started.elapsed() < Duration::from_millis(1500), "waited");
    // The host's probe and the folder's.
    until("both probes", || e.sessions("fake") == before + 2).await?;
    for _ in 0..200 {
        if list(json!({"probe": false})).await? == "m3" {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("the workspace kept the old CLI's models")
}

/// A probe that fails keeps the saved list, and reads do not start it over at
/// once. A fixed CLI is a changed one.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_refresh_keeps_the_saved_catalog() -> anyhow::Result<()> {
    let e = boot_saved(&["fake"], "echo run >> \"$FAKE_ACP_LOG\"; exit 1").await?;
    let log = e.dir.path().join("fake.log");
    let runs = || std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
    until("the probe ran", || runs() == 1).await?;
    for _ in 0..10 {
        assert_eq!(e.models("fake", json!({})).await?, ["gone", "m1"]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(runs(), 1);

    install_cli(e.dir.path(), "fake", "exec \"$FAKE\"")?;
    e.models("fake", json!({})).await?;
    e.until_models("fake", ["m1", "m2"]).await
}

/// The CLI changes while its old version is still being probed: the new
/// version's probe does not wait for the old one, and the old answer is dropped.
#[cfg(unix)]
#[tokio::test]
async fn an_older_probe_never_replaces_a_newer_catalog() -> anyhow::Result<()> {
    let old = "export FAKE_ACP_MODEL_FILE=\"$FAKE_ACP_MODEL_FILE.old\"\n\
               FAKE_ACP_INIT_GATE=\"$FAKE_ACP_MODEL_FILE.go\" exec \"$FAKE\"";
    let e = boot_saved(&["fake"], old).await?;
    let log = e.dir.path().join("fake.log");
    let has = |what: &str| std::fs::read_to_string(&log).is_ok_and(|log| log.contains(what));
    until("the old probe runs", || has("\"initialize\"")).await?;
    std::fs::write(e.dir.path().join("models"), "new")?;
    std::fs::write(e.dir.path().join("models.old"), "old")?;
    install_cli(e.dir.path(), "fake", "exec \"$FAKE\"")?;
    e.models("fake", json!({})).await?;
    e.until_models("fake", ["m1", "new"]).await?;
    assert_eq!(e.sessions("fake"), 1, "the old probe answered first");
    std::fs::write(e.dir.path().join("models.old.go"), "")?;
    until("the old probe answered", || e.sessions("fake") == 2).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.models("fake", json!({})).await?, ["m1", "new"]);
    assert_eq!(e.sessions("fake"), 2);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_kills_a_running_probe() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_probe_config(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"60000\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let probe_pid = || {
        let db = ctx.db.clone();
        async move {
            db.call(|c| {
                Ok(c.query_row(
                    "SELECT pid FROM agent_processes WHERE agent_id='probe:fake'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .ok())
            })
            .await
        }
    };
    let mut pid = None;
    for _ in 0..200 {
        pid = probe_pid().await?;
        if pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let pid = pid.ok_or_else(|| anyhow::anyhow!("probe never started"))?;
    assert!(alive(pid));
    ctx.cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), paseo_agents::shutdown(&ctx)).await?;
    until("probe killed", || !alive(pid)).await?;
    assert_eq!(probe_pid().await?, None);
    Ok(())
}

#[tokio::test]
async fn options_survive_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_CONFIG_MODELS = \"1\"")?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx: ctx1 };
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, ctx: ctx1 } = e;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx: ctx2 };
    let list = e.call("agent.options.list", json!({"id": a.id})).await?;
    assert!(
        list["options"].as_array().is_some_and(|o| !o.is_empty()),
        "{list}"
    );
    // Known while no process runs: checked, and stored by option id.
    let set = |key: &str, value: &str| {
        e.call(
            "agent.set_option",
            json!({"id": a.id, "key": key, "value": value}),
        )
    };
    let r = set("bogus", "x").await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    let r = set("effort", "extreme").await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    set("thought_level", "high").await?;
    set("effort", "low").await?;
    let sets_before = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/set_config_option")
        .count();
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    let efforts: Vec<Value> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/set_config_option")
        .skip(sets_before)
        .filter(|m| m["params"]["configId"] == "effort")
        .map(|m| m["params"]["value"].clone())
        .collect();
    assert_eq!(efforts, vec![json!("low")]);
    Ok(())
}

#[tokio::test]
async fn trusted_project_mcp_servers_reach_the_session() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".paseo"))?;
    std::fs::write(
        repo.join(".paseo/config.toml"),
        "[mcp.db]\ncommand = \"db-mcp\"\nargs = [\"--ro\"]\nenv = { TOKEN = \"x\" }\n",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let servers = |e: &Env| -> Vec<Value> {
        e.log()
            .iter()
            .filter(|m| m["method"] == "session/new")
            .map(|m| m["params"]["mcpServers"].clone())
            .collect()
    };
    // Untrusted: dropped.
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let first = servers(&e);
    assert_eq!(first.len(), 1);
    assert!(
        !first[0]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["name"] == "db"),
        "{first:?}"
    );
    e.call("daemon.mcp_injection.set", json!({"enabled": false}))
        .await?;
    paseo_core::project_config::set_trust(&e.ctx, &repo, false).await?;
    let b = e.create(Some("hi")).await?;
    e.wait(&b.id).await?;
    let second = servers(&e);
    assert!(
        second[1]
            .as_array()
            .into_iter()
            .flatten()
            .all(|s| s["name"] != "paseo"),
        "{second:?}"
    );
    let db = second[1]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["name"] == "db")
        .cloned()
        .unwrap_or_default();
    assert_eq!(db["command"], "db-mcp", "{second:?}");
    assert_eq!(db["args"], json!(["--ro"]));
    assert_eq!(db["env"], json!([{"name": "TOKEN", "value": "x"}]));
    Ok(())
}

/// An adapter without `mcpCapabilities.http` gets no HTTP MCP servers: not
/// Paseo's, not the project's `url` ones. Its stdio servers still go, and the
/// agent runs.
#[tokio::test]
async fn adapter_without_http_mcp_gets_only_stdio_servers() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_NO_HTTP_MCP = \"1\"")?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".paseo"))?;
    std::fs::write(
        repo.join(".paseo/config.toml"),
        "[mcp.db]\ncommand = \"db-mcp\"\n\n[mcp.web]\nurl = \"http://127.0.0.1:1/mcp\"\n",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    paseo_core::project_config::set_trust(&ctx, &repo, false).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hi")).await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let servers: Vec<Value> = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/new")
        .map(|m| m["params"]["mcpServers"].clone())
        .collect();
    assert_eq!(
        servers,
        vec![json!([{"name": "db", "command": "db-mcp", "args": [], "env": []}])]
    );
    Ok(())
}

/// A provider whose adapter is not installed: the turn fails with
/// `unavailable` (the agent is `error`), and `agent.import` is refused with it.
#[tokio::test]
async fn missing_adapter_is_unavailable() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let mut toml = std::fs::read_to_string(dir.path().join("config.toml"))?;
    let missing = dir.path().join("no-such-acp");
    toml.push_str(&format!(
        "\n[agents.providers.ghost]\ncommand = {:?}\n",
        missing.to_string_lossy()
    ));
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "ghost", "prompt": "hi"}),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    let items = e.items(&a.id).await?;
    let errors = of_kind(&items, TimelineKind::Error);
    assert_eq!(errors.len(), 1, "{items:?}");
    assert_eq!(errors[0].data["code"], "unavailable");
    let msg = errors[0].data["message"].as_str().unwrap_or_default();
    assert!(msg.contains("provider ghost is not installed"), "{msg}");
    assert!(msg.contains("no-such-acp"), "{msg}");

    let err = e
        .call(
            "agent.import",
            json!({"provider": "ghost", "session_id": "s1", "workspace_id": WS}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    Ok(())
}

#[tokio::test]
async fn mode_set_as_an_option_survives_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(
        dir.path(),
        ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_MODE_OPTION = \"1\"",
    )?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx: ctx1 };
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let set: Agent = serde_json::from_value(
        e.call(
            "agent.set_option",
            json!({"id": a.id, "key": "mode", "value": "plan"}),
        )
        .await?,
    )?;
    assert_eq!(set.mode.as_deref(), Some("plan"));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, ctx: ctx1 } = e;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let e = Env { dir, ctx: ctx2 };
    let sets_before = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/set_mode")
        .count();
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("plan"));
    let modes: Vec<Value> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/set_mode")
        .skip(sets_before)
        .map(|m| m["params"]["modeId"].clone())
        .collect();
    assert_eq!(
        modes,
        vec![json!("plan")],
        "applied again on the new session"
    );
    Ok(())
}

#[tokio::test]
async fn side_chat_capability_follows_the_provider_without_an_adapter_restart() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    // A daemon whose `fake` provider has no side chats starts the session.
    let (ctx1, _) = boot_with(dir.path(), Db::open(&db_path)?, vec![]).await?;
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
    let done: Agent = serde_json::from_value(
        ctx1.call_local(phone(), "agent.wait", json!({"id": a.id}), None, None)
            .await?,
    )?;
    assert!(!done.capabilities.contains(&"btw".to_string()));
    let caps = done.capabilities.clone();
    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    let starts = |home: &Path| {
        read_log(home)
            .iter()
            .filter(|m| m["method"] == "initialize")
            .count()
    };
    let started = starts(dir.path());
    let get = |ctx: &Ctx| {
        let ctx = ctx.clone();
        let id = a.id.clone();
        async move {
            let v = ctx
                .call_local(phone(), "agent.get", json!({"id": id}), None, None)
                .await?;
            anyhow::Ok(serde_json::from_value::<Agent>(v)?)
        }
    };

    // The next daemon's provider has them: the agent lists `btw` before its adapter starts,
    // the rest of its capabilities unchanged.
    let sides = Arc::new(FakeSides::default());
    let (ctx2, _) = boot_with(
        dir.path(),
        Db::open(&db_path)?,
        vec![Arc::new(SidePlugin(sides))],
    )
    .await?;
    let mut agents_sub = ctx2
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let listed = agents_sub
        .snapshot
        .take()
        .and_then(|s| s.as_array().and_then(|l| l.first().cloned()))
        .unwrap_or_default();
    assert!(
        listed["capabilities"]
            .as_array()
            .is_some_and(|c| c.contains(&json!("btw"))),
        "{listed}"
    );
    let back = get(&ctx2).await?;
    let mut want = caps.clone();
    want.push("btw".into());
    assert_eq!(back.capabilities, want);
    assert_eq!(starts(dir.path()), started, "an adapter started");
    ctx2.cancel.cancel();
    paseo_agents::shutdown(&ctx2).await;
    drop(ctx2);

    // And without them again, it no longer lists `btw`.
    let (ctx3, _) = boot_with(dir.path(), Db::open(&db_path)?, vec![]).await?;
    assert_eq!(get(&ctx3).await?.capabilities, caps);
    assert_eq!(starts(dir.path()), started, "an adapter started");
    ctx3.cancel.cancel();
    paseo_agents::shutdown(&ctx3).await;
    Ok(())
}
