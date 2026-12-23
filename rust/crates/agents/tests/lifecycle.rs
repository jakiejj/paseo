//! Agent lifecycle against a scripted ACP agent (`tests/fixtures/fake_acp.rs`),
//! through the registry on a real `Ctx`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, SubEvent};
use paseo_protocol::types::{
    Agent, AgentStatus, AttentionKind, TimelineItem, TimelineKind, Workspace, WorkspaceKind,
};
use serde_json::{Value, json};

#[cfg(unix)]
#[path = "lifecycle/holder_process.rs"]
mod holder_process;
#[path = "lifecycle/subscriptions.rs"]
mod subscriptions;

const WS: &str = "wks_1";

struct FakeWorkspaces(PathBuf);

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        // `wks_3` is in another project. `wks_4` lives in `<home>/repo4` and
        // reads as archived while `<home>/repo4.archived` exists.
        let project_id = match id {
            WS | "wks_2" | "wks_4" => "prj_1",
            "wks_3" => "prj_2",
            _ => return Err(ApiError::not_found(format!("no workspace {id}"))),
        };
        let (path, archived) = match (id, self.0.parent()) {
            ("wks_4", Some(home)) => (home.join("repo4"), home.join("repo4.archived").exists()),
            _ => (self.0.clone(), false),
        };
        Ok(Workspace {
            id: id.into(),
            project_id: project_id.into(),
            kind: WorkspaceKind::Main,
            path: path.to_string_lossy().into_owned(),
            title: "repo".into(),
            jj: None,
            bookmark: None,
            populate: None,
            caches: Vec::new(),
            archived,
            local_checkout: None,
            created_by_daemon: false,
            created_at: 0,
            auto_archive_on_merge: false,
            favorite: false,
            last_opened_at: None,
            archived_at: None,
            background: false,
            hidden: false,
            origin: None,
        })
    }
    async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported("not in tests"))
    }
}

struct Env {
    dir: tempfile::TempDir,
    ctx: Ctx,
}

fn phone() -> Caller {
    Caller::client("phone")
}

fn write_config(home: &Path) -> anyhow::Result<()> {
    write_config_with(home, "")
}

/// `extra_env`: more `KEY = "value"` pairs for the fake agent's env. The
/// catalog probe is off: it would start the built-in adapters.
fn write_config_with(home: &Path, extra_env: &str) -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let log = home.join("acp.log");
    std::fs::create_dir_all(home.join("repo"))?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n\n[agents.providers.fake]\ncommand = {bin:?}\nname = \"Fake\"\nenv = {{ FAKE_ACP_LOG = {:?}{extra_env} }}\n",
            log.to_string_lossy()
        ),
    )?;
    Ok(())
}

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

/// A home whose `antigravity` provider runs the fake ACP agent, with `env` (TOML inline-table
/// entries) added.
fn antigravity_home(env: &str) -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.antigravity]\ncommand = {bin:?}\nargs = [\"acp\"]\nenv = {{ {env} }}\n"
        ),
    )?;
    Ok(dir)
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
        ("claude", "claude-agent-acp"),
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
        let adapter = if provider == "claude" && cfg!(bundled_claude_worker) {
            "claude-agent-sdk"
        } else {
            adapter
        };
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

/// Import an Antigravity session (agy has no transcripts to check), giving up after 10s.
async fn import_antigravity(ctx: &Ctx) -> anyhow::Result<Value> {
    let caller = phone();
    let import = call_as(
        ctx,
        &caller,
        "agent.import",
        json!({"provider": "antigravity", "session_id": "agy-saved", "workspace_id": WS}),
    );
    match tokio::time::timeout(Duration::from_secs(10), import).await {
        Ok(r) => Ok(r?),
        Err(_) => anyhow::bail!("import still waiting for the load replay after 10s"),
    }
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

async fn boot(home: &Path, db: Db) -> anyhow::Result<Ctx> {
    Ok(boot_watching(home, db).await?.0)
}

/// [`boot`], with a subscription to `ctx.events` taken before `start`, so
/// events from restart recovery are seen.
async fn boot_watching(
    home: &Path,
    db: Db,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    boot_with(home, db, vec![]).await
}

/// [`boot`] on a host where the user has turned on no provider: a plugin's provider is off.
async fn boot_defaults(home: &Path, db: Db) -> anyhow::Result<Ctx> {
    Ok(boot_inner(home, db, vec![], false).await?.0)
}

/// [`boot_watching`] with more provider plugins. Every plugin's provider is turned on, as the
/// user does before using one.
async fn boot_with(
    home: &Path,
    db: Db,
    plugins: Vec<Arc<dyn paseo_plugin::ProviderPlugin>>,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    boot_inner(home, db, plugins, true).await
}

async fn boot_inner(
    home: &Path,
    db: Db,
    plugins: Vec<Arc<dyn paseo_plugin::ProviderPlugin>>,
    enable_plugins: bool,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    let config = Config::load(home)?;
    let ctx = Ctx::with_db(config, db)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces(home.join("repo")));
    ctx.services.put(ws);
    // What `paseo_plugins::init` stores: the built-in Antigravity provider.
    let mut all = vec![paseo_plugins::builtin::antigravity::provider()];
    all.extend(plugins);
    let plugin_ids: serde_json::Map<String, Value> = all
        .iter()
        .map(|p| (p.id().to_string(), Value::Bool(true)))
        .collect();
    ctx.services
        .put(Arc::new(paseo_plugin::ProviderPlugins(all)));
    let mut reg = ctx.new_registry();
    // What the daemon registers beside the runtime: the host's profiles.
    paseo_agents::register_profiles(&ctx, &mut reg)?;
    paseo_agents::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    if enable_plugins {
        ctx.call_local(
            phone(),
            "provider.settings.set_enabled",
            json!({ "providers": plugin_ids }),
            None,
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    }
    // What the daemon starts: agent attention reaches its table through the
    // agent events.
    paseo_core::attention::start_projection(&ctx);
    let events = ctx.events.subscribe();
    paseo_agents::start(&ctx).await?;
    Ok((ctx, events))
}

async fn env() -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    Ok(Env { dir, ctx })
}

impl Env {
    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.ctx
            .call_local(phone(), method, params, None, None)
            .await
    }

    async fn create(&self, prompt: Option<&str>) -> anyhow::Result<Agent> {
        let mut p = json!({"workspace_id": WS, "provider": "fake"});
        if let Some(t) = prompt {
            p["prompt"] = json!(t);
        }
        Ok(serde_json::from_value(self.call("agent.create", p).await?)?)
    }

    async fn wait(&self, id: &str) -> anyhow::Result<Agent> {
        Ok(serde_json::from_value(
            self.call("agent.wait", json!({"id": id, "timeout_ms": 10_000}))
                .await?,
        )?)
    }

    async fn items(&self, id: &str) -> anyhow::Result<Vec<TimelineItem>> {
        Ok(serde_json::from_value(
            self.call("agent.timeline.get", json!({"id": id})).await?,
        )?)
    }

    fn log(&self) -> Vec<Value> {
        read_log(self.dir.path())
    }
}

fn read_log(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("acp.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn of_kind(items: &[TimelineItem], kind: TimelineKind) -> Vec<&TimelineItem> {
    items.iter().filter(|i| i.kind == kind).collect()
}

async fn until<F: Fn() -> bool>(what: &str, f: F) -> anyhow::Result<()> {
    for _ in 0..200 {
        if f() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("timed out waiting for {what}")
}

/// Once the daemon applied every attention change recorded so far.
async fn attention(ctx: &Ctx) -> anyhow::Result<Vec<(AttentionKind, String)>> {
    paseo_core::attention::settled(ctx).await?;
    Ok(paseo_core::attention::list(ctx)
        .await?
        .into_iter()
        .map(|a| (a.kind, a.target))
        .collect())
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
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::AgentFinished, a.id.clone()))
    );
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
    assert_eq!(paseo["url"], "http://127.0.0.1:6866/mcp");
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
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );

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

/// Creates an agent with `tool_policy` (and `parent`) that runs `prompt`.
async fn create_with_policy(
    e: &Env,
    prompt: &str,
    tool_policy: Value,
    parent: Option<&str>,
) -> ApiResult<Agent> {
    let mut p = json!({"workspace_id": WS, "provider": "fake", "prompt": prompt, "tool_policy": tool_policy});
    if let Some(parent) = parent {
        p["parent"] = json!(parent);
    }
    Ok(serde_json::from_value(e.call("agent.create", p).await?).unwrap())
}

/// The fake's replies to `session/request_permission` and `elicitation/create` requests.
fn permission_replies(e: &Env) -> Vec<Value> {
    e.log()
        .into_iter()
        .filter(|m| m.get("method").is_none() && m["result"].is_object())
        .map(|m| m["result"].clone())
        .filter(|r| r.get("outcome").is_some() || r.get("action").is_some())
        .collect()
}

/// TS "approves a preapproved %s without showing a prompt": the tool policy answers a request
/// it lists before anyone is asked; no permission item shows and the agent never blocks.
#[tokio::test]
async fn tool_policy_approves_a_preapproved_tool_unasked() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [{"kind": "mcp", "server":"paseo","tool":"speak"}]}),
        None,
    )
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "edited"
    );
    assert_eq!(
        permission_replies(&e),
        vec![json!({"outcome": {"outcome": "selected", "optionId": "allow"}})]
    );
    Ok(())
}

/// TS "leaves %s to a person by default": a request the policy does not list still asks.
#[tokio::test]
async fn tool_policy_leaves_unlisted_tools_to_a_person_by_default() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}]}),
        None,
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let pending = e.call("agent.permissions", json!({"id": a.id})).await?;
    assert_eq!(pending.as_array().map(Vec::len), Some(1));
    Ok(())
}

/// TS "denies %s the policy does not cover when unmatched is deny" and "denies with %s": the
/// refusal picks the reject option and carries the message; a question is declined.
#[tokio::test]
async fn tool_policy_denies_unmatched_requests_and_questions() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create_with_policy(
        &e,
        "permission",
        json!({"preapproved": [], "unmatched": "deny", "deny_message": "Skip it."}),
        None,
    )
    .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "skipped"
    );
    assert_eq!(
        permission_replies(&e),
        vec![
            json!({"outcome": {"outcome": "selected", "optionId": "reject"},
                    "_meta": {"paseo": {"denyMessage": "Skip it."}}})
        ]
    );

    e.call("agent.prompt", json!({"id": a.id, "text": "question"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    let answer = &permission_replies(&e)[1];
    assert_eq!(answer["action"], "decline");
    assert_eq!(answer["_meta"]["paseo"]["denyMessage"], "Skip it.");
    Ok(())
}

/// TS "a subagent of an agent that denies unmatched requests denies them too" and "a subagent
/// of an agent without a refusal still asks a person".
#[tokio::test]
async fn tool_policy_refusal_carries_over_to_subagents() -> anyhow::Result<()> {
    let e = env().await?;
    let root = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}], "unmatched": "deny", "deny_message": "Skip it."}),
        None,
    )
    .await?;
    e.wait(&root.id).await?;
    let child = create_with_policy(&e, "hello", Value::Null, Some(&root.id)).await?;
    e.wait(&child.id).await?;
    let grandchild = create_with_policy(
        &e,
        "speak permission",
        json!({"preapproved": [], "unmatched": "ask"}),
        Some(&child.id),
    )
    .await?;
    // Only the refusal is inherited; the parent's approvals are its own.
    assert_eq!(e.wait(&grandchild.id).await?.status, AgentStatus::Idle);
    let replies = permission_replies(&e);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["outcome"]["optionId"], "reject");
    assert_eq!(replies[0]["_meta"]["paseo"]["denyMessage"], "Skip it.");

    let asks = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "tool", "name": "mcp__paseo__speak"}]}),
        None,
    )
    .await?;
    e.wait(&asks.id).await?;
    let child = create_with_policy(&e, "speak permission", Value::Null, Some(&asks.id)).await?;
    assert_eq!(e.wait(&child.id).await?.status, AgentStatus::Blocked);
    Ok(())
}

#[tokio::test]
async fn tool_policy_survives_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&db)?).await?;
    let e = Env { dir, ctx };
    let a = create_with_policy(
        &e,
        "hello",
        json!({"preapproved":[], "unmatched":"deny"}),
        None,
    )
    .await?;
    e.wait(&a.id).await?;
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    let Env { dir, ctx } = e;
    drop(ctx);
    let ctx = boot(dir.path(), Db::open(&db)?).await?;
    let e = Env { dir, ctx };
    e.call("agent.prompt", json!({"id":a.id,"text":"permission"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(permission_replies(&e)[0]["outcome"]["optionId"], "reject");
    Ok(())
}

/// TS `validateToolPolicyServers`: an MCP approval names a server the agent's sessions get.
#[tokio::test]
async fn tool_policy_mcp_approvals_need_a_known_server() -> anyhow::Result<()> {
    let e = env().await?;
    let err = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "mcp", "server": "hub", "tool": "reply"}]}),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("requires MCP server 'hub'"), "{err:?}");
    let ok = create_with_policy(
        &e,
        "hello",
        json!({"preapproved": [{"kind": "mcp", "server": "paseo", "tool": "speak"}]}),
        None,
    )
    .await?;
    e.wait(&ok.id).await?;
    Ok(())
}

#[tokio::test]
async fn prompts_queue_behind_a_running_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    assert_eq!(r["queued"], true);
    assert_eq!(r["position"], 1);
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(users, vec![json!("slow please"), json!("second")]);
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 2);
    // The second prompt went out only after the first turn ended.
    let prompts: Vec<_> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "part0 part1 part2 part3 part4 "
    );
    Ok(())
}

fn queue_texts(q: &Value) -> Vec<String> {
    q.as_array()
        .into_iter()
        .flatten()
        .map(|p| p["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// TS #12571: a queued prompt that starts its turn shows in the timeline before it leaves
/// the queue, so the composer's queue row and the new user message swap in one frame
/// instead of the row vanishing first.
#[tokio::test]
async fn queued_prompt_shows_in_the_timeline_before_it_leaves_the_queue() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut changes = e.ctx.changes.listen();
    let mut events = e.ctx.events.subscribe();
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    assert_eq!(r["queued"], true);
    let drained = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = events.recv().await?;
            if ev.kind == "agent.queue"
                && ev.data["agent_id"] == a.id.as_str()
                && ev.data["prompts"] == json!([])
            {
                return anyhow::Ok(());
            }
        }
    })
    .await;
    assert!(matches!(drained, Ok(Ok(()))), "queue never drained");
    // Everything broadcast before the queue event is already buffered.
    let mut shown = false;
    while let Ok(c) = changes.try_recv() {
        let item = &c.delta["item"];
        shown |=
            c.key == a.id && item["kind"] == "user_message" && item["data"]["text"] == "second";
    }
    assert!(
        shown,
        "the queue dropped the row before its user message was written"
    );
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    Ok(())
}

/// An adapter that advertises the ACP steering extension gets `steer`:
/// `agent.steer` and `agent.queue.promote` inject into the running turn
/// instead of cancelling it; with no turn running, steering sends a prompt.
#[tokio::test]
async fn steering_injects_into_the_running_turn() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hang first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;

    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "nudge"}))
        .await?;
    assert_eq!(r, json!({"steered": true}));
    e.call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    let finish = e
        .call("agent.prompt", json!({"id": a.id, "text": "please finish"}))
        .await?;
    let tail = e
        .call("agent.prompt", json!({"id": a.id, "text": "tail"}))
        .await?;
    let r = e
        .call(
            "agent.queue.promote",
            json!({"id": a.id, "prompt": finish["prompt"]}),
        )
        .await?;
    assert_eq!(r["steered"], true);
    assert_eq!(r["cancelled"], false);
    assert_eq!(queue_texts(&r["queue"]), ["tail"]);
    assert_eq!(r["queue"][0]["id"], tail["prompt"]);

    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert!(done.capabilities.contains(&"steer".to_string()));
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| (i.data["text"].clone(), i.data["steered"] == true))
        .collect();
    assert_eq!(
        users,
        [
            (json!("hang first"), false),
            (json!("nudge"), true),
            (json!("second"), true),
            (json!("please finish"), true),
            (json!("tail"), false),
        ]
    );
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert!(
        ends.iter().all(|i| i.data["reason"] == "end_turn"),
        "{ends:?}"
    );
    let log = e.log();
    assert!(!log.iter().any(|m| m["method"] == "session/cancel"));
    let steers: Vec<_> = log
        .iter()
        .filter(|m| m["method"] == "_session/steering")
        .collect();
    assert_eq!(steers.len(), 2);
    assert_eq!(
        steers[1]["params"]["prompt"][0]["text"],
        "second\n\nplease finish"
    );
    assert_eq!(
        steers[0]["params"]["_meta"]["steering"]["idleBehavior"],
        "promptRequired"
    );
    assert_eq!(steers[0]["params"]["prompt"][0]["text"], "nudge");

    // Nothing runs: the text goes out as a prompt.
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "later"}))
        .await?;
    assert_eq!(r["steered"], false);
    assert_eq!(r["prompt"]["queued"], false);
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let last = of_kind(&items, TimelineKind::UserMessage)
        .last()
        .map(|i| i.data["text"].clone());
    assert_eq!(last, Some(json!("later")));
    Ok(())
}

/// Explicit interrupt skips steering even when available. Attachments
/// keep their place in the promoted group, and a command travels alone.
#[tokio::test]
async fn interrupt_promotes_fifo_through_the_first_command_boundary() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hang first")).await?;
    until("prompt sent", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut ids = Vec::new();
    for text in ["diagram", "describe it", "/help", "last"] {
        let mut params = json!({"id":a.id, "text":text});
        if text == "diagram" {
            params["images"] = json!([{"mime":"image/png", "base64":RED_PNG}]);
        }
        let receipt = e.call("agent.prompt", params).await?;
        ids.push(receipt["prompt"].clone());
    }
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("uploads"))?.count(),
        1
    );
    let result = e
        .call(
            "agent.queue.promote",
            json!({"id":a.id, "prompt":ids[3], "behavior":"interrupt"}),
        )
        .await?;
    assert_eq!(result["cancelled"], true);
    assert_eq!(result["steered"], false);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let log = e.log();
    assert!(!log.iter().any(|m| m["method"] == "_session/steering"));
    let prompts: Vec<_> = log
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| &m["params"]["prompt"])
        .collect();
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[1][0]["text"], "diagram");
    assert_eq!(prompts[1][1]["data"], RED_PNG);
    assert_eq!(prompts[1][2]["text"], "describe it");
    assert_eq!(prompts[2][0]["text"], "/help");
    assert_eq!(prompts[3][0]["text"], "last");
    let items = e.items(&a.id).await?;
    let users = of_kind(&items, TimelineKind::UserMessage);
    assert_recorded_image(&e, &users[1].data);
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("uploads"))?.count(),
        1
    );
    assert!(users[2].data.get("images").is_none());
    let delivered: Vec<_> = users
        .iter()
        .skip(1)
        .map(|item| item.data["prompt"].clone())
        .collect();
    assert_eq!(delivered, ids);
    Ok(())
}

#[tokio::test]
async fn queue_draft_reads_the_whole_user_prompt_without_withdrawing_it() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    let text = "🐾".repeat(250);
    let images = json!([{"mime": "image/png", "base64": RED_PNG}]);
    let row = e
        .call(
            "agent.prompt",
            json!({"id":a.id, "text":text, "images":images}),
        )
        .await?;
    let params = json!({"id":a.id, "prompt":row["prompt"]});
    let queue = e.call("agent.queue", json!({"id":a.id})).await?;
    assert_eq!(queue[0]["editable"], true);
    assert_ne!(queue[0]["text"], text);
    let draft = e.call("agent.queue.draft", params.clone()).await?;
    assert_eq!(draft["text"], text);
    assert_eq!(draft["images"], images);
    assert_eq!(e.call("agent.queue", json!({"id":a.id})).await?, queue);
    e.call("agent.queue.remove", params.clone()).await?;
    let stale = e.call("agent.queue.draft", params).await;
    assert_eq!(stale.err().map(|e| e.code), Some("not_found".into()));
    e.call("agent.cancel", json!({"id":a.id})).await?;
    Ok(())
}

/// Queued prompts are addressable: listed in order, removed, and promoted
/// (which cancels the running turn and keeps the rest of the queue).
#[tokio::test]
async fn queued_prompts_can_be_listed_removed_and_promoted() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.queue", json!({"id": a.id}), None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));

    let mut ids = vec![];
    for (n, t) in ["second", "third", "fourth"].iter().enumerate() {
        let r = e
            .call("agent.prompt", json!({"id": a.id, "text": t}))
            .await?;
        assert_eq!(r["queued"], true);
        assert_eq!(r["position"], n + 1);
        ids.push(r["prompt"].as_str().unwrap_or_default().to_string());
    }
    assert!(ids.iter().all(|i| i.starts_with("prm_")), "{ids:?}");
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue_texts(&q), ["second", "third", "fourth"]);
    assert_eq!(q[0]["id"], ids[0].as_str());
    assert_eq!(q[0]["sender"], "phone");
    assert_eq!(q[2]["position"], 3);

    // Agent tokens may read the queue but not reorder or drop it.
    let agent_caller = Caller::Agent {
        name: "x".into(),
        agent_id: "agt_x".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    for method in [
        "agent.queue.promote",
        "agent.queue.remove",
        "agent.queue.draft",
    ] {
        let denied = e
            .ctx
            .call_local(
                agent_caller.clone(),
                method,
                json!({"id": a.id, "prompt": ids[2]}),
                None,
                None,
            )
            .await;
        assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    }

    let r = e
        .call("agent.queue.remove", json!({"id": a.id, "prompt": ids[1]}))
        .await?;
    assert_eq!(queue_texts(&r["queue"]), ["second", "fourth"]);
    let missing = e
        .call("agent.queue.remove", json!({"id": a.id, "prompt": ids[1]}))
        .await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

    let r = e
        .call("agent.queue.promote", json!({"id": a.id, "prompt": ids[2]}))
        .await?;
    assert_eq!(r["cancelled"], true);
    assert_eq!(queue_texts(&r["queue"]), ["second", "fourth"]);

    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(
        users,
        [json!("hang first"), json!("second"), json!("fourth")]
    );
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].data["reason"], "cancelled");
    assert_eq!(ends[0].data["cancelled_by"], "phone");
    assert_eq!(ends[0].data["promoted"], ids[2].as_str());
    // Only the first turn was cancelled.
    assert_ne!(ends[1].data["reason"], "cancelled");
    let log = e.log();
    let last = log
        .iter()
        .rev()
        .find(|m| m["method"] == "session/prompt")
        .expect("promoted prompt sent");
    assert_eq!(last["params"]["prompt"][0]["text"], "second\n\nfourth");
    let cancels = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/cancel")
        .count();
    assert_eq!(cancels, 1);
    assert_eq!(e.call("agent.queue", json!({"id": a.id})).await?, json!([]));

    // The topic saw each change and ends empty.
    let mut last = Value::Null;
    while let Ok(Some(SubEvent::Delta { delta, .. })) =
        tokio::time::timeout(Duration::from_millis(200), sub.events.next()).await
    {
        last = delta;
    }
    assert_eq!(last, json!([]));
    Ok(())
}

/// Other crates queue prompts with a source label (thread mentions) through
/// the internal `agent.queue_prompt`; clients may not call it.
#[tokio::test]
async fn queue_prompt_labels_the_sender() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let params = json!({"id": a.id, "text": "from a thread", "sender": "thread:thr_1"});
    let denied = e.call("agent.queue_prompt", params.clone()).await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".to_string()));
    let r = e
        .ctx
        .call_local(Caller::Internal, "agent.queue_prompt", params, None, None)
        .await?;
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(q[0]["id"], r["prompt"]);
    assert_eq!(q[0]["sender"], "thread:thr_1");
    assert_ne!(q[0]["editable"], true);
    let denied = e
        .call(
            "agent.queue.draft",
            json!({"id":a.id, "prompt":r["prompt"]}),
        )
        .await;
    assert_eq!(denied.err().map(|err| err.code), Some("forbidden".into()));
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let last = of_kind(&items, TimelineKind::UserMessage)
        .last()
        .map(|i| i.data.clone())
        .unwrap_or_default();
    assert_eq!(last["text"], "from a thread");
    assert_eq!(last["sender"], "thread:thr_1");
    Ok(())
}

/// A change-request watch retries a digest with the same `op` after a
/// restart: the retry returns the first prompt id and queues nothing more.
#[tokio::test]
async fn queue_prompt_with_an_op_queues_once() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let queue = |op: &str| {
        e.ctx.call_local(
            Caller::Internal,
            "agent.queue_prompt",
            json!({
                "id": a.id,
                "text": "Checks passed on aaa.",
                "sender": "change-request:https://github.com/o/r/pull/1",
                "op": op,
            }),
            None,
            None,
        )
    };
    let first = queue("change-request-digest:d1:a").await?;
    let again = queue("change-request-digest:d1:a").await?;
    assert_eq!(first["prompt"], again["prompt"]);
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(q.as_array().map(Vec::len), Some(1), "{q}");
    assert_ne!(q[0]["editable"], true);
    Ok(())
}

#[tokio::test]
async fn consecutive_thread_notifications_share_one_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let permissions = e.call("agent.permissions", json!({"id": a.id})).await?;

    for (sender, text) in [
        ("thread:thr_1", "first update"),
        ("thread:thr_1", "second update"),
        ("phone", "direct prompt"),
        ("thread:thr_1", "third update"),
        ("thread:thr_2", "another thread"),
    ] {
        if sender == "phone" {
            let result = e
                .call("agent.prompt", json!({"id": a.id, "text": text}))
                .await?;
            assert_eq!(result["queued"], true);
        } else {
            let thread_id = sender.strip_prefix("thread:").expect("thread sender");
            let origin = paseo_core::origin::MessageOrigin::source("thread", thread_id);
            paseo_core::origin::scope(
                Some(origin),
                e.ctx.call_local(
                    Caller::Internal,
                    "agent.queue_prompt",
                    json!({"id": a.id, "text": text, "sender": sender}),
                    None,
                    None,
                ),
            )
            .await?;
        }
    }
    assert_eq!(
        queue_texts(&e.call("agent.queue", json!({"id": a.id})).await?),
        [
            "first update",
            "second update",
            "direct prompt",
            "third update",
            "another thread"
        ]
    );

    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": permissions[0]["request_id"], "option_id": "allow"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);

    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .into_iter()
        .map(|i| (&i.data["sender"], &i.data["text"]))
        .collect();
    assert_eq!(
        users,
        [
            (&json!("phone"), &json!("needs permission")),
            (
                &json!("thread:thr_1"),
                &json!("first update\n\nsecond update")
            ),
            (&json!("phone"), &json!("direct prompt")),
            (&json!("thread:thr_1"), &json!("third update")),
            (&json!("thread:thr_2"), &json!("another thread")),
        ]
    );
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 5);
    assert_eq!(e.call("agent.queue", json!({"id": a.id})).await?, json!([]));
    Ok(())
}

#[tokio::test]
async fn promoting_one_thread_notification_keeps_the_next_separate() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    until("prompt sent", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;

    let mut prompts = Vec::new();
    for text in ["first update", "second update"] {
        let result = e
            .ctx
            .call_local(
                Caller::Internal,
                "agent.queue_prompt",
                json!({"id": a.id, "text": text, "sender": "thread:thr_1"}),
                None,
                None,
            )
            .await?;
        prompts.push(result["prompt"].clone());
    }

    let promoted = e
        .call(
            "agent.queue.promote",
            json!({"id": a.id, "prompt": prompts[0]}),
        )
        .await?;
    assert_eq!(promoted["cancelled"], true);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);

    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .into_iter()
        .map(|i| &i.data["text"])
        .collect();
    assert_eq!(
        users,
        [
            &json!("hang first"),
            &json!("first update"),
            &json!("second update")
        ]
    );
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 3);
    Ok(())
}

#[tokio::test]
async fn reaction_without_text_only_stores_the_chip() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = &of_kind(&items, TimelineKind::AssistantMessage)[0].id;
    let anchor = json!({"quote": "part0", "occurrence": 0});
    let r = e
        .call(
            "agent.reaction.add",
            json!({
                "id": a.id, "item": reply, "emoji":"🤔", "anchor":anchor
            }),
        )
        .await?;
    assert!(r.get("prompt").is_none());
    assert_eq!(r["item"]["data"]["reactions"][0]["anchor"], anchor);
    let items = e.items(&a.id).await?;
    assert_eq!(of_kind(&items, TimelineKind::UserMessage).len(), 1);
    Ok(())
}

/// `agent.reaction.add` stores the emoji on the reply it answers, so every
/// device sees the chip and a reload keeps it, and sends the quote reply as a
/// prompt: sent at once when the agent is idle, queued behind a running turn
/// (never steered in).
#[tokio::test]
async fn reactions_are_stored_on_the_reply_and_send_the_quote() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.timeline", json!({"id": a.id}), None)
        .await?;

    let r = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": reply, "emoji": "👍", "text": "> part0\n\n👍"}),
        )
        .await?;
    assert_eq!(r["prompt"]["queued"], false);
    assert_eq!(r["item"]["data"]["reactions"][0]["emoji"], "👍");
    assert_eq!(r["item"]["data"]["reactions"][0]["by"], "phone");
    // The chip reaches subscribers as an upsert of the same item.
    let delta = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sub.events.next().await {
            if let SubEvent::Delta { delta, .. } = ev
                && delta["item"]["data"]["reactions"][0]["emoji"] == "👍"
            {
                return Some(delta);
            }
        }
        None
    })
    .await?;
    assert!(delta.is_some());
    e.wait(&a.id).await?;

    // A second emoji adds a chip; the same emoji again does not.
    e.call(
        "agent.reaction.add",
        json!({"id": a.id, "item": reply, "emoji": "❓", "text": "> part0\n\n❓"}),
    )
    .await?;
    e.wait(&a.id).await?;
    e.call(
        "agent.reaction.add",
        json!({"id": a.id, "item": reply, "emoji": "👍", "text": "> part0\n\n👍"}),
    )
    .await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let emojis: Vec<_> = of_kind(&items, TimelineKind::AssistantMessage)[0].data["reactions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["emoji"].clone())
        .collect();
    assert_eq!(emojis, vec![json!("👍"), json!("❓")]);
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(users.len(), 4);
    assert_eq!(users[1], "> part0\n\n👍");

    // Only a finished reply takes a reaction.
    let user = of_kind(&items, TimelineKind::UserMessage)[0].id.clone();
    let err = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": user, "emoji": "👍", "text": "x"}),
        )
        .await;
    assert_eq!(err.err().map(|e| e.code), Some("bad_request".into()));
    let err = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": "itm_nope", "emoji": "👍", "text": "x"}),
        )
        .await;
    assert_eq!(err.err().map(|e| e.code), Some("not_found".into()));
    Ok(())
}

/// A reaction on a quoted span is a chip of its own: the same emoji on another
/// span or occurrence adds one, the same emoji on the same span does not, and
/// the anchor is stored with the chip.
#[tokio::test]
async fn anchored_reactions_keep_their_quote() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    let react = |emoji: &str, quote: &str, occurrence: u32| {
        json!({
            "id": a.id, "item": reply, "emoji": emoji, "text": format!("> {quote}\n\n{emoji}"),
            "anchor": {"quote": quote, "occurrence": occurrence},
        })
    };
    e.call("agent.reaction.add", react("👎", "part0", 0))
        .await?;
    e.wait(&a.id).await?;
    e.call("agent.reaction.add", react("👎", "part0", 1))
        .await?;
    e.wait(&a.id).await?;
    e.call("agent.reaction.add", react("👎", "part0", 0))
        .await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let chips = of_kind(&items, TimelineKind::AssistantMessage)[0].data["reactions"].clone();
    assert_eq!(
        chips,
        json!([
            {"emoji": "👎", "by": "phone", "at": chips[0]["at"], "anchor": {"quote": "part0", "occurrence": 0}},
            {"emoji": "👎", "by": "phone", "at": chips[1]["at"], "anchor": {"quote": "part0", "occurrence": 1}},
        ])
    );

    let err = e.call("agent.reaction.add", react("👎", "   ", 0)).await;
    assert_eq!(err.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

#[tokio::test]
async fn a_reaction_during_a_turn_is_queued_not_steered() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hello")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let reply = of_kind(&items, TimelineKind::AssistantMessage)[0]
        .id
        .clone();
    e.call("agent.prompt", json!({"id": a.id, "text": "slow please"}))
        .await?;
    let r = e
        .call(
            "agent.reaction.add",
            json!({"id": a.id, "item": reply, "emoji": "🤔", "text": "> part0\n\n🤔"}),
        )
        .await?;
    assert_eq!(r["prompt"]["queued"], true);
    assert_eq!(r["item"]["data"]["reactions"][0]["emoji"], "🤔");
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    assert!(
        of_kind(&items, TimelineKind::UserMessage)
            .iter()
            .any(|i| i.data["text"] == "> part0\n\n🤔" && i.data["steered"].is_null())
    );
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
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::AgentError, a.id.clone()))
    );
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
    // Daemon goes down mid-turn.
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    let (ctx2, mut events) = boot_watching(dir.path(), Db::open(&db_path)?).await?;
    let call = |m: &'static str, p: Value| {
        let ctx = ctx2.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    // Recovery leaves the saved session idle until a prompt needs it.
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
    // The interrupted turn is ended, after a note saying why.
    assert_eq!(items[n - 2].kind, TimelineKind::System);
    assert_eq!(items[n - 1].kind, TimelineKind::TurnEnd);
    assert_eq!(items[n - 1].data["reason"], "interrupted");
    assert!(items.iter().all(|i| i.done));
    // No automatic reprompt (agents.resume_on_startup is off).
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(prompts(), 2);
    assert!(loads().is_empty());
    // Nothing resumes the turn, so the agent asks for attention.
    assert!(
        attention(&ctx2)
            .await?
            .contains(&(AttentionKind::AgentError, a.id.clone()))
    );
    // And says so on `ctx.events`, which the notifier pushes from.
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

    // The next prompt loads the saved session once.
    call("agent.prompt", json!({"id": a.id, "text": "after restart"})).await?;
    let done: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert_eq!(loads().len(), 1);
    assert_eq!(loads()[0]["params"]["sessionId"], session);
    assert_eq!(prompts(), 3);
    // The replayed history was not duplicated into the timeline.
    let items: Vec<TimelineItem> =
        serde_json::from_value(call("agent.timeline.get", json!({"id": a.id})).await?)?;
    assert!(!items.iter().any(|i| i.data["text"] == "earlier answer"));
    assert!(items.len() > before);
    ctx2.cancel.cancel();
    Ok(())
}

/// TS delivery.ts holds waiting rows across a reboot. Send now releases
/// the prefix through its target. A non-command direct prompt runs alone
/// before releasing the rest.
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

/// An idle agent's async question is not a restart candidate, but its
/// request died with the old provider connection: restart closes it and
/// clears its attention item.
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
    // The turn was resumed, so there is nothing to pick up.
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

    // A slow adapter start, so the cancel lands while the agent is starting.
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
    // Stop before the adapter starts opens no session at all.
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

/// TS restart-recovery: four sessions start at a time. An agent waiting its turn is taken over by a
/// new prompt or Stop at once, a command leaves it its resume, and a daemon that stops first
/// leaves it for the next start.
#[tokio::test]
async fn restart_resumes_four_agents_at_a_time() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    // `fake` agents hold the slots; `fake2` agents wait behind them.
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

    // Stop: the agent is idle at once, and no session starts for it.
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

    // A prompt replaces the resume; a command runs before it.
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
    // So does Send now, with what was already queued.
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

    // The agents that never got a slot are still interrupted.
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

fn last_texts(home: &Path, log: &str) -> Vec<String> {
    std::fs::read_to_string(home.join(log))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| {
            m["params"]["prompt"]
                .as_array()
                .and_then(|b| b.last())
                .and_then(|b| b["text"].as_str())
                .map(str::to_owned)
        })
        .collect()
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

#[tokio::test]
async fn deleted_agent_stays_deleted_under_concurrent_get() -> anyhow::Result<()> {
    let e = env().await?;
    for _ in 0..20 {
        let a = e.create(None).await?;
        e.call("agent.archive", json!({"id": a.id})).await?;
        let id = a.id.clone();
        let poke = async {
            for _ in 0..50 {
                if e.call("agent.get", json!({"id": id})).await.is_ok() {
                    let _ = e
                        .call("agent.rename", json!({"id": id, "title": "back"}))
                        .await;
                }
                tokio::task::yield_now().await;
            }
        };
        let (del, ()) = tokio::join!(e.call("agent.delete", json!({"id": a.id})), poke);
        del?;
        let gone = e.call("agent.get", json!({"id": a.id})).await;
        assert_eq!(gone.err().map(|e| e.code), Some("not_found".into()));
        let list = e.call("agent.list", json!({"archived": true})).await?;
        assert!(!list.to_string().contains(&a.id), "{list}");
    }
    Ok(())
}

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
        .args(["--exact", "paseo_env_is_stripped", "--nocapture"])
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

#[tokio::test]
async fn archive_scoping_and_unsupported() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;

    // The fake advertises no steering without `FAKE_ACP_STEERING`, and no
    // background tasks.
    for m in ["agent.steer", "agent.tasks", "agent.task.stop"] {
        let r = e.call(m, json!({"id": a.id, "text": "x"})).await;
        assert_eq!(r.err().map(|e| e.code), Some("unsupported".into()), "{m}");
    }
    // This adapter reports no config options.
    let r = e
        .call(
            "agent.set_option",
            json!({"id": a.id, "key": "thought_level", "value": "high"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("unsupported".into()));
    let r = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "nope"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    let r = e
        .call(
            "agent.create",
            json!({"workspace_id": "wks_missing", "provider": "fake"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("not_found".into()));

    // Agents are scoped to their workspace plus their children's; children
    // get the caller, host-qualified, as parent.
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let child: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me.clone(),
                "agent.create",
                json!({"provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(child.workspace_id, a.workspace_id);
    let a_ref = format!("{}/{}", e.ctx.host_id, a.id);
    assert_eq!(child.parent.as_deref(), Some(a_ref.as_str()));
    // Neither a client nor a caller on a different host has a local workspace to inherit.
    let remote = Caller::Agent {
        name: "remote".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: "another-host".into(),
        account_id: None,
        grants: None,
    };
    for result in [
        e.call("agent.create", json!({"provider": "fake"})).await,
        e.ctx
            .call_local(
                remote,
                "agent.create",
                json!({"provider": "fake"}),
                None,
                None,
            )
            .await,
    ] {
        assert_eq!(
            result.expect_err("invalid workspace request").code,
            "bad_request"
        );
    }
    // Any workspace: the child brings it into the caller's scope.
    let far: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me.clone(),
                "agent.create",
                json!({"workspace_id": "wks_2", "provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(far.workspace_id, "wks_2");
    assert_eq!(far.parent.as_deref(), Some(a_ref.as_str()));
    e.ctx
        .call_local(me.clone(), "agent.get", json!({"id": far.id}), None, None)
        .await?;
    let other = Caller::Agent {
        name: "o".into(),
        agent_id: "agt_o".into(),
        workspace_id: "wks_2".into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    // Known agents are readable across workspaces. Discovery remains scoped.
    e.ctx
        .call_local(other.clone(), "agent.get", json!({"id": a.id}), None, None)
        .await?;
    let r = e
        .ctx
        .call_local(
            other.clone(),
            "agent.list",
            json!({"workspace_id": WS}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    let listed = e
        .ctx
        .call_local(other, "agent.list", json!({}), None, None)
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert_eq!(listed[0]["id"], json!(far.id));
    let listed = e
        .ctx
        .call_local(me.clone(), "agent.list", json!({}), None, None)
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(3));
    let listed = e
        .ctx
        .call_local(
            me,
            "agent.list",
            json!({"workspace_id": "wks_2"}),
            None,
            None,
        )
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(1));

    let archived: Agent =
        serde_json::from_value(e.call("agent.archive", json!({"id": a.id})).await?)?;
    assert!(archived.archived);
    let time = serde_json::to_value(&archived)?["archived_at"].clone();
    assert!(time.is_number());
    let renamed = e
        .call("agent.rename", json!({"id":a.id,"title":"After archive"}))
        .await?;
    assert_eq!(renamed["archived_at"], time);
    assert_eq!(archived.status, AgentStatus::Closed);
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "more"}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    let tokens = e.ctx.auth.list().await?;
    assert!(
        tokens
            .iter()
            .filter(|t| t.agent_id.as_deref() == Some(a.id.as_str()))
            .all(|t| t.revoked_at.is_some())
    );
    // The same-workspace child went with it; the one in wks_2 did not.
    let live = e.call("agent.list", json!({"archived": false})).await?;
    assert_eq!(live.as_array().map(Vec::len), Some(1));
    assert_eq!(live[0]["id"], json!(far.id));
    assert!(
        live[0]["parent"].is_null(),
        "a cross-workspace child must become a root"
    );
    let child: Agent = serde_json::from_value(e.call("agent.get", json!({"id": child.id})).await?)?;
    assert!(child.archived);

    let back: Agent =
        serde_json::from_value(e.call("agent.unarchive", json!({"id": a.id})).await?)?;
    assert!(serde_json::to_value(&back)?["archived_at"].is_null());
    assert_eq!(back.status, AgentStatus::Idle);
    e.call("agent.prompt", json!({"id": a.id, "text": "more"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

/// The user may prompt any agent, children included, and a child the user
/// has open in a tab is detached, not archived, with its parent.
#[tokio::test]
async fn children_take_user_prompts_and_open_tabs_survive_parent_archive() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let mut kids = vec![];
    for _ in 0..2 {
        let kid: Agent = serde_json::from_value(
            e.ctx
                .call_local(
                    me.clone(),
                    "agent.create",
                    json!({"workspace_id": WS, "provider": "fake"}),
                    None,
                    None,
                )
                .await?,
        )?;
        kids.push(kid);
    }
    let (open, closed) = (&kids[0], &kids[1]);

    // A client prompts a child it did not create.
    e.call(
        "agent.prompt",
        json!({"id": open.id, "text": "hi from the user"}),
    )
    .await?;
    assert_eq!(e.wait(&open.id).await?.status, AgentStatus::Idle);

    // Open-tab marks are per client and idempotent; closing one clears it.
    for client in ["c1", "c1", "c2"] {
        e.call(
            "agent.tab.set",
            json!({"id": open.id, "client": client, "open": true}),
        )
        .await?;
    }
    let got: Agent = serde_json::from_value(
        e.call(
            "agent.tab.set",
            json!({"id": open.id, "client": "c2", "open": false}),
        )
        .await?,
    )?;
    assert_eq!(got.open_tabs, vec!["c1".to_string()]);
    e.call(
        "agent.tab.set",
        json!({"id": closed.id, "client": "c1", "open": true}),
    )
    .await?;
    e.call(
        "agent.tab.set",
        json!({"id": closed.id, "client": "c1", "open": false}),
    )
    .await?;
    // Agents do not mark tabs.
    let r = e
        .ctx
        .call_local(
            me,
            "agent.tab.set",
            json!({"id": open.id, "client": "x", "open": true}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));

    e.call("agent.archive", json!({"id": a.id})).await?;
    let kept: Agent = serde_json::from_value(e.call("agent.get", json!({"id": open.id})).await?)?;
    assert!(!kept.archived);
    assert_eq!(kept.parent, None);
    assert!(kept.open_tabs.is_empty());
    let gone: Agent = serde_json::from_value(e.call("agent.get", json!({"id": closed.id})).await?)?;
    assert!(gone.archived);
    Ok(())
}

/// `agent.unarchive` refuses while the agent's workspace is archived or its
/// directory is gone, and works again once both are back.
#[tokio::test]
async fn unarchive_needs_a_live_workspace_directory() -> anyhow::Result<()> {
    let e = env().await?;
    let home = e.dir.path().to_path_buf();
    let repo4 = home.join("repo4");
    let marker = home.join("repo4.archived");
    std::fs::create_dir_all(&repo4)?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": "wks_4", "provider": "fake"}),
        )
        .await?,
    )?;
    e.wait(&a.id).await?;
    e.call("agent.archive", json!({"id": a.id})).await?;

    std::fs::write(&marker, "")?;
    let r = e.call("agent.unarchive", json!({"id": a.id})).await;
    let err = r.expect_err("unarchive into an archived workspace");
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("archived"), "{}", err.message);

    std::fs::remove_file(&marker)?;
    std::fs::remove_dir_all(&repo4)?;
    let r = e.call("agent.unarchive", json!({"id": a.id})).await;
    let err = r.expect_err("unarchive into a removed directory");
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("no longer exists"), "{}", err.message);
    let still: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert!(still.archived);

    std::fs::create_dir_all(&repo4)?;
    let back: Agent =
        serde_json::from_value(e.call("agent.unarchive", json!({"id": a.id})).await?)?;
    assert!(!back.archived);
    Ok(())
}

// ----- real adapters -----
//
// Ignored: they spend real quota. Each runs five short turns: a plain one, one
// that needs a permission, one cancelled mid-turn, one with an image, and one
// after a daemon restart (resumed with `session/load`).

/// A user message's `uploaded_images`: one uploaded file under the home's `uploads`
/// holding [`RED_PNG`], named as the TS daemon names an inline image.
fn assert_recorded_image(e: &Env, data: &Value) {
    use base64::Engine;
    assert_eq!(data["images"], 1);
    let images = &data["uploaded_images"];
    let images = images
        .as_array()
        .expect("images is a list of uploaded files");
    assert_eq!(images.len(), 1, "{images:?}");
    let image = &images[0];
    assert_eq!(image["fileName"], "image.png");
    assert_eq!(image["mimeType"], "image/png");
    let id = image["id"].as_str().unwrap_or_default();
    assert!(id.starts_with("upload_"), "{id}");
    let path = std::path::PathBuf::from(image["path"].as_str().unwrap_or_default());
    assert_eq!(
        path,
        e.ctx.config.home.join("uploads").join(id).join("image.png")
    );
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(RED_PNG)
        .expect("png");
    assert_eq!(image["size"], bytes.len());
    assert_eq!(std::fs::read(&path).expect("saved image"), bytes);
}

/// A 16x16 solid red PNG.
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=";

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

#[tokio::test]
async fn archive_cascades_to_grandchildren() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let as_agent = |id: &str| Caller::Agent {
        name: "agent".into(),
        agent_id: id.into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let mut parent = a.id.clone();
    let mut kids = vec![];
    for _ in 0..2 {
        let kid: Agent = serde_json::from_value(
            e.ctx
                .call_local(
                    as_agent(&parent),
                    "agent.create",
                    json!({"workspace_id": WS, "provider": "fake"}),
                    None,
                    None,
                )
                .await?,
        )?;
        parent = kid.id.clone();
        kids.push(kid.id);
    }
    // An unrelated agent in the same workspace is left alone.
    let bystander = e.create(None).await?;
    e.call("agent.archive", json!({"id": a.id})).await?;
    for id in &kids {
        let k: Agent = serde_json::from_value(e.call("agent.get", json!({"id": id})).await?)?;
        assert!(k.archived, "{id}");
    }
    let b: Agent = serde_json::from_value(e.call("agent.get", json!({"id": bystander.id})).await?)?;
    assert!(!b.archived);
    Ok(())
}

/// `agent` owns `workspace`, as `created_by` in `paseo-workspaces` would say.
struct Grant(&'static str, &'static str);

#[async_trait]
impl paseo_core::scope::ScopeProvider for Grant {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        agent == self.0 && workspace_id == self.1
    }
}

/// Another cluster host that knows one agent, `hst_other/agt_far`.
struct FarHost;

#[async_trait]
impl paseo_core::Router for FarHost {
    async fn call(
        &self,
        host: &str,
        _caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if host != "hst_other" || method != "agent.get" || params["id"] != "agt_far" {
            return Err(ApiError::not_found("nothing there"));
        }
        Ok(
            json!({"id": "agt_far", "workspace_id": "wks_elsewhere", "provider": "fake",
            "title": "far", "status": "idle", "mode": "default", "capabilities": [],
            "archived": false, "created_at": 0, "updated_at": 0}),
        )
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        Err(ApiError::unsupported("not in tests"))
    }
    fn cluster_id(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn remote_agent_scope_follows_its_children() -> anyhow::Result<()> {
    let e = env().await?;
    let unknown = Caller::Agent {
        name: "remote".into(),
        agent_id: "agt_gone".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_other".into(),
        account_id: None,
        grants: None,
    };
    // Its mode cannot be checked without the host: refused.
    let r = e
        .ctx
        .call_local(
            unknown,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    e.ctx.set_router(Arc::new(FarHost));
    let remote = Caller::Agent {
        name: "remote".into(),
        agent_id: "agt_far".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_other".into(),
        account_id: None,
        grants: None,
    };
    // Only into a workspace already in its scope, such as one it created.
    let r = e
        .ctx
        .call_local(
            remote.clone(),
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    e.ctx
        .scopes
        .add(Arc::new(Grant("hst_other/agt_far", "wks_2")));
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                remote.clone(),
                "agent.create",
                json!({"workspace_id": "wks_2", "provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.parent.as_deref(), Some("hst_other/agt_far"));
    assert_eq!(
        kid.mode.as_deref(),
        Some("default"),
        "inherited over the cluster"
    );
    e.ctx
        .call_local(
            remote.clone(),
            "agent.get",
            json!({"id": kid.id}),
            None,
            None,
        )
        .await?;
    // A local agent with the same id is someone else.
    let local_namesake = Caller::Agent {
        name: "namesake".into(),
        agent_id: "agt_far".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let r = e
        .ctx
        .call_local(
            local_namesake,
            "agent.rename",
            json!({"id": kid.id, "title": "x"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    // A remote caller may not pick a more permissive mode for the child, or one the provider
    // does not describe.
    let r = e
        .ctx
        .call_local(
            remote,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake", "mode": "plan"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// Another cluster host with one agent, `hst_mid/agt_mid`, whose parent is
/// `parent` (an agent on the host under test).
struct MidHost {
    parent: String,
    /// Its provider and mode.
    runs: Mutex<(&'static str, &'static str)>,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl paseo_core::Router for MidHost {
    async fn call(
        &self,
        host: &str,
        _caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ApiError::unavailable("host hst_mid is not reachable"));
        }
        if host != "hst_mid" || method != "agent.get" || params["id"] != "agt_mid" {
            return Err(ApiError::not_found("nothing there"));
        }
        let (provider, mode) = *paseo_core::lock(&self.runs);
        Ok(
            json!({"id": "agt_mid", "workspace_id": "wks_elsewhere", "provider": provider,
            "title": "mid", "status": "idle", "mode": mode, "capabilities": [],
            "archived": false, "created_at": 0, "updated_at": 0, "parent": self.parent}),
        )
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        Err(ApiError::unsupported("not in tests"))
    }
    fn cluster_id(&self) -> Option<String> {
        None
    }
}

/// A started B on another host and B started C back here: A may drive C and
/// sees C's workspace, a sibling of A may not.
#[tokio::test]
async fn descendants_count_through_a_remote_parent() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let sibling = e.create(None).await?;
    let router = Arc::new(MidHost {
        parent: format!("{}/{}", e.ctx.host_id, a.id),
        runs: Mutex::new(("fake", "default")),
        down: false.into(),
    });
    e.ctx.set_router(router.clone());
    e.ctx
        .scopes
        .add(Arc::new(Grant("hst_mid/agt_mid", "wks_2")));
    let mid = Caller::Agent {
        name: "mid".into(),
        agent_id: "agt_mid".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_mid".into(),
        account_id: None,
        grants: None,
    };
    let c: Agent = serde_json::from_value(
        call_as(
            &e.ctx,
            &mid,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake"}),
        )
        .await?,
    )?;
    assert_eq!(c.parent.as_deref(), Some("hst_mid/agt_mid"));
    let me = as_agent(&e.ctx, &a);
    // C's workspace is in A's scope through the remote hop.
    call_as(&e.ctx, &me, "agent.get", json!({"id": c.id})).await?;
    call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": c.id, "title": "grandkid"}),
    )
    .await?;
    let forbidden = Some("forbidden".to_string());
    let them = as_agent(&e.ctx, &sibling);
    // Reading is open to every agent; changing is not.
    call_as(&e.ctx, &them, "agent.get", json!({"id": c.id})).await?;
    let r = call_as(
        &e.ctx,
        &them,
        "agent.rename",
        json!({"id": c.id, "title": "x"}),
    )
    .await;
    assert_eq!(r.err().map(|e| e.code), forbidden);
    // An unreachable middle host ends the chain: refused, not an error.
    router.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": c.id, "title": "y"}),
    )
    .await;
    assert_eq!(r.err().map(|e| e.code), forbidden);
    Ok(())
}

/// [`write_config`]'s `fake` provider, which describes no modes, next to Claude and Antigravity,
/// whose plugins do. All three run the fake adapter, with modes `default` and `plan`.
fn write_config_with_tiers(home: &Path) -> anyhow::Result<()> {
    write_config(home)?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut config = std::fs::read_to_string(home.join("config.toml"))?;
    for id in ["claude", "antigravity"] {
        config.push_str(&format!(
            "\n[agents.providers.{id}]\ncommand = {bin:?}\nargs = [\"acp\"]\n"
        ));
    }
    std::fs::write(home.join("config.toml"), config)?;
    Ok(())
}

/// TS `resolveAndValidateCreateAgentMode` and `checkModeCeiling`, for the children an agent
/// starts on any provider. TS leaves a child's mode to the harness; RS holds it to the caller's.
#[tokio::test]
async fn a_child_gets_no_more_than_its_parents_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let start = |caller: Caller, params: Value| {
        let ctx = ctx.clone();
        async move {
            let mut p = json!({"workspace_id": WS});
            for (key, value) in params.as_object().into_iter().flatten() {
                p[key] = value.clone();
            }
            call_as(&ctx, &caller, "agent.create", p).await
        }
    };
    let parent = |provider: &'static str, mode: Value| {
        let start = &start;
        let ctx = &ctx;
        async move {
            let p = json!({"provider": provider, "mode": mode});
            let agent: Agent = serde_json::from_value(start(phone(), p).await?)?;
            anyhow::Ok(as_agent(ctx, &agent))
        }
    };

    // Clients choose freely, from the modes there are. Without one it is the provider's
    // default, or its unattended mode where nobody watches.
    for (params, mode) in [
        (json!({"provider": "claude"}), Value::Null),
        (json!({"provider": "claude", "mode": " "}), Value::Null),
        (
            json!({"provider": "claude", "mode": "bypassPermissions"}),
            json!("bypassPermissions"),
        ),
        (
            json!({"provider": "claude", "unattended": true}),
            json!("bypassPermissions"),
        ),
        (
            json!({"provider": "antigravity", "unattended": true}),
            json!("full-access"),
        ),
        (
            json!({"provider": "claude", "unattended": true, "mode": "plan"}),
            json!("plan"),
        ),
        // Its plugin declares no unattended mode.
        (json!({"provider": "fake", "unattended": true}), Value::Null),
    ] {
        let made = start(phone(), params.clone()).await?;
        assert_eq!(made["mode"], mode, "{params}");
    }
    let bad = start(phone(), json!({"provider": "claude", "mode": "nope"})).await;
    assert!(bad.is_err_and(|e| e.code == "bad_request" && e.message.contains("Available modes")));

    let asks = parent("claude", json!("default")).await?;
    let plans = parent("claude", json!("plan")).await?;
    let edits = parent("claude", json!("acceptEdits")).await?;
    let never_asks = parent("antigravity", json!("full-access")).await?;
    let unclassified = parent("fake", json!("default")).await?;
    for (caller, params, mode) in [
        // The same provider: the caller's own mode, or a stricter one.
        (&asks, json!({"provider": "claude"}), "default"),
        (
            &asks,
            json!({"provider": "claude", "unattended": true}),
            "default",
        ),
        (&asks, json!({"provider": "claude", "mode": "plan"}), "plan"),
        (
            &unclassified,
            json!({"provider": "fake", "mode": "default"}),
            "default",
        ),
        // Another provider: up to the caller's tier.
        (
            &asks,
            json!({"provider": "antigravity", "mode": "default"}),
            "default",
        ),
        (
            &edits,
            json!({"provider": "antigravity", "mode": "accept-edits"}),
            "accept-edits",
        ),
        // An unattended caller's child is unattended too, unless it names a mode.
        (
            &never_asks,
            json!({"provider": "claude"}),
            "bypassPermissions",
        ),
        (
            &never_asks,
            json!({"provider": "claude", "mode": "plan"}),
            "plan",
        ),
        (
            &never_asks,
            json!({"provider": "fake", "mode": "plan"}),
            "plan",
        ),
    ] {
        let made = start(caller.clone(), params.clone()).await?;
        assert_eq!(made["mode"], mode, "{params}");
    }
    for (caller, params, code) in [
        // An unattended mode, by name or through `unattended`.
        (
            &asks,
            json!({"provider": "claude", "mode": "bypassPermissions"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "antigravity", "mode": "full-access"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "antigravity", "unattended": true}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "claude", "mode": "bypassPermissions", "detached": true}),
            "forbidden",
        ),
        // A more permissive tier.
        (
            &plans,
            json!({"provider": "claude", "mode": "default"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "claude", "mode": "acceptEdits"}),
            "forbidden",
        ),
        (
            &edits,
            json!({"provider": "antigravity", "mode": "auto"}),
            "forbidden",
        ),
        // A mode the provider does not describe, on either side.
        (
            &asks,
            json!({"provider": "fake", "mode": "plan"}),
            "forbidden",
        ),
        (
            &unclassified,
            json!({"provider": "fake", "mode": "plan"}),
            "forbidden",
        ),
        (
            &unclassified,
            json!({"provider": "claude", "mode": "plan"}),
            "forbidden",
        ),
        // Nothing to inherit on another provider.
        (&asks, json!({"provider": "antigravity"}), "bad_request"),
        (&asks, json!({"provider": "fake"}), "bad_request"),
    ] {
        let refused = start(caller.clone(), params.clone()).await;
        assert_eq!(
            refused.err().map(|e| e.code).as_deref(),
            Some(code),
            "{params}"
        );
    }
    ctx.cancel.cancel();
    Ok(())
}

/// The same rules through a fork, and for a caller that lives on another host.
#[tokio::test]
async fn forks_and_remote_callers_keep_the_mode_ceiling() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let made = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "claude", "mode": "default"}),
    )
    .await?;
    let agent: Agent = serde_json::from_value(made)?;
    let me = as_agent(&ctx, &agent);
    let fork = |mode: &'static str| {
        let p = json!({"id": agent.id, "provider": "antigravity", "agent_mode": mode});
        let (ctx, me) = (&ctx, &me);
        async move { call_as(ctx, me, "agent.fork", p).await }
    };
    assert_eq!(fork("plan").await?["mode"], "plan");
    let refused = fork("full-access").await;
    assert_eq!(refused.err().map(|e| e.code), Some("forbidden".into()));

    ctx.scopes.add(Arc::new(Grant("hst_mid/agt_mid", "wks_2")));
    let mid = Caller::Agent {
        name: "mid".into(),
        agent_id: "agt_mid".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_mid".into(),
        account_id: None,
        grants: None,
    };
    let router = Arc::new(MidHost {
        parent: String::new(),
        runs: Mutex::new(("claude", "default")),
        down: false.into(),
    });
    ctx.set_router(router.clone());
    for (runs, ok) in [
        (("claude", "default"), false),
        (("antigravity", "full-access"), true),
    ] {
        *paseo_core::lock(&router.runs) = runs;
        let child = call_as(
            &ctx,
            &mid,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "claude", "mode": "bypassPermissions"}),
        )
        .await;
        assert_eq!(child.is_ok(), ok, "{runs:?} {child:?}");
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn agent_prompts_arrive_in_an_envelope() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me,
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "do <this> & that"}),
                None,
                None,
            )
            .await?,
    )?;
    e.wait(&kid.id).await?;
    let texts: Vec<String> = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| m["params"]["prompt"][0]["text"].as_str().map(String::from))
        .collect();
    assert_eq!(texts[0], "hi");
    let wrapped = &texts[1];
    assert!(
        wrapped.starts_with("<paseo-system version=\"1\" kind=\"agent-message\""),
        "{wrapped}"
    );
    assert!(wrapped.contains(&format!("source-agent-id=\"{}\"", a.id)));
    assert!(wrapped.contains("do &lt;this&gt; &amp; that"), "{wrapped}");
    assert!(wrapped.ends_with("</paseo-system>"));
    // The timeline keeps what the agent wrote.
    let items = e.items(&kid.id).await?;
    assert_eq!(items[0].data["text"], "do <this> & that");
    Ok(())
}

#[tokio::test]
async fn timeline_get_without_after_is_the_tail() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let all = e.items(&a.id).await?;
    let tail: Vec<TimelineItem> = serde_json::from_value(
        e.call("agent.timeline.get", json!({"id": a.id, "limit": 2}))
            .await?,
    )?;
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[1].index, all[all.len() - 1].index);
    assert_eq!(tail[0].index, all[all.len() - 2].index);
    Ok(())
}

#[tokio::test]
async fn status_is_starting_until_the_adapter_is_up() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"400\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let call = |m: &'static str, p: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let a: Agent = serde_json::from_value(
        call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hello"}),
        )
        .await?,
    )?;
    let home = dir.path().to_path_buf();
    until("initialize sent", || {
        read_log(&home).iter().any(|m| m["method"] == "initialize")
    })
    .await?;
    let got: Agent = serde_json::from_value(call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(got.status, AgentStatus::Starting);
    let done: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(done.status, AgentStatus::Idle);

    // With the adapter already up, a prompt is Running at once.
    call("agent.prompt", json!({"id": a.id, "text": "hang"})).await?;
    let got: Agent = serde_json::from_value(call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(got.status, AgentStatus::Running);
    call("agent.cancel", json!({"id": a.id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn archive_during_start_wins() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"400\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let a: Agent = serde_json::from_value(
        ctx.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hello"}),
            None,
            None,
        )
        .await?,
    )?;
    let home = dir.path().to_path_buf();
    until("initialize sent", || {
        read_log(&home).iter().any(|m| m["method"] == "initialize")
    })
    .await?;
    ctx.call_local(phone(), "agent.archive", json!({"id": a.id}), None, None)
        .await?;
    // Let the handshake finish; it must not bring the agent back.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let back: Agent = serde_json::from_value(
        ctx.call_local(phone(), "agent.get", json!({"id": a.id}), None, None)
            .await?,
    )?;
    assert!(back.archived);
    assert_eq!(back.status, AgentStatus::Closed);
    assert!(
        !read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    );
    let tokens = ctx.auth.list().await?;
    assert!(
        tokens
            .iter()
            .filter(|t| t.agent_id.as_deref() == Some(a.id.as_str()))
            .all(|t| t.revoked_at.is_some())
    );
    ctx.cancel.cancel();
    Ok(())
}

/// `(rows, bytes)` the change log holds for an agent's timeline.
async fn change_log_size(ctx: &Ctx, agent_id: &str) -> anyhow::Result<(i64, i64)> {
    let id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(delta)), 0) FROM changes WHERE topic='agent.timeline' AND key=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
}

#[tokio::test]
async fn long_stream_keeps_the_change_log_linear() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("long")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let msg = of_kind(&items, TimelineKind::AssistantMessage);
    assert_eq!(msg.len(), 1);
    let text_len = msg[0].data["text"].as_str().unwrap_or_default().len() as i64;
    assert_eq!(text_len, 300_000);
    let (rows, bytes) = change_log_size(&e.ctx, &a.id).await?;
    eprintln!("long stream: {rows} change rows, {bytes} bytes for {text_len} bytes of text");
    // Compaction keeps one version per item: the log holds the user message,
    // the reply and the turn end, and about the reply's size in bytes.
    assert_eq!(rows as usize, items.len(), "one change row per item");
    assert!(
        bytes < text_len * 12 / 10,
        "{bytes} bytes logged for {text_len} bytes of text"
    );
    Ok(())
}

#[tokio::test]
async fn long_stream_sends_appends_linear_in_the_text() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.timeline", json!({"id": a.id}), None)
        .await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "long"}))
        .await?;
    // Apply deltas the way a client does: upsert replaces, append extends.
    let mut texts: HashMap<String, String> = HashMap::new();
    let (mut bytes, mut appends, mut upserts) = (0usize, 0usize, 0usize);
    let mut done = false;
    while !done {
        let ev = tokio::time::timeout(Duration::from_secs(20), sub.events.next()).await?;
        let Some(SubEvent::Delta { delta, .. }) = ev else {
            anyhow::bail!("stream ended before the turn end");
        };
        bytes += serde_json::to_string(&delta)?.len();
        match delta["op"].as_str() {
            Some("append") => {
                appends += 1;
                let id = delta["id"].as_str().unwrap_or_default();
                let cur = texts.get_mut(id).expect("append before upsert");
                assert_eq!(
                    cur.encode_utf16().count() as u64,
                    delta["offset"].as_u64().unwrap_or(u64::MAX),
                    "append offset"
                );
                cur.push_str(delta["text"].as_str().unwrap_or_default());
            }
            Some("upsert") => {
                upserts += 1;
                let item = &delta["item"];
                if let Some(t) = item["data"]["text"].as_str() {
                    let id = item["id"].as_str().unwrap_or_default();
                    texts.insert(id.to_string(), t.to_string());
                }
                done = item["kind"] == "turn_end";
            }
            other => anyhow::bail!("unexpected op {other:?}"),
        }
    }
    let items = e.items(&a.id).await?;
    let msg = &of_kind(&items, TimelineKind::AssistantMessage)[0];
    let text = msg.data["text"].as_str().unwrap_or_default();
    assert_eq!(text.len(), 300_000);
    assert_eq!(texts.get(&msg.id).map(String::as_str), Some(text));
    eprintln!("long stream: {bytes} bytes in {appends} appends and {upserts} upserts");
    assert!(appends > 10, "{appends} appends");
    // The streamed suffixes plus the final full item: about twice the text.
    assert!(
        bytes < text.len() * 25 / 10,
        "{bytes} bytes sent for {} bytes of text",
        text.len()
    );
    Ok(())
}

fn revs(rows: &Value) -> Vec<u64> {
    rows.as_array()
        .into_iter()
        .flatten()
        .map(|r| r["rev"].as_u64().unwrap_or(0))
        .collect()
}

#[tokio::test]
async fn timeline_page_does_not_decode_the_older_probe() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let id = a.id.clone();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE timeline_items SET kind='unknown_future_kind' WHERE agent_id=?1 AND idx=0",
                [id],
            )?;
            Ok(())
        })
        .await?;
    let page = e
        .call(
            "agent.timeline.page",
            json!({"id": a.id, "before": 2, "limit": 1}),
        )
        .await?;
    assert_eq!(page["items"][0]["index"], 1);
    assert_eq!(page["has_more"], true);
    assert!(
        e.call(
            "agent.timeline.page",
            json!({"id": a.id, "before": 1, "limit": 1})
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn timeline_pages_back_in_order() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    let all = e.call("agent.timeline.get", json!({"id": a.id})).await?;
    let all_ids: Vec<Value> = all
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["id"].clone())
        .collect();
    assert!(all_ids.len() > 6, "{all}");
    // Every row carries a rev, and every rev is distinct.
    let mut r = revs(&all);
    assert!(r.iter().all(|&r| r > 0), "{all}");
    r.sort();
    r.dedup();
    assert_eq!(r.len(), all_ids.len());

    let mut before: Option<u64> = None;
    let mut paged: Vec<Value> = vec![];
    loop {
        let mut p = json!({"id": a.id, "limit": 3});
        if let Some(b) = before {
            p["before"] = json!(b);
        }
        let page = e.call("agent.timeline.page", p).await?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        assert!(!items.is_empty() && items.len() <= 3, "{page}");
        before = items[0]["index"].as_u64();
        let mut ids: Vec<Value> = items.iter().map(|i| i["id"].clone()).collect();
        ids.append(&mut paged);
        paged = ids;
        if page["has_more"] != true {
            break;
        }
    }
    assert_eq!(paged, all_ids);
    Ok(())
}

#[tokio::test]
async fn timeline_resumes_from_a_rev_across_restarts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
        )
        .await?,
    )?;
    call_as(&ctx1, &phone(), "agent.wait", json!({"id": a.id})).await?;
    let first = call_as(&ctx1, &phone(), "agent.timeline.get", json!({"id": a.id})).await?;
    let seen = revs(&first).into_iter().max().unwrap_or(0);
    assert!(seen > 0);
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    // Nothing changed yet: a resume from the last rev is empty.
    let sub = ctx2
        .subscribe_local(
            phone(),
            "agent.timeline",
            json!({"id": a.id, "since_rev": seen}),
            None,
        )
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));
    drop(sub);

    call_as(
        &ctx2,
        &phone(),
        "agent.prompt",
        json!({"id": a.id, "text": "again"}),
    )
    .await?;
    call_as(&ctx2, &phone(), "agent.wait", json!({"id": a.id})).await?;
    let sub = ctx2
        .subscribe_local(
            phone(),
            "agent.timeline",
            json!({"id": a.id, "since_rev": seen}),
            None,
        )
        .await?;
    let snap = sub.snapshot.unwrap_or_default();
    let fresh = revs(&snap);
    // Revs continue after the restart; only the new turn comes back.
    assert!(
        !fresh.is_empty() && fresh.iter().all(|&r| r > seen),
        "{snap}"
    );
    let first_ids: Vec<&Value> = first
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| &i["id"])
        .collect();
    assert!(
        snap.as_array()
            .into_iter()
            .flatten()
            .all(|i| !first_ids.contains(&&i["id"])),
        "{snap}"
    );
    assert!(
        snap.as_array()
            .into_iter()
            .flatten()
            .any(|i| i["kind"] == "user_message" && i["data"]["text"] == "again"),
        "{snap}"
    );
    Ok(())
}

#[tokio::test]
async fn answered_question_stays_on_the_saved_tool_call_after_reopen() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let agent: Agent = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.create",
            json!({
                "workspace_id": WS, "provider": "fake", "prompt": "ask a question"
            }),
        )
        .await?,
    )?;
    let mut pending = None;
    for _ in 0..200 {
        let rows: Vec<TimelineItem> = serde_json::from_value(
            call_as(
                &ctx1,
                &phone(),
                "agent.timeline.get",
                json!({"id": agent.id}),
            )
            .await?,
        )?;
        if let Some(permission) = of_kind(&rows, TimelineKind::Permission).first() {
            pending = Some((*permission).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let permission = pending.ok_or_else(|| anyhow::anyhow!("fake question did not arrive"))?;
    let request_id = permission.data["request_id"].as_str().unwrap_or_default();
    call_as(
        &ctx1,
        &phone(),
        "agent.permission.respond",
        json!({"id": agent.id, "request_id": request_id, "option_id": "submit", "answers": {
            "Which path should we take?": "Wide",
            "Which languages?": "Rust",
            "DB": "DuckDB",
        }}),
    )
    .await?;
    call_as(&ctx1, &phone(), "agent.wait", json!({"id": agent.id})).await?;
    let saved: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let call = of_kind(&saved, TimelineKind::ToolCall)
        .into_iter()
        .find(|item| item.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("missing answered question tool call before reopen"))?;
    assert_eq!(call.data["detail"]["questions"][0]["answer"], "Wide");
    assert_eq!(call.data["detail"]["questions"][2]["answer"], "DuckDB");

    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let reopened: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx2,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let call = of_kind(&reopened, TimelineKind::ToolCall)
        .into_iter()
        .find(|item| item.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("missing answered question tool call after reopen"))?;
    assert_eq!(call.data["detail"]["questions"][0]["answer"], "Wide");
    assert_eq!(call.data["detail"]["questions"][2]["answer"], "DuckDB");
    ctx2.cancel.cancel();
    paseo_agents::shutdown(&ctx2).await;
    Ok(())
}

async fn call_as(ctx: &Ctx, who: &Caller, method: &str, params: Value) -> ApiResult<Value> {
    ctx.call_local(who.clone(), method, params, None, None)
        .await
}

fn as_agent(ctx: &Ctx, a: &Agent) -> Caller {
    Caller::Agent {
        name: format!("agent:{}", a.id),
        agent_id: a.id.clone(),
        workspace_id: a.workspace_id.clone(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    }
}

#[tokio::test]
async fn agents_prompt_any_other_agent_and_cancel_only_descendants() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(Some("hi")).await?;
    e.wait(&parent.id).await?;
    let sibling = e.create(None).await?;
    let me = as_agent(&e.ctx, &parent);
    let new = json!({"workspace_id": WS, "provider": "fake"});
    let kid: Agent =
        serde_json::from_value(call_as(&e.ctx, &me, "agent.create", new.clone()).await?)?;
    let grandkid: Agent = serde_json::from_value(
        call_as(&e.ctx, &as_agent(&e.ctx, &kid), "agent.create", new).await?,
    )?;
    let forbidden = Some("forbidden".to_string());
    for method in ["agent.prompt", "agent.cancel"] {
        let p = |id: &str| json!({"id": id, "text": "go"});
        call_as(&e.ctx, &me, method, p(&kid.id)).await?;
        call_as(&e.ctx, &me, method, p(&grandkid.id)).await?;
        let r = call_as(&e.ctx, &me, method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} self");
        // Any agent may message any other, but only stop its own descendants.
        let expected = (method == "agent.cancel").then(|| "forbidden".to_string());
        let r = call_as(&e.ctx, &me, method, p(&sibling.id)).await;
        assert_eq!(r.err().map(|e| e.code), expected, "{method} sibling");
        let r = call_as(&e.ctx, &as_agent(&e.ctx, &kid), method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), expected, "{method} parent");
    }
    // Clients are not restricted.
    e.call("agent.prompt", json!({"id": sibling.id, "text": "hi"}))
        .await?;
    e.wait(&sibling.id).await?;
    e.wait(&kid.id).await?;
    e.wait(&grandkid.id).await?;
    Ok(())
}

#[tokio::test]
async fn child_inherits_the_parent_mode() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    e.call("agent.set_mode", json!({"id": a.id, "mode": "plan"}))
        .await?;
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                as_agent(&e.ctx, &a),
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.mode.as_deref(), Some("plan"));
    let done = e.wait(&kid.id).await?;
    assert_eq!(done.mode.as_deref(), Some("plan"));
    // The adapter was told, not just the record.
    assert!(e.log().iter().any(|m| m["method"] == "session/set_mode"
        && m["params"]["modeId"] == "plan"
        && m["params"]["sessionId"].as_str() == done.session_id.as_deref()));
    // Asking for the default the parent left is forbidden.
    let r = e
        .ctx
        .call_local(
            as_agent(&e.ctx, &a),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "mode": "default"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// Next `agents` delta matching `f`, within 5s.
async fn next_delta(
    sub: &mut paseo_core::Subscription,
    f: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sub.events.next().await {
            if let SubEvent::Delta { delta, .. } = ev
                && f(&delta)
            {
                return Ok(delta);
            }
        }
        anyhow::bail!("subscription ended")
    })
    .await?
}

async fn timeline_rows(ctx: &Ctx, agent_id: &str) -> anyhow::Result<i64> {
    let id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM timeline_items WHERE agent_id=?1",
                [id],
                |r| r.get(0),
            )?)
        })
        .await
}

#[tokio::test]
async fn rename_and_delete() -> anyhow::Result<()> {
    let e = env().await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let a = e.create(None).await?;
    assert_eq!(a.title, "New agent");

    let renamed: Agent = serde_json::from_value(
        e.call(
            "agent.rename",
            json!({"id": a.id, "title": "  Fix the build "}),
        )
        .await?,
    )?;
    assert_eq!(renamed.title, "Fix the build");
    let d = next_delta(&mut sub, |d| d["item"]["title"] == "Fix the build").await?;
    assert_eq!(d["op"], "upsert");
    let r = e
        .call("agent.rename", json!({"id": a.id, "title": " "}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    // A named agent is no longer titled after its first prompt.
    e.call("agent.prompt", json!({"id": a.id, "text": "hello"}))
        .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.title, "Fix the build");
    assert!(timeline_rows(&e.ctx, &a.id).await? > 0);

    // Only archived agents can be deleted.
    let r = e.call("agent.delete", json!({"id": a.id})).await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    e.call("agent.archive", json!({"id": a.id})).await?;
    e.call("agent.delete", json!({"id": a.id})).await?;
    let d = next_delta(&mut sub, |d| d["op"] == "remove").await?;
    assert_eq!(d["id"], json!(a.id));
    let r = e.call("agent.get", json!({"id": a.id})).await;
    assert_eq!(r.err().map(|e| e.code), Some("not_found".into()));
    assert_eq!(timeline_rows(&e.ctx, &a.id).await?, 0);
    let all: Vec<Agent> = serde_json::from_value(e.call("agent.list", json!({})).await?)?;
    assert!(all.iter().all(|x| x.id != a.id));
    Ok(())
}

#[tokio::test]
async fn agents_mutate_only_their_descendants() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(None).await?;
    let sibling = e.create(None).await?;
    let me = as_agent(&e.ctx, &parent);
    let new = json!({"workspace_id": WS, "provider": "fake"});
    let kid: Agent =
        serde_json::from_value(call_as(&e.ctx, &me, "agent.create", new.clone()).await?)?;
    let kid_caller = as_agent(&e.ctx, &kid);
    let forbidden = Some("forbidden".to_string());
    for (method, extra) in [
        ("agent.rename", json!({"title": "x"})),
        ("agent.archive", json!({})),
        ("agent.unarchive", json!({})),
        ("agent.delete", json!({})),
    ] {
        let p = |id: &str| {
            let mut p = extra.clone();
            p["id"] = json!(id);
            p
        };
        let r = call_as(&e.ctx, &me, method, p(&sibling.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} sibling");
        let r = call_as(&e.ctx, &me, method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} self");
        let r = call_as(&e.ctx, &kid_caller, method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} parent");
    }
    let sib: Agent = serde_json::from_value(e.call("agent.get", json!({"id": sibling.id})).await?)?;
    assert!(!sib.archived);
    assert_eq!(sib.title, "New agent");
    // Its own child: allowed.
    call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": kid.id, "title": "kid"}),
    )
    .await?;
    call_as(&e.ctx, &me, "agent.archive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.unarchive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.archive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.delete", json!({"id": kid.id})).await?;
    // Clients are not restricted.
    e.call("agent.archive", json!({"id": sibling.id})).await?;
    Ok(())
}

/// A daemon that died without shutting down leaves its adapter running; the
/// next start kills it (it is still the process the registry recorded).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn start_kills_adapters_left_by_a_crashed_daemon() -> anyhow::Result<()> {
    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rfind(')')
                    .and_then(|i| s[i + 1..].split_whitespace().next().map(String::from))
            })
            .is_some_and(|state| state != "Z")
    }
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a = serde_json::from_value::<Agent>(
        ctx1.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
            None,
            None,
        )
        .await?,
    )?;
    ctx1.call_local(phone(), "agent.wait", json!({"id": a.id}), None, None)
        .await?;
    let rows: Vec<(u32, String)> = ctx1
        .db
        .call(|c| {
            let mut s = c.prepare("SELECT pid, agent_id FROM agent_processes")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (pid, agent_id) = rows[0].clone();
    assert_eq!(agent_id, a.id);
    assert!(alive(pid));

    // "Crash": ctx1 never shuts down; a new daemon opens the same database.
    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    until("old adapter killed", || !alive(pid)).await?;
    let left: i64 = ctx2
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM agent_processes WHERE pid=?1",
                [pid],
                |r| r.get(0),
            )?)
        })
        .await?;
    assert_eq!(left, 0);
    ctx2.cancel.cancel();
    ctx1.cancel.cancel();
    Ok(())
}

/// Cancelling answers the waiting permission request as the caller.
#[tokio::test]
async fn cancel_answers_pending_permissions_as_the_caller() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    e.call("agent.cancel", json!({"id": a.id})).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(perm.data["answered_by"], "phone");
    let end = of_kind(&items, TimelineKind::TurnEnd)[0];
    assert_eq!(end.data["reason"], "cancelled");
    assert_eq!(end.data["cancelled_by"], "phone");
    Ok(())
}

#[tokio::test]
async fn force_cleanup_protects_a_working_grandchild_through_a_dormant_parent() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        std::fs::read_to_string(&cfg)?.replacen(
            "[agents]\n",
            "[agents]\nidle_stop_secs = 1\nidle_runtime_cleanup = false\n",
            1,
        ),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let root = e.create(Some("hi")).await?;
    e.wait(&root.id).await?;
    let middle = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider":"fake", "parent":root.id}),
        )
        .await?;
    let busy = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider":"fake", "parent":middle["id"], "prompt":"hang"}),
        )
        .await?;
    until("grandchild working", || {
        e.log()
            .iter()
            .any(|m| m["params"]["prompt"][0]["text"] == "hang")
    })
    .await?;
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents");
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
            .unwrap()
    };
    assert_eq!(count(), 2);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    e.call(
        "agent.idle_cleanup.patch",
        json!({"enabled": true, "force": true}),
    )
    .await?;
    agents.stop_idle().await;
    // The process row can outlive its connection. A prompt must reuse the
    // original adapter without loading the session again.
    e.call("agent.prompt", json!({"id":root.id,"text":"again"}))
        .await?;
    e.wait(&root.id).await?;
    assert!(!e.log().iter().any(|m| m["method"] == "session/load"));
    e.call("agent.cancel", json!({"id": busy["id"]})).await?;
    until("family released", || count() == 0).await?;
    Ok(())
}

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

fn config(mode: &str, model: &str, effort: &str) -> [Option<String>; 3] {
    [mode, model, effort].map(|v| Some(v.to_string()))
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
    let finished = e.call("agent.subagents", params).await?;
    assert_eq!(finished["subagents"][0]["status"], "completed");
    assert!(finished["subagents"][0]["archived_at"].is_null());
    Ok(())
}

#[tokio::test]
async fn directory_counts_subscriptions_and_watches_until_the_last_watch_clears()
-> anyhow::Result<()> {
    struct Watches(HashMap<String, usize>);
    #[async_trait]
    impl paseo_core::agent_api::ChangeRequestWaits for Watches {
        async fn counts(&self) -> anyhow::Result<HashMap<String, usize>> {
            Ok(self.0.clone())
        }
    }
    let e = env().await?;
    let lead = e.create(None).await?;
    let worker = e.create(None).await?;
    let watches = |n| {
        let mut counts = HashMap::new();
        if n > 0 {
            counts.insert(worker.id.clone(), n);
        }
        e.ctx
            .services
            .put::<dyn paseo_core::agent_api::ChangeRequestWaits>(Arc::new(Watches(counts)));
    };
    watches(2);
    let caller = agent_caller(&e, &lead.id);
    let target = call_as(
        &e.ctx,
        &caller,
        "agent.subscription.add",
        json!({"id":worker.id}),
    )
    .await?;
    assert_eq!(target["target_waiting_on"], 2);
    let directory = async |active: bool| -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snapshot = e
                    .ctx
                    .subscribe_local(phone(), "agents", Value::Null, None)
                    .await?
                    .snapshot
                    .unwrap_or_default();
                let count = |id: &str| {
                    snapshot
                        .as_array()?
                        .iter()
                        .find(|row| row["id"] == id)
                        .map(|row| row["awaited_agents"].as_u64().unwrap_or(0))
                };
                if count(&lead.id) == Some(u64::from(active))
                    && count(&worker.id) == Some(if active { 2 } else { 0 })
                {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    };
    e.call("agent.prompt", json!({"id":worker.id,"text":"review"}))
        .await?;
    e.wait(&worker.id).await?;
    directory(true).await?;
    assert!(
        subscriptions::wait_notices(&e.ctx, &lead.id, 0)
            .await?
            .is_empty()
    );
    watches(0);
    directory(false).await?;
    let notices = subscriptions::wait_notices(&e.ctx, &lead.id, 1).await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, "finished");
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

#[tokio::test]
async fn directory_counts_workers_only_while_the_lead_waits() -> anyhow::Result<()> {
    let e = env().await?;
    let lead = e.create(None).await?;
    let worker = e.create(Some("hang")).await?;
    until("worker running", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let mut next = async || -> anyhow::Result<Value> {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), directory.events.next()).await? {
                Some(SubEvent::Delta { delta, .. }) if delta["item"]["id"] == lead.id => {
                    return Ok(delta["item"]["awaited_agents"].clone());
                }
                Some(_) => continue,
                None => anyhow::bail!("directory closed"),
            }
        }
    };
    // The change log broadcasts before the publishing RPC releases
    // the lead's lock. Keep polling that RPC while reading the snapshot.
    let ctx = e.ctx.clone();
    let caller = agent_caller(&e, &lead.id);
    let params = json!({"id":worker.id, "timeout_ms": 10_000});
    let wait = tokio::spawn(async move {
        ctx.call_local(caller, "agent.wait", params, None, None)
            .await
    });
    assert_eq!(next().await?, 1);
    let snapshot = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?
        .snapshot
        .unwrap_or_default();
    assert!(snapshot.as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["id"] == lead.id && row["awaited_agents"] == 1)
    }));
    e.call("agent.cancel", json!({"id":worker.id})).await?;
    wait.await??;
    assert!(next().await?.is_null());
    Ok(())
}

fn agent_caller(e: &Env, id: &str) -> Caller {
    Caller::Agent {
        name: "agent".into(),
        agent_id: id.into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    }
}

#[tokio::test]
async fn agents_start_children_only_in_their_project() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let me = agent_caller(&e, &a.id);
    let create = |ws: &str| {
        e.ctx.call_local(
            me.clone(),
            "agent.create",
            json!({"workspace_id": ws, "provider": "fake"}),
            None,
            None,
        )
    };
    let r = create("wks_3").await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    create("wks_2").await?;
    // Clients start agents anywhere.
    e.call(
        "agent.create",
        json!({"workspace_id": "wks_3", "provider": "fake"}),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn options_never_set_the_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(
        dir.path(),
        ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_MODE_OPTION = \"1\"",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hi")).await?;
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("default"));
    let r = e
        .ctx
        .call_local(
            agent_caller(&e, &a.id),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "options": {"mode": "plan"}}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    // Not through a client's options either: the mode has its own field.
    let b: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi",
                   "options": {"mode": "plan"}}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&b.id).await?.mode.as_deref(), Some("default"));
    assert!(
        !e.log().iter().any(
            |m| m["method"] == "session/set_config_option" && m["params"]["configId"] == "mode"
        ),
        "mode set through an option"
    );
    let items = e.items(&b.id).await?;
    assert!(
        of_kind(&items, TimelineKind::System)
            .iter()
            .any(|i| i.data["text"]
                .as_str()
                .is_some_and(|t| t.contains("sets the mode"))),
        "{items:?}"
    );
    Ok(())
}

#[tokio::test]
async fn child_runs_in_its_mode_or_not_at_all() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let flag = dir.path().join("fail-set-mode");
    write_config_with(
        dir.path(),
        &format!(", FAKE_ACP_FAIL_SET_MODE = {:?}", flag.to_string_lossy()),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi", "mode": "plan"}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("plan"));
    // The child inherits `plan`, but the adapter will not switch to it.
    std::fs::write(&flag, "")?;
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                agent_caller(&e, &a.id),
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.mode.as_deref(), Some("plan"));
    e.wait(&kid.id).await?;
    let prompts = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .count();
    assert_eq!(prompts, 1, "the child's prompt ran");
    let items = e.items(&kid.id).await?;
    assert!(
        of_kind(&items, TimelineKind::System)
            .iter()
            .any(|i| i.data["text"]
                .as_str()
                .is_some_and(|t| t.contains("must run in mode plan"))),
        "{items:?}"
    );
    Ok(())
}

#[tokio::test]
async fn timeline_get_caps_the_limit() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let all = e.items(&a.id).await?;
    assert!(all.len() > 1);
    let get = |p: Value| async {
        let v = e.call("agent.timeline.get", p).await?;
        anyhow::Ok(serde_json::from_value::<Vec<TimelineItem>>(v)?)
    };
    assert_eq!(
        get(json!({"id": a.id, "limit": u64::MAX})).await?.len(),
        all.len()
    );
    assert_eq!(get(json!({"id": a.id, "limit": 0})).await?.len(), 1);
    assert!(
        get(json!({"id": a.id, "after": u64::MAX}))
            .await?
            .is_empty()
    );
    let after_all = get(json!({"id": a.id, "after": 0, "limit": u64::MAX})).await?;
    assert_eq!(after_all.len(), all.len() - 1);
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

#[cfg(unix)]
impl Env {
    /// The models a catalog read lists for provider `id`.
    async fn models(&self, id: &str, params: Value) -> anyhow::Result<Vec<String>> {
        let list = self.call("provider.list", params).await?;
        let provider = list
            .as_array()
            .and_then(|all| all.iter().find(|p| p["id"] == id))
            .ok_or_else(|| anyhow::anyhow!("no provider {id}"))?;
        Ok(provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect())
    }

    async fn until_models(&self, id: &str, want: [&str; 2]) -> anyhow::Result<()> {
        let mut seen = vec![];
        for _ in 0..200 {
            seen = self.models(id, json!({"probe": false})).await?;
            if seen == want {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::bail!("{id} lists {seen:?}, not {want:?}")
    }

    /// How often provider `id`'s CLI was asked for a session.
    fn sessions(&self, id: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join(format!("{id}.log")))
            .unwrap_or_default()
            .matches("\"session/new\"")
            .count()
    }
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
    let e = boot_saved(&["fake"], "FAKE_ACP_INIT_DELAY_MS=3000 exec \"$FAKE\"").await?;
    let started = std::time::Instant::now();
    assert_eq!(e.models("fake", json!({})).await?, ["gone", "m1"]);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the read waited {:?}",
        started.elapsed()
    );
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
               FAKE_ACP_INIT_DELAY_MS=2000 exec \"$FAKE\"";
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
    until("the old probe answered", || e.sessions("fake") == 2).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.models("fake", json!({})).await?, ["m1", "new"]);
    assert_eq!(e.sessions("fake"), 2);
    Ok(())
}

/// Running, not a zombie.
#[cfg(target_os = "linux")]
fn alive(pid: i64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').map(|(_, r)| r.trim_start().to_string()))
        .is_some_and(|r| !r.starts_with('Z'))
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

// ----- questions (form elicitations) -----

/// Start a "question" turn and return the agent and its open question item.
async fn ask(e: &Env, prompt: &str) -> anyhow::Result<(Agent, TimelineItem)> {
    let a = e.create(Some(prompt)).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    Ok((a, perm))
}

/// The `answer: <json>` the fake echoes once the agent's turn ends.
async fn echoed_answer(e: &Env, id: &str) -> anyhow::Result<Value> {
    for _ in 0..200 {
        let items = e.items(id).await?;
        if !of_kind(&items, TimelineKind::TurnEnd).is_empty() {
            let text = of_kind(&items, TimelineKind::AssistantMessage)
                .last()
                .and_then(|i| i.data["text"].as_str().map(String::from))
                .unwrap_or_default();
            let json = text.strip_prefix("answer: ").unwrap_or_default();
            return Ok(serde_json::from_str(json)?);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("turn did not end")
}

#[tokio::test]
async fn initialize_advertises_form_elicitation() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let init = e
        .log()
        .into_iter()
        .find(|m| m["method"] == "initialize")
        .ok_or_else(|| anyhow::anyhow!("no initialize"))?;
    assert_eq!(
        init["params"]["clientCapabilities"]["elicitation"],
        json!({"form": {}})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    assert!(!perm.done);
    assert_eq!(perm.data["question"], true);
    assert_eq!(perm.data["tool_call_id"], "q1");
    assert_eq!(
        perm.data["options"],
        json!([
            {"id": "submit", "name": "Submit", "kind": "allow_once"},
            {"id": "dismiss", "name": "Dismiss", "kind": "reject_once"},
        ])
    );
    assert!(perm.data.get("requested_schema").is_none());
    let qs = &perm.data["detail"]["questions"];
    assert_eq!(qs.as_array().map(Vec::len), Some(3), "{qs}");
    assert_eq!(qs[0]["question"], "Which path should we take?");
    assert_eq!(qs[0]["header"], "Path");
    assert_eq!(qs[0]["multi_select"], false);
    assert_eq!(qs[0]["allow_other"], true);
    assert_eq!(
        qs[0]["options"][1],
        json!({"label": "Wide", "description": "about Wide"})
    );
    assert_eq!(qs[1]["multi_select"], true);
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    let request_id = perm.data["request_id"].as_str().unwrap_or_default();
    let listed = e.call("agent.permissions", json!({"id": a.id})).await?;
    assert_eq!(listed[0]["questions"], *qs);

    // Submit needs answers; answers must name a question; other items take none.
    for (params, why) in [
        (json!({"option_id": "submit"}), "no answers"),
        (
            json!({"option_id": "submit", "answers": {}}),
            "empty answers",
        ),
        (
            json!({"option_id": "submit", "answers": {"Who?": "me"}}),
            "unknown question",
        ),
        (
            json!({"option_id": "dismiss", "answers": {"Path": "Wide"}}),
            "dismiss with answers",
        ),
    ] {
        let mut p = params;
        p["id"] = json!(a.id);
        p["request_id"] = json!(request_id);
        let res = e.call("agent.permission.respond", p).await;
        assert_eq!(
            res.err().map(|e| e.code),
            Some("bad_request".into()),
            "{why}"
        );
    }

    // Single select by label, multi select with free text, custom text for a
    // single select (keyed by header, as the app's form does).
    let answered: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.decide",
            json!({"id": a.id, "request_id": request_id, "behavior":"allow", "answers": {
                "Path": "Wide",
                "Which languages?": "Rust, Zig, Haskell",
                "DB": "DuckDB",
            }}),
        )
        .await?,
    )?;
    assert!(answered.done);
    assert_eq!(answered.data["answer"], "submit");
    assert_eq!(answered.data["answers"]["question_2"], "DuckDB");
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "accept", "content": {
            "question_0": "Wide",
            "question_1": ["Rust", "Zig"],
            "question_1_custom": "Haskell",
            "question_2_custom": "DuckDB",
        }})
    );
    // The asking tool call shows what was answered.
    let items = e.items(&a.id).await?;
    let call = of_kind(&items, TimelineKind::ToolCall)
        .into_iter()
        .find(|i| i.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("no q1 tool call"))?;
    let shown = &call.data["detail"]["questions"];
    assert_eq!(shown[0]["answer"], "Wide", "{shown}");
    assert_eq!(shown[1]["answer"], "Rust, Zig, Haskell");
    assert_eq!(shown[2]["answer"], "DuckDB");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

/// The app's question form keys each answer by both its header and its
/// question text (headers may repeat); that is one answer per question.
#[tokio::test]
async fn question_form_decide_takes_header_and_question_keys() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    let answered: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.decide",
            json!({"id": a.id, "request_id": perm.data["request_id"], "behavior": "allow", "answers": {
                "Path": "Wide",
                "Which path should we take?": "Wide",
                "Langs": "Rust, Zig, Haskell",
                "Which languages?": "Rust, Zig, Haskell",
                "DB": "DuckDB",
                "Which database?": "DuckDB",
            }}),
        )
        .await?,
    )?;
    assert!(answered.done);
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "accept", "content": {
            "question_0": "Wide",
            "question_1": ["Rust", "Zig"],
            "question_1_custom": "Haskell",
            "question_2_custom": "DuckDB",
        }})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_dismiss_declines() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "dismiss"}),
    )
    .await?;
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "decline"})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_cancelled_with_the_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "ask a question").await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    // The fake ends the turn on the reply; the reply is a cancel.
    let log = || {
        e.log()
            .into_iter()
            .any(|m| m["result"] == json!({"action": "cancel"}))
    };
    until("cancel reply", log).await?;
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn question_form_withdrawn_by_the_agent() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "ask a question, then withdraw").await?;
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"code": -32800, "message": "request cancelled"})
    );
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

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

#[cfg(unix)]
async fn assert_idle_holder_busy(e: &Env, a: &Agent) -> anyhow::Result<()> {
    use paseo_agents::{Agents, holder};
    let home = e.dir.path();
    // The holder records the canonical store; macOS temp dirs sit behind /var.
    let store = home.join("paseo.db").canonicalize()?;
    std::fs::create_dir_all(home.join("agent-runtime"))?;
    let owner = holder::OwnerLock::claim(home)?;
    let agents = e.ctx.services.get::<Agents>().expect("agent runtime");
    let listener = holder::Listener::bind_for_store(agents, &store, &owner)?;
    let serving =
        tokio::spawn(async move { listener.serve_until_stop().await?.finish(Ok(())).await });
    let mut controller = holder::Controller::connect_to_store(home, &store).await?;
    let busy = controller.busy_agents().await?;
    assert_eq!(busy.len(), 1);
    assert_eq!(busy[0].id, a.id);
    assert_eq!(busy[0].status, AgentStatus::Idle);
    let error = holder::stop_store(home, &store, 0)
        .await
        .expect_err("busy holder must keep serving");
    assert!(error.to_string().contains(&a.id), "{error:#}");
    assert!(!e.ctx.cancel.is_cancelled());
    serving.abort();
    Ok(())
}

// Compare the same protocol boundaries as the direct SDK session in rs-worker.test.ts.
// A resolved permission updates its original row, so compare cumulative events.
// The native transport (`claude_transport = "native"`) sends no TypeScript
// decisions, so it is held to the same events with nothing compared.
#[cfg(unix)]
async fn claude_worker_resume(e: &Env, native: bool) -> anyhow::Result<()> {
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
    let recording = include_str!("fixtures/claude-resume.jsonl");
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
        // A disconnected observer would also report zero mismatches. Require
        // positive evidence through the real SDK, worker and daemon dispatch.
        let safety = &tasks["runtime_safety"];
        assert_eq!(safety["authority"], "rust", "step {step}: {tasks}");
        assert!(
            if native {
                safety["compared"] == 0
            } else {
                safety["compared"].as_u64() > Some(0)
            },
            "step {step}: {tasks}"
        );
        assert_eq!(
            safety["matched"], safety["compared"],
            "step {step}: {tasks}"
        );
        // The recovery shadow, including the frames sent with the open response.
        // The native transport has no TypeScript decisions to compare.
        let recovery = &tasks["recovery"];
        assert!(
            if native {
                recovery["compared"] == 0
            } else {
                recovery["by_kind"]["open"]["compared"].as_u64() > Some(0)
            },
            "step {step}: {tasks}"
        );
        assert_eq!(
            (&recovery["matched"], &recovery["invalid"]),
            (&recovery["compared"], &json!(0)),
            "step {step}: {tasks}"
        );
        assert_eq!(safety["invalid"], 0, "step {step}: {tasks}");
        // Every session in this recording asks for approval, so the worker's permission
        // shadow ran. The native transport has no TypeScript side to compare.
        let shadow = &tasks["permissions"];
        assert!(
            if native {
                shadow["compared"] == 0
            } else {
                shadow["compared"].as_u64() > Some(0)
            },
            "step {step}: {tasks}"
        );
        assert_eq!(
            (&shadow["matched"], &shadow["invalid"]),
            (&shadow["compared"], &json!(0)),
            "step {step}: {tasks}"
        );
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

// The native transport against the same scripted CLI and recording as the
// worker: a prompt blocked on a permission, an interrupt that denies it, a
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
            include_bytes!("fixtures/claude-sdk-cli.cjs"),
        )?;
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "claude_native_transport", "--nocapture"])
            .env_clear()
            .env("PATH", &bin)
            .env("HOME", home)
            .env("PASEO_TEST_NATIVE_CLAUDE", "1")
            .env("RUST_BACKTRACE", "1")
            .output()?;
        let logs = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{out}\n{logs}");
        for phase in ["new", "resume"] {
            let launches = std::fs::read_to_string(bin.join(format!("claude.{phase}.snapshot")))?;
            assert!(
                !launches.is_empty() && launches.lines().all(|l| l == "kept"),
                "{phase} launches: {launches:?}"
            );
        }
        return Ok(());
    }
    std::fs::create_dir(home.join("repo"))?;
    std::fs::write(
        home.join("config.toml"),
        "[agents]\nprobe = false\nclaude_transport = \"native\"\n",
    )?;
    let e = Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    };
    claude_worker_resume(&e, true).await?;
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

// Exercise the real process launcher without changing PATH in the parent test suite.
#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_worker() -> anyhow::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let Ok(mode) = std::env::var("PASEO_TEST_WORKER_CASE") else {
        let bin = home.join("bin");
        std::fs::create_dir(&bin)?;
        let worker = home.join("worker.js");
        std::fs::write(&worker, "")?;
        let mut cases = vec!["inventory", "missing", "mismatch"];
        let compiled = std::env::var_os("PASEO_TEST_CLAUDE_WORKER");
        if cfg!(bundled_claude_worker) || compiled.is_some() {
            cases.push("smoke");
        }
        symlink(env!("CARGO_BIN_EXE_paseo-fake-acp"), bin.join("node"))?;
        for case in cases {
            let entry = match case {
                "smoke" => {
                    std::fs::remove_file(bin.join("node"))?;
                    let node = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                        .map(|path| path.join("node"))
                        .find(|path| path.is_file())
                        .expect("node");
                    symlink(node.canonicalize()?, bin.join("node"))?;
                    std::fs::write(
                        bin.join("claude"),
                        include_bytes!("fixtures/claude-sdk-cli.cjs"),
                    )?;
                    std::fs::set_permissions(
                        bin.join("claude"),
                        std::fs::Permissions::from_mode(0o755),
                    )?;
                    compiled.as_ref().map(PathBuf::from).unwrap_or_default()
                }
                "missing" => PathBuf::from("relative.js"),
                _ => worker.clone(),
            };
            let mut child = std::process::Command::new(std::env::current_exe()?);
            child
                .args(["--exact", "claude_sdk_worker", "--nocapture"])
                .env_clear()
                .env("PATH", &bin)
                .env("HOME", home)
                .env("PASEO_TEST_WORKER_CASE", case);
            // The packaged worker must run with no checkout or runtime override.
            if !entry.as_os_str().is_empty() {
                child.env("PASEO_CLAUDE_SDK_WORKER", entry);
            }
            let output = child.output()?;
            let logs = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case} failed: {logs}");
            if case == "smoke" {
                for phase in ["new", "resume"] {
                    let marker = bin.join(format!("claude.{phase}.sdk"));
                    assert!(
                        marker.is_file(),
                        "missing native Paseo SDK tools on {phase}"
                    );
                }
                // The worker reports Claude's prompt snapshot receipt and RS returns it
                // on session/load, so a resume after the worker restarts keeps Claude
                // Code's recorded system prompt (claude/agent.prompt-snapshot.test.ts).
                for phase in ["new", "resume"] {
                    let launches =
                        std::fs::read_to_string(bin.join(format!("claude.{phase}.snapshot")))?;
                    assert!(
                        !launches.is_empty() && launches.lines().all(|l| l == "kept"),
                        "{phase} launches: {launches:?}"
                    );
                }
                assert!(!logs.contains("WARN"), "{logs}");
                // The reload ends the first worker, which logs its counts.
                let summaries: Vec<_> = logs
                    .lines()
                    .filter(|l| l.contains("Claude runtime safety summary"))
                    .collect();
                assert!(
                    !summaries.is_empty()
                        && summaries
                            .iter()
                            .all(|l| !l.contains(" compared=0 ") && l.contains(" mismatched=0 ")),
                    "{logs}"
                );
                // A shadow-only worker can agree on every frame without ever
                // asking Rust to route a child declaration and completion.
                assert!(
                    summaries
                        .iter()
                        .any(|line| line.contains(" subagents_routed_rust=")
                            && !line.contains(" subagents_routed_rust=0 ")
                            && line.contains(" subagents_fallbacks=0 ")),
                    "{logs}"
                );
                // Rust resolved the scripted shell's real fields and derived idle on
                // the probes, matching the worker (any disagreement is a WARN above).
                assert!(
                    summaries.iter().any(|l| {
                        !l.contains(" task_details_compared=0 ") && !l.contains(" idle_compared=0 ")
                    }),
                    "{logs}"
                );
            }
        }
        return Ok(());
    };
    if mode == "smoke" {
        tracing_subscriber::fmt()
            .with_env_filter("paseo_agents::runtime::tasks::worker=info")
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
    }
    std::fs::create_dir(home.join("repo"))?;
    let settings = if mode == "inventory" {
        "[agents.providers.claude]\nenv = { FAKE_ACP_WORKER = '1' }"
    } else {
        ""
    };
    std::fs::write(
        home.join("config.toml"),
        format!("[agents]\nprobe = false\n{settings}\n"),
    )?;
    let e = Env {
        ctx: boot(home, Db::open(&home.join("paseo.db"))?).await?,
        dir,
    };
    if mode == "smoke" {
        return claude_worker_resume(&e, false).await;
    }
    let prompt = "active inventory";
    let created = e
        .call(
            "agent.create",
            json!({"workspace_id":WS, "provider":"claude","prompt":prompt}),
        )
        .await;
    let a: Agent = serde_json::from_value(created?)?;
    let idle = e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    if mode == "missing" {
        assert!(
            format!("{items:?}").contains("PASEO_CLAUDE_SDK_WORKER"),
            "{items:?}"
        );
        return Ok(());
    }
    if mode == "mismatch" {
        assert!(
            format!("{items:?}").contains("did not advertise"),
            "{items:?}"
        );
        return Ok(());
    }
    assert_eq!(idle.status, AgentStatus::Idle, "{items:?}");
    assert_eq!(idle.background_tasks, 1);
    let tasks = e.call("agent.tasks", json!({"id":a.id})).await?;
    assert_eq!(tasks["tasks"][0]["id"], "wake", "{tasks}");
    assert_eq!(tasks["tasks"][0]["can_stop"], false);
    let safety = &tasks["runtime_safety"];
    assert_eq!(
        (
            &safety["authority"],
            &safety["compared"],
            &safety["mismatched"]
        ),
        (&json!("rust"), &json!(1), &json!(0)),
        "{tasks}"
    );
    let subs = e.call("agent.subagents", json!({"id":a.id})).await?;
    assert_eq!(subs["subagents"][0]["id"], "child");
    assert!(
        e.call("agent.task.stop", json!({"id":a.id,"task_id":"wake"}))
            .await
            .is_err()
    );
    e.call("agent.prompt", json!({"id":a.id,"text":"empty inventory"}))
        .await?;
    let waiting = e.wait(&a.id).await?;
    assert_eq!(waiting.background_tasks, 0);
    assert_idle_holder_busy(&e, &waiting).await?;
    e.call(
        "agent.prompt",
        json!({"id":a.id,"text":"settled inventory"}),
    )
    .await?;
    e.wait(&a.id).await?;
    let subs = e.call("agent.subagents", json!({"id":a.id})).await?;
    assert_eq!(subs, json!({"active":false,"subagents":[]}));
    // The subagent and idle shadows reached the worker through the daemon's dispatch.
    let tasks = e.call("agent.tasks", json!({"id":a.id})).await?;
    let shadow = &tasks["runtime_safety"];
    assert_eq!(
        (
            &shadow["subagents"]["compared"],
            &shadow["subagents"]["matched"]
        ),
        (&json!(3), &json!(3)),
        "{tasks}"
    );
    assert_eq!(
        (&shadow["idle"]["compared"], &shadow["idle"]["mismatched"]),
        (&json!(3), &json!(0)),
        "{tasks}"
    );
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

#[tokio::test]
async fn question_form_after_the_turn_does_not_block() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("late form")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let mut perm = None;
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        if let Some(p) = of_kind(&items, TimelineKind::Permission).first() {
            perm = Some((*p).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let perm = perm.ok_or_else(|| anyhow::anyhow!("no question"))?;
    assert_eq!(perm.data["async"], true);
    assert_eq!(perm.data["detail"]["questions"][0]["field"], "question_0");
    let agent: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(agent.status, AgentStatus::Idle);
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "submit",
               "answers": {"question_0": "Mo"}}),
    )
    .await?;
    let agent: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(agent.status, AgentStatus::Idle);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

#[tokio::test]
async fn a_new_message_dismisses_an_unanswered_async_question() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("late form")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let mut perm = None;
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        if let Some(p) = of_kind(&items, TimelineKind::Permission).first() {
            perm = Some((*p).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let perm = perm.ok_or_else(|| anyhow::anyhow!("no question"))?;
    e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "something else"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let same = items
        .iter()
        .find(|i| i.id == perm.id)
        .ok_or_else(|| anyhow::anyhow!("question item gone"))?;
    assert!(same.done);
    assert_eq!(same.data["answer"], "dismiss");
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

#[tokio::test]
async fn permission_withdrawn_by_the_agent() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "needs permission, then withdraw").await?;
    assert!(
        attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"code": -32800, "message": "request cancelled"})
    );
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

/// The replies Paseo sent the fake: its requests' responses.
fn replies(log: &[Value]) -> Vec<&Value> {
    log.iter().filter(|m| m.get("method").is_none()).collect()
}

/// Answering a request the agent already withdrew fails, and nothing more
/// reaches the agent: one reply (the cancel), one answer on the item.
#[tokio::test]
async fn answering_a_withdrawn_permission_is_not_found() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission, then withdraw").await?;
    let cancelled = json!({"code": -32800, "message": "request cancelled"});
    assert_eq!(echoed_answer(&e, &a.id).await?, cancelled);
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert!(perms[0].done);
    assert_eq!(perms[0].data["answer"], "cancelled");
    assert!(perms[0].data.get("answered_by").is_none());
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["error"], cancelled);
    Ok(())
}

/// A withdrawal that arrives after the answer changes nothing: the agent
/// got the answer, once, and the item keeps it.
#[tokio::test]
async fn a_late_withdrawal_keeps_the_answer() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission, then withdraw late").await?;
    let item: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await?,
    )?;
    assert_eq!(item.data["answer"], "allow");
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    assert_eq!(echoed_answer(&e, &a.id).await?, allow);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].data["answer"], "allow");
    assert_eq!(perms[0].data["answered_by"], "phone");
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], allow);
    // Answering again: it is gone.
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "reject"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    Ok(())
}

/// Answering after the turn was cancelled fails; the agent got only the
/// cancel outcome and the item keeps `cancelled`.
#[tokio::test]
async fn answering_a_permission_cancelled_with_the_turn_is_not_found() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission").await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].data["answer"], "cancelled");
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0]["result"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_forms_are_cancelled() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("a number form")).await?;
    assert_eq!(echoed_answer(&e, &a.id).await?, json!({"action": "cancel"}));
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    Ok(())
}

#[tokio::test]
async fn answers_are_only_for_questions() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow",
                   "answers": {"x": "y"}}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("bad_request".into()));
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

/// A Claude subagent's updates reach the root session stamped with
/// `_meta.claudeCode.parentToolUseId`. They belong to the subagent's own
/// timeline, so the parent's reply streams as one message and only the
/// parent's own Agent call shows.
#[tokio::test]
async fn subagent_updates_stay_out_of_the_parent_timeline() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("run a subagent")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TimelineKind::UserMessage,
            TimelineKind::ToolCall,
            TimelineKind::AssistantMessage,
            TimelineKind::TurnEnd,
        ],
        "{items:?}"
    );
    assert_eq!(items[1].data["tool_call_id"], "agent-1");
    assert_eq!(items[1].data["status"], "completed");
    assert_eq!(
        items[2].data["text"],
        "Started the explorer. Meanwhile I keep working."
    );
    Ok(())
}

/// Side chats for the `fake` provider: each answers by echoing, and counts the forks it opened
/// and closed.
#[derive(Default)]
struct FakeSides {
    opened: std::sync::atomic::AtomicUsize,
    closed: Arc<std::sync::atomic::AtomicUsize>,
}

struct FakeSide {
    closed: Arc<std::sync::atomic::AtomicUsize>,
    done: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl paseo_plugin::SideConversations for FakeSides {
    async fn open(
        &self,
        _open: paseo_plugin::SideOpen,
    ) -> anyhow::Result<Arc<dyn paseo_plugin::SideConversation>> {
        self.opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Arc::new(FakeSide {
            closed: self.closed.clone(),
            done: Default::default(),
        }))
    }
}

#[async_trait]
impl paseo_plugin::SideConversation for FakeSide {
    async fn send(&self, text: &str, on_text: paseo_plugin::OnText) -> anyhow::Result<String> {
        let answer = format!("side: {text}");
        on_text(&answer);
        Ok(answer)
    }
    async fn close(&self) {
        if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.closed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// A plugin for the configured `fake` provider that adds [`FakeSides`].
struct SidePlugin(Arc<FakeSides>);

#[async_trait]
impl paseo_plugin::ProviderPlugin for SidePlugin {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake"
    }
    fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
        vec![]
    }
    fn side_conversations(&self) -> Option<Arc<dyn paseo_plugin::SideConversations>> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn archiving_an_agent_closes_its_side_chats() -> anyhow::Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let sides = Arc::new(FakeSides::default());
    let (ctx, _) = boot_with(
        dir.path(),
        Db::open_in_memory()?,
        vec![Arc::new(SidePlugin(sides.clone()))],
    )
    .await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hello")).await?;
    let done = e.wait(&a.id).await?;
    assert!(done.capabilities.contains(&"btw".to_string()), "{done:?}");

    for q in ["one", "two"] {
        e.call("agent.btw.open", json!({"id": a.id, "text": q}))
            .await?;
    }
    let ctx = e.ctx.clone();
    let id = a.id.clone();
    let answered = || {
        let (ctx, id) = (ctx.clone(), id.clone());
        async move {
            let list = ctx
                .call_local(phone(), "agent.btw.list", json!({"id": id}), None, None)
                .await?;
            anyhow::Ok(
                list.as_array()
                    .is_some_and(|l| l.len() == 2 && l.iter().all(|c| c["busy"] == false)),
            )
        }
    };
    for _ in 0..200 {
        if answered().await? {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(answered().await?, "the side chats never answered");
    assert_eq!(sides.opened.load(SeqCst), 2);
    assert_eq!(sides.closed.load(SeqCst), 0);

    // Archiving stops both forks at once, not after the idle timeout.
    e.call("agent.archive", json!({"id": a.id})).await?;
    let closed = sides.closed.clone();
    until("side chats closed", || closed.load(SeqCst) == 2).await?;
    let list = e.call("agent.btw.list", json!({"id": a.id})).await?;
    assert_eq!(list, json!([]));
    // An archived agent opens none.
    let r = e
        .call("agent.btw.open", json!({"id": a.id, "text": "three"}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    assert_eq!(sides.opened.load(SeqCst), 2);
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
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

/// Make `<home>/repo` a colocated jj repo and give the home a `jj` shim, as
/// `daemon run` does. `None` when jj is not installed.
fn jj_repo(home: &Path) -> anyhow::Result<Option<PathBuf>> {
    let repo = home.join("repo");
    let Ok(out) = std::process::Command::new("jj")
        .args(["git", "init", "--colocate"])
        .current_dir(&repo)
        .env("JJ_CONFIG", home.join("jj.toml"))
        .output()
    else {
        eprintln!("skipped: jj not installed");
        return Ok(None);
    };
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::create_dir_all(home.join("shims"))?;
    std::fs::write(home.join("shims").join("jj"), "")?;
    Ok(Some(repo))
}

/// The `session/prompt` texts the adapter got, in order.
fn prompt_texts(log: &[Value]) -> Vec<Vec<String>> {
    log.iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| {
            m["params"]["prompt"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str().map(String::from))
                .collect()
        })
        .collect()
}

/// Prompt `id` with `text` and wait for the adapter to have `n` prompts.
async fn prompt_nth(e: &Env, id: &str, text: &str, n: usize) -> anyhow::Result<Vec<Vec<String>>> {
    e.call("agent.prompt", json!({"id": id, "text": text}))
        .await?;
    until("prompt reached the adapter", || {
        prompt_texts(&e.log()).len() >= n
    })
    .await?;
    e.wait(id).await?;
    Ok(prompt_texts(&e.log()))
}

fn agents_file(repo: &Path) -> Vec<String> {
    std::fs::read_to_string(repo.join(".jj").join("paseo-agents"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn deps_guidance_follows_host_selection_once_without_build_shims() -> anyhow::Result<()> {
    for (selection, enabled) in [
        (json!({"mode": "all"}), true),
        (json!({"mode": "custom", "skills": ["paseo-deps"]}), true),
        (json!({"mode": "custom", "skills": ["paseo-build"]}), false),
    ] {
        let e = env().await?;
        e.ctx
            .db
            .kv_set("skills.selection", selection.to_string())
            .await?;
        let a = e.create(Some("one")).await?;
        e.wait(&a.id).await?;
        let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
        let guidance = &prompts[0][0];
        assert_eq!(guidance.contains("paseo-deps skill"), enabled);
        if enabled {
            assert!(guidance.contains("Rust") && guidance.contains("JavaScript"));
        }
        assert_eq!(prompts[0].last().expect("user prompt"), "one");
        assert_eq!(prompts[1], ["two"]);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn build_pool_reaches_plain_workspaces_without_a_trigger_phrase() -> anyhow::Result<()> {
    let e = env().await?;
    let shims = e.dir.path().join("build-shims");
    std::fs::create_dir_all(&shims)?;
    std::fs::write(shims.join("paseo-build"), "")?;
    let a = e.create(Some("one")).await?;
    e.wait(&a.id).await?;
    let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
    assert!(prompts[0][0].contains("paseo-build skill"));
    assert_eq!(prompts[1], vec!["two".to_string()]);
    let log = e.log();
    let launch = log
        .iter()
        .find(|m| m["method"] == "_env")
        .expect("adapter launch");
    let path = launch["params"]["jj"]["PATH"]
        .as_str()
        .expect("adapter PATH");
    assert_eq!(std::env::split_paths(path).next(), Some(shims));
    Ok(())
}

/// docs/jj.md "Agent integration": in a jj workspace the adapter starts with
/// the shims first on PATH and the shim env, the jj instructions go out once
/// per adapter connection, and `.jj/paseo-agents` lists the running agent.
#[tokio::test]
async fn jj_workspaces_get_the_shims_and_instructions_once_per_connection() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let Some(repo) = jj_repo(dir.path())? else {
        return Ok(());
    };
    let cfg = dir.path().join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        toml.replacen("[agents]\n", "[agents]\nidle_stop_secs = 1\n", 1),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let jj_block = |t: &String| t.contains("kind=\"agent-instructions\"") && t.contains("Jujutsu");

    let a = e.create(Some("one")).await?;
    e.wait(&a.id).await?;
    assert_eq!(agents_file(&repo), vec![a.id.clone()]);
    let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
    assert_eq!(prompts.len(), 2);
    assert!(jj_block(&prompts[0][0]), "{:?}", prompts[0]);
    assert!(prompts[0][0].contains("workspace_create"));
    assert!(prompts[0][0].contains("workspace_archive"));
    assert!(!prompts[0][0].contains("Another agent"));
    assert_eq!(prompts[1], vec!["two".to_string()]);

    let env = e
        .log()
        .into_iter()
        .find(|m| m["method"] == "_env")
        .map(|m| m["params"]["jj"].clone())
        .unwrap_or_default();
    assert_eq!(env["PASEO_JJ_AGENT"], json!(a.id));
    assert!(
        env["PASEO_JJ_REAL"]
            .as_str()
            .is_some_and(|p| p.ends_with("jj"))
    );
    let shims = e.dir.path().join("shims");
    let first = env["PATH"]
        .as_str()
        .and_then(|p| std::env::split_paths(p).next());
    assert_eq!(first, Some(shims));

    // The idle sweep stops the adapter; the next connection gets them again.
    until("idle adapter stopped and left", || {
        agents_file(&repo).is_empty()
    })
    .await?;
    let prompts = prompt_nth(&e, &a.id, "three", 3).await?;
    assert_eq!(prompts.len(), 3);
    assert!(jj_block(&prompts[2][0]), "{:?}", prompts[2]);
    Ok(())
}

/// Two agents in one working copy: `.jj/paseo-agents` lists both, and each
/// gets the shared addendum once while they share.
#[tokio::test]
async fn a_second_agent_in_the_working_copy_turns_on_shared_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let Some(repo) = jj_repo(dir.path())? else {
        return Ok(());
    };
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let shared = |texts: &[String]| {
        texts
            .iter()
            .any(|t| t.contains("Other agent sessions share this directory"))
    };

    let a = e.create(Some("a1")).await?;
    e.wait(&a.id).await?;
    let b = e.create(Some("b1")).await?;
    until("b prompted", || prompt_texts(&e.log()).len() >= 2).await?;
    e.wait(&b.id).await?;
    let mut both = vec![a.id.clone(), b.id.clone()];
    both.sort();
    assert_eq!(agents_file(&repo), both);
    let prompts = prompt_texts(&e.log());
    assert!(!shared(&prompts[0]), "a alone: {:?}", prompts[0]);
    assert!(shared(&prompts[1]), "b shares: {:?}", prompts[1]);

    prompt_nth(&e, &a.id, "a2", 3).await?;
    let prompts = prompt_nth(&e, &a.id, "a3", 4).await?;
    assert!(shared(&prompts[2]), "a told once: {:?}", prompts[2]);
    assert_eq!(prompts[3], vec!["a3".to_string()]);

    e.call("agent.archive", json!({"id": b.id})).await?;
    until("b left", || agents_file(&repo) == vec![a.id.clone()]).await?;
    let prompts = prompt_nth(&e, &a.id, "a4", 5).await?;
    assert_eq!(prompts[4], vec!["a4".to_string()]);
    Ok(())
}

/// Record changes move `updated_at` but never `last_turn_at`; a prompt and its turn do.
#[tokio::test]
async fn only_turns_move_last_turn_at() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    assert_eq!(a.last_turn_at, None, "a new agent has run no turn");

    e.call("agent.set_model", json!({"id": a.id, "model": "m2"}))
        .await?;
    e.call("agent.set_mode", json!({"id": a.id, "mode": "plan"}))
        .await?;
    e.call("agent.rename", json!({"id": a.id, "title": "renamed"}))
        .await?;
    e.call(
        "agent.tab.set",
        json!({"id": a.id, "client": "c1", "open": true}),
    )
    .await?;
    let edited: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(edited.last_turn_at, None, "record edits are not turns");

    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    let done = e.wait(&a.id).await?;
    let turned = done.last_turn_at.expect("a turn sets last_turn_at");
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage)[0].created_at;
    let end = of_kind(&items, TimelineKind::TurnEnd)
        .last()
        .map(|i| i.created_at)
        .expect("the turn ends");
    assert!(turned >= user, "stamped no earlier than the prompt");
    assert!(turned >= end, "the turn end stamps it too");

    // A rename after the turn keeps the turn's stamp.
    e.call("agent.rename", json!({"id": a.id, "title": "again"}))
        .await?;
    let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(after.last_turn_at, Some(turned));
    Ok(())
}

/// A prompt sets `last_user_message_at`, the time the workspace's "last prompt" sort reads; the
/// turn it starts sets `last_turn_at` only, and record edits never touch either.
#[tokio::test]
async fn a_prompt_sets_last_user_message_at() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    assert_eq!(a.last_user_message_at, None, "a new agent has no prompt");

    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    let done = e.wait(&a.id).await?;
    let prompted = done
        .last_user_message_at
        .expect("a prompt sets last_user_message_at");
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage)[0].created_at;
    assert!(prompted >= user, "stamped no earlier than the prompt row");

    e.call("agent.rename", json!({"id": a.id, "title": "again"}))
        .await?;
    let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(
        after.last_user_message_at,
        Some(prompted),
        "a rename keeps the prompt's stamp"
    );
    Ok(())
}

/// A device prompt as the daemon's connection records it.
fn phone_origin(via_host: Option<&str>) -> paseo_core::origin::MessageOrigin {
    paseo_core::origin::MessageOrigin {
        kind: "device".into(),
        device: Some(paseo_core::origin::OriginDevice {
            name: Some("Mo's iPhone".into()),
            kind: "ios".into(),
            platform: Some("ios".into()),
            app_version: Some("0.20.0".into()),
        }),
        client_id: Some("cid_phone".into()),
        via_host: via_host.map(str::to_owned),
        account_id: Some("owner".into()),
        ..Default::default()
    }
}

/// Every user message keeps who sent it on its timeline item, and `agent.origin` reads it
/// back: a device (routed through another host), a schedule, another agent, and a client
/// that did not describe itself. The provider is never told.
#[tokio::test]
async fn user_messages_record_their_origin() -> anyhow::Result<()> {
    use paseo_core::origin::{self, MessageOrigin};

    let e = env().await?;
    let a = e.create(None).await?;
    let origin_of = |params: Value| e.call("agent.origin", params);

    // A device, forwarded here by another cluster host.
    let prompt = e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "from the phone"}),
    );
    origin::scope(Some(phone_origin(Some("hst_m2"))), prompt).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(got["kind"], "device", "{got}");
    assert_eq!(
        got["device"],
        json!({"name": "Mo's iPhone", "kind": "ios", "platform": "ios", "app_version": "0.20.0"})
    );
    assert_eq!(got["via_host"], "hst_m2");
    assert_eq!(got["client_id"], "cid_phone");
    assert_eq!(got["account_id"], "owner");
    assert!(got["sent_at"].as_i64().is_some_and(|t| t > 0), "{got}");
    let phone_msg = got["message_id"].as_str().unwrap_or_default().to_string();
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage);
    assert_eq!(user[0].id, phone_msg);
    assert_eq!(user[0].data["text"], "from the phone", "not in the text");
    let log = std::fs::read_to_string(e.dir.path().join("acp.log"))?;
    assert!(
        log.contains("from the phone") && !log.contains("iPhone") && !log.contains("cid_phone"),
        "the provider must not see the origin"
    );

    // A schedule's firing (heartbeats too) queues as the daemon itself.
    let queued = e.ctx.call_local(
        Caller::Internal,
        "agent.queue_prompt",
        json!({"id": a.id, "text": "nightly", "sender": "schedule:nightly"}),
        None,
        None,
    );
    origin::scope(Some(MessageOrigin::source("schedule", "sch_1")), queued).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(
        (&got["kind"], &got["source_id"]),
        (&json!("schedule"), &json!("sch_1"))
    );
    assert!(got.get("device").is_none(), "{got}");

    // A client that sent no device kind (an older app).
    let old = e.call("agent.prompt", json!({"id": a.id, "text": "old app"}));
    let unknown = MessageOrigin {
        kind: "device".into(),
        client_id: Some("cid_old".into()),
        ..Default::default()
    };
    origin::scope(Some(unknown), old).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(got["device"], Value::Null, "{got}");
    assert_eq!(got["reason"], "unknown device");

    // An earlier message by its id.
    let got = origin_of(json!({"agent_id": a.id, "message_id": phone_msg})).await?;
    assert_eq!(got["device"]["name"], "Mo's iPhone");
    let missing = origin_of(json!({"agent_id": a.id, "message_id": "itm_missing"})).await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

    // Another agent prompts its child; the child asks with no arguments.
    let parent = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let child = call_as(
        &e.ctx,
        &parent,
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake"}),
    )
    .await?;
    let child_id = child["id"].as_str().unwrap_or_default().to_string();
    call_as(
        &e.ctx,
        &parent,
        "agent.prompt",
        json!({"id": child_id, "text": "do the thing"}),
    )
    .await?;
    e.wait(&child_id).await?;
    let me = Caller::Agent {
        name: "child".into(),
        agent_id: child_id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let got = call_as(&e.ctx, &me, "agent.origin", json!({})).await?;
    assert_eq!(got["kind"], "agent", "{got}");
    assert_eq!(
        got["source_id"],
        json!(paseo_core::agent_ref(&e.ctx.host_id, &a.id))
    );
    // A client names the agent; an agent out of scope may not look.
    let stranger = Caller::Agent {
        name: "y".into(),
        agent_id: "agt_y".into(),
        workspace_id: "wsp_other".into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = call_as(&e.ctx, &stranger, "agent.origin", json!({"agent_id": a.id})).await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    let need_id = origin_of(json!({})).await;
    assert_eq!(need_id.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

/// The origin crosses the holder connection with the prompt it belongs to.
#[cfg(unix)]
#[tokio::test]
async fn a_prompt_through_the_holder_keeps_its_origin() -> anyhow::Result<()> {
    use paseo_agents::{Agents, holder};

    let env = env().await?;
    let agent = env.create(None).await?;
    let agents = env.ctx.services.get::<Agents>().expect("agent runtime");
    let serving = tokio::spawn(holder::Listener::bind(agents)?.serve());
    let mut controller = holder::Controller::connect(env.dir.path()).await?;
    let caller = phone();
    let prompt = controller.prompt(&agent.id, "via the holder".into(), vec![], None, &caller);
    paseo_core::origin::scope(Some(phone_origin(None)), prompt).await?;
    env.wait(&agent.id).await?;
    let got = env
        .call("agent.origin", json!({"agent_id": agent.id}))
        .await?;
    assert_eq!(got["device"]["kind"], "ios", "{got}");
    assert_eq!(got["client_id"], "cid_phone");
    assert_eq!(got["account_id"], "owner");
    assert!(got.get("via_host").is_none(), "{got}");
    serving.abort();
    Ok(())
}

#[tokio::test]
async fn overlapping_reviews_keep_the_agent_blocked_until_both_are_answered() -> anyhow::Result<()>
{
    let e = env().await?;
    let mut directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let a = e.create(Some("parallel permission")).await?;
    let rows = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = directory.events.next().await {
            if let SubEvent::Delta { delta, .. } = event
                && let Some(rows) = delta["item"]["pending_permissions"].as_array()
                && rows.len() == 2
            {
                return Ok(rows.clone());
            }
        }
        Err(anyhow::anyhow!("agents ended before both requests arrived"))
    })
    .await??;
    let request = |call: &str| {
        rows.iter()
            .find(|p| p["tool_call_id"] == call)
            .map(|p| p["request_id"].clone())
            .unwrap_or_default()
    };
    let first = json!({"id":a.id,"request_id":request("p1"),"behavior":"allow","selected_action_id":"allow"});
    e.call("agent.permission.decide", first.clone()).await?;
    assert!(e.call("agent.permission.decide", first).await.is_err());
    let second = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?
        .snapshot
        .unwrap_or_default();
    assert_eq!(second[0]["status"], "blocked");
    assert_eq!(
        second[0]["pending_permissions"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        second[0]["pending_permissions"][0]["request_id"],
        request("p2")
    );
    e.call(
        "agent.permission.decide",
        json!({"id":a.id,"request_id":request("p2"),"behavior":"deny"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

/// An agent an agent creates is hidden unless it says otherwise; it does not inherit the flag,
/// and user agents are not hidden. `agent.hidden.set` changes it, and the change is stored.
#[tokio::test]
async fn an_agent_an_agent_creates_is_hidden_until_shown() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "hidden": true}),
        )
        .await?;
    assert_eq!(parent["hidden"], json!(true), "{parent}");
    let user = e.create(None).await?;
    assert!(
        serde_json::to_value(&user)?.get("hidden").is_none(),
        "a user's agent is shown"
    );
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: user.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let as_agent = |params: Value| {
        e.ctx
            .call_local(me.clone(), "agent.create", params, None, None)
    };
    let child = as_agent(json!({"workspace_id": WS, "provider": "fake"})).await?;
    assert_eq!(child["hidden"], json!(true), "{child}");
    let asked = as_agent(json!({"workspace_id": WS, "provider": "fake", "hidden": false})).await?;
    assert!(asked.get("hidden").is_none(), "{asked}");

    let child_id = child["id"].as_str().unwrap().to_string();
    let listed = e.call("agent.list", json!({})).await?;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == child_id && a["hidden"] == json!(true)),
        "lists keep hidden agents: {listed}"
    );

    let shown = e
        .call("agent.hidden.set", json!({"id": child_id, "hidden": false}))
        .await?;
    assert!(shown.get("hidden").is_none(), "{shown}");
    let got = e.call("agent.get", json!({"id": child_id})).await?;
    assert!(got.get("hidden").is_none(), "{got}");
    let saved: String = e
        .ctx
        .db
        .call({
            let id = child_id.clone();
            move |c| Ok(c.query_row("SELECT json FROM agents WHERE id=?1", [id], |r| r.get(0))?)
        })
        .await?;
    assert!(!saved.contains("\"hidden\""), "{saved}");
    for id in [&parent["id"], &child["id"], &asked["id"]] {
        e.wait(id.as_str().unwrap()).await?;
    }
    e.wait(&user.id).await?;
    Ok(())
}

#[tokio::test]
async fn background_agents_are_listed_only_on_request() -> anyhow::Result<()> {
    let e = env().await?;
    let background = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "background": true}),
        )
        .await?;
    assert_eq!(background["background"], json!(true));
    let visible = e.create(None).await?;
    assert!(
        serde_json::to_value(&visible)?.get("background").is_none(),
        "a foreground agent omits the flag"
    );
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap().to_string())
            .collect()
    };
    let background_id = background["id"].as_str().unwrap().to_string();

    let default = e.call("agent.list", json!({})).await?;
    assert!(!ids(&default).contains(&background_id), "{default}");
    assert!(ids(&default).contains(&visible.id), "{default}");

    let all = e
        .call("agent.list", json!({"include_background": true}))
        .await?;
    assert!(ids(&all).contains(&background_id), "{all}");
    assert!(ids(&all).contains(&visible.id), "{all}");
    e.wait(&visible.id).await?;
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
    let rows = first?;
    assert_eq!(rows, second?);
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
