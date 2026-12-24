//! The default native Codex adapter against a scripted
//! `codex app-server` (`tests/fixtures/fake_codex.rs`), through the
//! registry on a real `Ctx`: no Codex, no model calls.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx};
use paseo_protocol::types::{
    Agent, AgentStatus, TimelineItem, TimelineKind, Workspace, WorkspaceKind,
};
use serde_json::{Value, json};

const WS: &str = "wks_1";

struct FakeWorkspaces(PathBuf);

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        if id != WS {
            return Err(ApiError::not_found(format!("no workspace {id}")));
        }
        Ok(Workspace {
            id: id.into(),
            project_id: "prj_1".into(),
            kind: WorkspaceKind::Main,
            path: self.0.to_string_lossy().into_owned(),
            title: "repo".into(),
            jj: None,
            bookmark: None,
            populate: None,
            caches: Vec::new(),
            archived: false,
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

async fn env() -> anyhow::Result<Env> {
    env_with("").await
}

/// [`env`] with extra `[agents]` settings (`key = value` lines).
async fn env_with(agents: &str) -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let bin = env!("CARGO_BIN_EXE_paseo-fake-codex");
    std::fs::create_dir_all(home.join("repo"))?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n{agents}\n[agents.providers.codex]\nenv = {{ CODEX_PATH = {bin:?}, FAKE_CODEX_LOG = {:?} }}\n",
            home.join("codex.log").to_string_lossy()
        ),
    )?;
    boot(dir, Db::open_in_memory()?).await
}

async fn boot(dir: tempfile::TempDir, db: Db) -> anyhow::Result<Env> {
    let home = dir.path();
    let mut config = Config::load(home)?;
    // Not the default address: a daemon running on this machine listens there, and the agents
    // these tests start would call it with their test tokens.
    config.server.listen = "127.0.0.1:1".into();
    let ctx = Ctx::with_db(config, db)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces(home.join("repo")));
    ctx.services.put(ws);
    let mut reg = ctx.new_registry();
    paseo_agents::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_agents::start(&ctx).await?;
    Ok(Env { dir, ctx })
}

impl Env {
    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        let phone = Caller::client("phone");
        self.ctx.call_local(phone, method, params, None, None).await
    }

    async fn create(&self, prompt: &str) -> anyhow::Result<Agent> {
        self.create_on("codex", prompt).await
    }

    async fn create_on(&self, provider: &str, prompt: &str) -> anyhow::Result<Agent> {
        let p = json!({"workspace_id": WS, "provider": provider, "prompt": prompt});
        Ok(serde_json::from_value(self.call("agent.create", p).await?)?)
    }

    /// The agent once it stops running. A turn still running at the end is an error: a test
    /// that read on would see half a reply.
    async fn wait(&self, id: &str) -> anyhow::Result<Agent> {
        let agent: Agent = serde_json::from_value(
            self.call("agent.wait", json!({"id": id, "timeout_ms": 60_000}))
                .await?,
        )?;
        anyhow::ensure!(
            !matches!(agent.status, AgentStatus::Running | AgentStatus::Starting),
            "agent {id} still {:?} after 60 s",
            agent.status
        );
        Ok(agent)
    }

    async fn items(&self, id: &str) -> anyhow::Result<Vec<TimelineItem>> {
        Ok(serde_json::from_value(
            self.call("agent.timeline.get", json!({"id": id})).await?,
        )?)
    }

    /// What the adapter sent the fake app-server.
    fn log(&self) -> Vec<Value> {
        read_log(self.dir.path())
    }
}

fn read_log(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("codex.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn sent<'a>(log: &'a [Value], method: &str) -> Vec<&'a Value> {
    log.iter().filter(|m| m["method"] == method).collect()
}

fn of_kind(items: &[TimelineItem], kind: TimelineKind) -> Vec<&TimelineItem> {
    items.iter().filter(|i| i.kind == kind).collect()
}

fn texts(items: &[TimelineItem], kind: TimelineKind) -> Vec<String> {
    of_kind(items, kind)
        .iter()
        .map(|i| i.data["text"].as_str().unwrap_or_default().to_string())
        .collect()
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

async fn turn_started(e: &Env) -> anyhow::Result<()> {
    let home = e.dir.path().to_path_buf();
    until("turn/start", || {
        read_log(&home).iter().any(|m| m["method"] == "turn/start")
    })
    .await
}

#[tokio::test]
async fn a_turn_streams_into_the_timeline() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hello").await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    for cap in ["steer", "background_tasks", "set_mode", "set_model"] {
        assert!(
            done.capabilities.contains(&cap.to_string()),
            "{cap}: {:?}",
            done.capabilities
        );
    }
    assert_eq!(done.mode.as_deref(), Some("auto"));
    assert_eq!(done.model.as_deref(), Some("gpt-fake"));

    let items = e.items(&a.id).await?;
    assert_eq!(texts(&items, TimelineKind::UserMessage), ["hello"]);
    assert_eq!(texts(&items, TimelineKind::Thought), ["thinking"]);
    assert_eq!(
        texts(&items, TimelineKind::AssistantMessage),
        ["echo: hello"]
    );
    let tools = of_kind(&items, TimelineKind::ToolCall);
    assert_eq!(tools.len(), 2, "{tools:?}");
    assert_eq!(tools[0].data["kind"], "execute");
    assert_eq!(tools[0].data["status"], "completed");
    assert_eq!(tools[0].data["input"]["command"], "ls");
    assert_eq!(tools[1].data["kind"], "edit");
    assert_eq!(tools[1].data["title"], "Edit /tmp/a.txt");
    let plan = of_kind(&items, TimelineKind::Plan);
    assert_eq!(plan[0].data["entries"][1]["status"], "in_progress");
    assert_eq!(
        of_kind(&items, TimelineKind::TurnEnd)[0].data["reason"],
        "end_turn"
    );

    let log = e.log();
    let init = sent(&log, "initialize");
    assert_eq!(init[0]["params"]["capabilities"]["experimentalApi"], true);
    assert_eq!(sent(&log, "initialized").len(), 1);
    // Both pages of the catalog.
    assert_eq!(sent(&log, "model/list").len(), 2);
    let start = sent(&log, "thread/start");
    assert_eq!(start[0]["params"]["approvalPolicy"], "on-request");
    assert_eq!(start[0]["params"]["sandbox"], "workspace-write");
    // The daemon's MCP server goes in as Codex config.
    assert!(
        start[0]["params"]["config"]["mcp_servers"]
            .as_object()
            .is_some_and(|m| !m.is_empty()),
        "{}",
        start[0]
    );
    let turn = sent(&log, "turn/start");
    assert_eq!(turn[0]["params"]["threadId"], "thread-1");
    assert_eq!(
        turn[0]["params"]["input"],
        json!([{"type": "text", "text": "hello", "text_elements": []}])
    );
    assert_eq!(turn[0]["params"]["sandboxPolicy"]["type"], "workspaceWrite");
    Ok(())
}

#[tokio::test]
async fn codex_speed_uses_the_advertised_tier_and_resets_on_model_change() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hello").await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let options = e.call("agent.options.list", json!({"id":a.id})).await?;
    let speed = options["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "service_tier")
        .unwrap();
    assert_eq!(speed["choices"][1]["id"], "priority");
    assert_eq!(speed["choices"][1]["name"], "Fast");
    e.call(
        "agent.set_option",
        json!({"id":a.id,"key":"service_tier","value":"priority"}),
    )
    .await?;
    e.call("agent.prompt", json!({"id":a.id,"text":"again"}))
        .await?;
    e.wait(&a.id).await?;
    e.call("agent.set_model", json!({"id":a.id,"model":"gpt-big"}))
        .await?;
    e.call("agent.prompt", json!({"id":a.id,"text":"next"}))
        .await?;
    e.wait(&a.id).await?;
    let log = e.log();
    let turns = sent(&log, "turn/start");
    assert_eq!(turns[0]["params"]["serviceTier"], "default");
    assert_eq!(turns[1]["params"]["serviceTier"], "priority");
    assert_eq!(turns[2]["params"]["serviceTier"], "default");
    Ok(())
}

#[tokio::test]
async fn codex_saved_modes_preserve_their_sandbox_and_unknown_modes_never_prompt()
-> anyhow::Result<()> {
    let create =
        |mode: &str| json!({"workspace_id":WS,"provider":"codex","mode":mode,"prompt":"hello"});
    for (mode, sandbox) in [
        ("agent", "workspaceWrite"),
        ("agent-full-access", "dangerFullAccess"),
        ("read-only", "readOnly"),
    ] {
        let e = env().await?;
        let agent: Agent = serde_json::from_value(e.call("agent.create", create(mode)).await?)?;
        let done = e.wait(&agent.id).await?;
        let log = e.log();
        let turns = sent(&log, "turn/start");
        assert_eq!(done.status, AgentStatus::Idle);
        assert_eq!(turns[0]["params"]["sandboxPolicy"]["type"], sandbox);
    }
    let e = env().await?;
    let refused = e.call("agent.create", create("unknown-policy")).await;
    assert_eq!(refused.err().map(|e| e.code), Some("bad_request".into()));
    assert!(sent(&e.log(), "turn/start").is_empty());
    Ok(())
}

/// What `provider.list` advertises for Codex: the default mode and the mode ids.
async fn advertised(e: &Env) -> anyhow::Result<(Value, Vec<String>)> {
    let list = e.call("provider.list", json!({"probe": false})).await?;
    let codex = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["id"] == "codex")
        .cloned()
        .unwrap_or_default();
    let modes = codex["modes"].as_array().into_iter().flatten();
    let ids = modes.filter_map(|m| m["id"].as_str().map(String::from));
    Ok((codex["default_mode"].clone(), ids.collect()))
}

// TS codex-app-server-agent.test.ts: the version gate, `approvalsReviewer` on `turn/start`,
// and the return to Default.
#[tokio::test]
async fn auto_review_is_advertised_and_routes_approvals_to_the_reviewer() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::write(e.dir.path().join("repo/codex-version"), "0.115.0")?;
    // Nothing is known about the installed Codex yet.
    assert_eq!(advertised(&e).await?.0, "auto");
    let a = e.create("hello").await?;
    // Advertised is what a client preselects; an agent without a mode still starts in Default.
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("auto"));
    let (default, modes) = advertised(&e).await?;
    assert_eq!(default, "auto-review");
    assert_eq!(modes, ["read-only", "auto", "auto-review", "full-access"]);

    for mode in ["auto-review", "auto"] {
        e.call("agent.set_mode", json!({"id": a.id, "mode": mode}))
            .await?;
        e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
            .await?;
        assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some(mode));
    }
    let log = e.log();
    let turns = sent(&log, "turn/start");
    let reviewers: Vec<&Value> = turns
        .iter()
        .map(|t| &t["params"]["approvalsReviewer"])
        .collect();
    assert_eq!(reviewers, ["user", "auto_review", "user"]);
    assert_eq!(turns[1]["params"]["approvalPolicy"], "on-request");
    assert_eq!(
        turns[1]["params"]["sandboxPolicy"]["type"],
        "workspaceWrite"
    );
    Ok(())
}

#[tokio::test]
async fn auto_review_is_hidden_when_codex_is_too_old() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::write(e.dir.path().join("repo/codex-version"), "0.114.9")?;
    let a = e.create("hello").await?;
    e.wait(&a.id).await?;
    let (default, modes) = advertised(&e).await?;
    assert_eq!(default, "auto");
    assert_eq!(modes, ["read-only", "auto", "full-access"]);
    let set = json!({"id": a.id, "mode": "auto-review"});
    assert!(e.call("agent.set_mode", set).await.is_err());
    Ok(())
}

// TS "parses %s thread/start response as auto-review mode". An agent that asks for Default
// gets the user as its reviewer whatever the Codex config says.
#[tokio::test]
async fn the_reviewer_a_thread_starts_with_is_read_back() -> anyhow::Result<()> {
    for (reviewer, asked, mode, sent_reviewer) in [
        ("auto_review", None, "auto-review", "auto_review"),
        ("guardian_subagent", None, "auto-review", "auto_review"),
        ("user", None, "auto", "user"),
        ("auto_review", Some("auto"), "auto", "user"),
    ] {
        let e = env().await?;
        let repo = e.dir.path().join("repo");
        std::fs::write(repo.join("codex-version"), "0.177.4")?;
        std::fs::write(repo.join("approvals-reviewer"), reviewer)?;
        let p = json!({"workspace_id": WS, "provider": "codex", "prompt": "hello", "mode": asked});
        let a: Agent = serde_json::from_value(e.call("agent.create", p).await?)?;
        let done = e.wait(&a.id).await?;
        assert_eq!(done.mode.as_deref(), Some(mode), "{reviewer} {asked:?}");
        let log = e.log();
        let turns = sent(&log, "turn/start");
        assert_eq!(turns[0]["params"]["approvalsReviewer"], sent_reviewer);
    }
    Ok(())
}

#[tokio::test]
async fn mode_model_and_effort_reach_the_next_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hello").await?;
    e.wait(&a.id).await?;

    let opts = e.call("agent.options.list", json!({"id": a.id})).await?;
    let ids: Vec<&str> = opts["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["id"].as_str())
        .collect();
    assert!(ids.contains(&"reasoning_effort"), "{opts}");

    e.call("agent.set_mode", json!({"id": a.id, "mode": "full-access"}))
        .await?;
    let set: Agent = serde_json::from_value(
        e.call("agent.set_model", json!({"id": a.id, "model": "gpt-big"}))
            .await?,
    )?;
    assert_eq!(set.model.as_deref(), Some("gpt-big"));
    let bad = e
        .call("agent.set_mode", json!({"id": a.id, "mode": "yolo"}))
        .await;
    assert!(bad.is_err());

    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.mode.as_deref(), Some("full-access"));
    let log = e.log();
    let turns = sent(&log, "turn/start");
    let last = &turns[turns.len() - 1]["params"];
    assert_eq!(last["model"], "gpt-big");
    // gpt-big has only `high`: the effort follows the model.
    assert_eq!(last["effort"], "high");
    assert_eq!(last["approvalPolicy"], "never");
    assert_eq!(last["sandboxPolicy"]["type"], "dangerFullAccess");
    Ok(())
}

#[tokio::test]
async fn bare_codex_model_uses_default_effort_and_unknown_model_is_rejected() -> anyhow::Result<()>
{
    let e = env().await?;
    let a = e.create("hello").await?;
    e.wait(&a.id).await?;

    let set: Agent = serde_json::from_value(
        e.call(
            "agent.set_model",
            json!({"id": a.id, "model": "gpt-6-luna"}),
        )
        .await?,
    )?;
    assert_eq!(set.model.as_deref(), Some("gpt-6-luna"));
    let options = e.call("agent.options.list", json!({"id": a.id})).await?;
    assert!(
        options["options"].as_array().unwrap().iter().any(|o| {
            o["id"] == "model"
                && o["current"] == "gpt-6-luna[medium]"
                && o["choices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["id"] == "gpt-6-luna")
        }),
        "{options}"
    );

    let unavailable = e
        .call(
            "agent.set_model",
            json!({"id": a.id, "model": "gpt-not-offered"}),
        )
        .await
        .expect_err("an unavailable model must fail");
    assert!(
        unavailable
            .message
            .contains("Codex does not offer model gpt-not-offered"),
        "{unavailable}"
    );
    Ok(())
}

#[tokio::test]
async fn creating_with_an_unoffered_codex_model_does_not_run_the_prompt() -> anyhow::Result<()> {
    let e = env().await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({
                "workspace_id": WS,
                "provider": "codex",
                "model": "gpt-not-offered",
                "prompt": "must not run"
            }),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    assert_eq!(done.model.as_deref(), Some("gpt-not-offered"));
    assert!(e.log().iter().all(|m| m["method"] != "turn/start"));
    let items = e.items(&a.id).await?;
    assert!(
        items.iter().any(|item| {
            item.kind == TimelineKind::Error
                && item.data.to_string().contains("gpt-not-offered")
                && item.data.to_string().contains("gpt-6-luna")
        }),
        "{items:#?}"
    );
    Ok(())
}

/// Without a model list there is nothing to check a model against. TS sends Codex the agent's
/// model on every turn, so it must not run on the default: at create, on resume and after
/// `agent.set_model`.
#[tokio::test]
async fn a_codex_model_runs_when_codex_cannot_list_its_models() -> anyhow::Result<()> {
    let e = env().await?;
    std::fs::write(e.dir.path().join("repo/no-models"), "")?;
    let last_turn_model = || {
        let turn = e
            .log()
            .into_iter()
            .rfind(|m| m["method"] == "turn/start")
            .expect("a turn");
        turn["params"]["model"].clone()
    };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "codex", "model": "gpt-custom", "prompt": "hello"}),
        )
        .await?,
    )?;
    let done = e.wait(&a.id).await?;
    assert_eq!(
        done.status,
        AgentStatus::Idle,
        "{:#?}",
        e.items(&a.id).await?
    );
    assert_eq!(done.model.as_deref(), Some("gpt-custom"));
    assert_eq!(last_turn_model(), "gpt-custom");

    e.call("agent.session.reload", json!({"id": a.id})).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    let resumed = e.wait(&a.id).await?;
    assert_eq!(resumed.status, AgentStatus::Idle);
    assert_eq!(resumed.model.as_deref(), Some("gpt-custom"));
    assert_eq!(last_turn_model(), "gpt-custom");

    e.call(
        "agent.set_model",
        json!({"id": a.id, "model": "gpt-custom-2"}),
    )
    .await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "once more"}))
        .await?;
    let switched = e.wait(&a.id).await?;
    assert_eq!(switched.model.as_deref(), Some("gpt-custom-2"));
    assert_eq!(last_turn_model(), "gpt-custom-2");
    Ok(())
}

#[tokio::test]
async fn bare_and_bracketed_codex_models_start_without_fallback() -> anyhow::Result<()> {
    for (input, expected_model, expected_effort) in [
        ("gpt-6-luna", "gpt-6-luna", "medium"),
        ("gpt-6-luna[low]", "gpt-6-luna", "low"),
    ] {
        let e = env().await?;
        let a: Agent = serde_json::from_value(
            e.call(
                "agent.create",
                json!({"workspace_id": WS, "provider": "codex", "model": input, "prompt": "hello"}),
            )
            .await?,
        )?;
        let done = e.wait(&a.id).await?;
        assert_eq!(done.status, AgentStatus::Idle, "{input}: {done:?}");
        let normalized_model = format!("{expected_model}[{expected_effort}]");
        assert_eq!(
            done.model.as_deref(),
            Some(normalized_model.as_str()),
            "{input}: {done:?}"
        );
        let starts: Vec<Value> = e
            .log()
            .into_iter()
            .filter(|m| m["method"] == "turn/start")
            .collect();
        assert_eq!(starts.len(), 1, "{input}: {:?}", e.log());
        assert_eq!(
            starts[0]["params"]["model"], expected_model,
            "{input}: {:?}",
            starts[0]
        );
        assert_eq!(
            starts[0]["params"]["effort"], expected_effort,
            "{input}: {:?}",
            starts[0]
        );
        let options = e.call("agent.options.list", json!({"id": a.id})).await?;
        let selected = options["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == "model")
            .expect("model option");
        assert_eq!(
            selected["current"],
            format!("{expected_model}[{expected_effort}]")
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancel_interrupts_the_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hang here").await?;
    turn_started(&e).await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert_eq!(
        of_kind(&items, TimelineKind::TurnEnd)[0].data["reason"],
        "cancelled"
    );
    let log = e.log();
    let int = sent(&log, "turn/interrupt");
    assert_eq!(int.len(), 1);
    assert_eq!(int[0]["params"]["turnId"], "turn-1");
    Ok(())
}

/// The `turnId` of each `turn/interrupt` the fake app-server received.
fn interrupted(e: &Env) -> Vec<Value> {
    sent(&e.log(), "turn/interrupt")
        .iter()
        .map(|m| m["params"]["turnId"].clone())
        .collect()
}

async fn stop(e: &Env, id: &str) -> anyhow::Result<()> {
    e.call("agent.cancel", json!({"id": id})).await?;
    Ok(())
}

async fn status(e: &Env, id: &str) -> anyhow::Result<Value> {
    Ok(e.call("agent.get", json!({"id": id})).await?["status"].clone())
}

async fn assert_stopped(e: &Env, id: &str) -> anyhow::Result<()> {
    assert_eq!(e.wait(id).await?.status, AgentStatus::Idle);
    let items = e.items(id).await?;
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(
        ends.last().map(|i| &i.data["reason"]),
        Some(&json!("cancelled"))
    );
    Ok(())
}

/// The TS second Stop wait (`FORCE_INTERRUPT_MIN_ELAPSED_MS`) and a margin.
const SECOND_STOP_AFTER: Duration = Duration::from_millis(2_200);

// agent-manager.test.ts "second cancelAgentRun escalates to
// session.forceInterrupt()" and codex-app-server-agent.test.ts "second Stop
// terminates hung app-server ... and resumes in fresh process".
#[tokio::test]
async fn second_stop_ends_a_hung_app_server_and_the_next_prompt_resumes() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("stuck hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    until("turn/interrupt", || !interrupted(&e).is_empty()).await?;
    // A repeat within the wait joins the first Stop.
    stop(&e, &a.id).await?;
    tokio::time::sleep(SECOND_STOP_AFTER).await;
    assert_eq!(status(&e, &a.id).await?, "running");
    assert_eq!(interrupted(&e), vec![json!("turn-1")]);

    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e).len(), 1);
    assert_eq!(sent(&e.log(), "initialize").len(), 1);

    // The next prompt resumes the thread in a new app-server.
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let log = e.log();
    assert_eq!(sent(&log, "initialize").len(), 2);
    let resume = sent(&log, "thread/resume");
    assert_eq!(resume.len(), 1);
    assert_eq!(resume[0]["params"]["threadId"], "thread-1");
    let items = e.items(&a.id).await?;
    assert_eq!(
        texts(&items, TimelineKind::AssistantMessage)
            .last()
            .map(String::as_str),
        Some("echo: hi")
    );
    Ok(())
}

// "fast double-tap Stop at 100ms on a healthy 1-second abort joins first
// Stop without killing app-server".
#[tokio::test]
async fn a_fast_second_stop_joins_a_slow_interrupt() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("slow hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    until("turn/interrupt", || !interrupted(&e).is_empty()).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e), vec![json!("turn-1")]);

    // The follow-up runs on the same app-server.
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let log = e.log();
    assert_eq!(sent(&log, "initialize").len(), 1);
    assert_eq!(sent(&log, "turn/start").len(), 2);
    Ok(())
}

// "cancels startup with empty turnId before turn/started arrives".
#[tokio::test]
async fn stop_before_turn_started_interrupts_the_active_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("unstarted hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e), vec![json!("")]);
    Ok(())
}

// "does not treat no active turn to interrupt during startup as idle".
#[tokio::test]
async fn an_early_interrupt_older_codex_refuses_is_sent_again_once_the_turn_starts()
-> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("legacy unstarted hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e), vec![json!(""), json!("turn-1")]);
    Ok(())
}

// "retries turn/interrupt once on active turn id mismatch without killing".
#[tokio::test]
async fn an_interrupt_naming_the_wrong_turn_is_sent_again_for_the_active_one() -> anyhow::Result<()>
{
    let e = env().await?;
    let a = e.create("mismatch hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e), vec![json!("turn-1"), json!("turn-1-b")]);
    assert_eq!(sent(&e.log(), "initialize").len(), 1);
    Ok(())
}

// "does not kill app-server on a transient turn/interrupt RPC error"; a
// later Stop escalates, as TS's after a refused one.
#[tokio::test]
async fn a_failed_interrupt_keeps_the_app_server_until_a_second_stop() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("flaky hang").await?;
    turn_started(&e).await?;
    stop(&e, &a.id).await?;
    until("turn/interrupt", || !interrupted(&e).is_empty()).await?;
    tokio::time::sleep(SECOND_STOP_AFTER).await;
    assert_eq!(status(&e, &a.id).await?, "running");
    stop(&e, &a.id).await?;
    assert_stopped(&e, &a.id).await?;
    assert_eq!(interrupted(&e).len(), 1);
    Ok(())
}

#[tokio::test]
async fn steer_goes_into_the_running_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hang first").await?;
    turn_started(&e).await?;
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "nudge"}))
        .await?;
    assert_eq!(r, json!({"steered": true}));
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "please finish"}))
        .await?;
    assert_eq!(r, json!({"steered": true}));
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);

    let log = e.log();
    let steers = sent(&log, "turn/steer");
    assert_eq!(steers.len(), 2);
    assert_eq!(steers[0]["params"]["expectedTurnId"], "turn-1");
    let items = e.items(&a.id).await?;
    let assistant = texts(&items, TimelineKind::AssistantMessage).join("|");
    let previous = items
        .iter()
        .find(|i| i.data["text"] == "previous output")
        .unwrap();
    assert!(previous.data["answer_to_steers"].is_null());
    for (steer, text) in steers.iter().zip(["nudge", "please finish"]) {
        let id = &steer["params"]["clientUserMessageId"];
        assert!(id.is_string());
        assert!(
            items
                .iter()
                .any(|i| i.data["text"] == text && i.data["steer_id"] == *id)
        );
        assert!(
            items
                .iter()
                .any(|i| i.data["text"] == format!("steered: {text}")
                    && i.data["answer_to_steers"] == json!([id]))
        );
    }
    assert!(assistant.contains("steered: nudge"), "{assistant}");
    assert!(assistant.contains("steered: please finish"), "{assistant}");

    // No turn running: the steer goes out as a prompt.
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "later"}))
        .await?;
    assert_eq!(r["steered"], false);
    e.wait(&a.id).await?;
    assert_eq!(sent(&e.log(), "turn/start").len(), 2);
    Ok(())
}

#[tokio::test]
async fn steers_sent_while_a_turn_cancels_run_in_send_order() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hang first").await?;
    turn_started(&e).await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    // The cancelled turn no longer takes steers, so each one is a prompt
    // queued behind it, and the queue keeps the order they were sent in.
    for w in ["one", "two", "three"] {
        let r = e
            .call(
                "agent.steer",
                json!({"id": a.id, "text": format!("steer {w}")}),
            )
            .await?;
        assert_eq!(r["steered"], false, "{r}");
    }
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let users = texts(&items, TimelineKind::UserMessage);
    assert_eq!(
        users,
        ["hang first", "steer one", "steer two", "steer three"]
    );
    Ok(())
}

#[tokio::test]
async fn codex_provider_parity_withdrawn_sibling() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("withdraw sibling").await?;
    let wait_for = async |count: usize, title: &str| -> anyhow::Result<Value> {
        for _ in 0..200 {
            let requests = e.call("agent.permissions", json!({"id":a.id})).await?;
            if let Some(list) = requests.as_array()
                && list.len() == count
                && let Some(request) = list.iter().find(|p| p["title"] == title)
            {
                return Ok(request["request_id"].clone());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::bail!("expected {count} pending including {title}")
    };
    let sibling = wait_for(2, "sibling").await?;
    let deny = wait_for(2, "deny").await?;
    let answer = |id: Value, option: &str| json!({"id":a.id,"request_id":id,"option_id":option});
    e.call("agent.permission.respond", answer(deny, "decline"))
        .await?;
    let remaining = wait_for(1, "remaining").await?;
    assert!(
        e.call("agent.permission.respond", answer(sibling, "accept"))
            .await
            .is_err()
    );
    e.call("agent.permission.respond", answer(remaining, "accept"))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn command_approval_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("needs permission").await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    assert_eq!(perm.data["title"], "rm -rf build");
    let options: Vec<&str> = perm.data["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["id"].as_str())
        .collect();
    assert_eq!(options, ["accept", "acceptForSession", "decline"]);
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "acceptForSession"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    assert_eq!(
        texts(&items, TimelineKind::AssistantMessage),
        ["decision: acceptForSession"]
    );
    Ok(())
}

/// Deny the agent's one pending permission and wait for its turn to end.
async fn deny_pending(e: &Env, id: &str) -> anyhow::Result<()> {
    assert_eq!(e.wait(id).await?.status, AgentStatus::Blocked);
    let items = e.items(id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    e.call(
        "agent.permission.respond",
        json!({"id": id, "request_id": perm.data["request_id"], "option_id": "decline"}),
    )
    .await?;
    assert_eq!(e.wait(id).await?.status, AgentStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn tool_policy_keeps_the_refusal_on_a_declined_command_or_patch() -> anyhow::Result<()> {
    for prompt in ["deny me", "deny me a patch"] {
        let e = env().await?;
        let a: Agent = serde_json::from_value(
            e.call(
                "agent.create",
                json!({
                    "workspace_id": WS, "provider":"codex", "prompt":prompt,
                    "tool_policy":{"preapproved":[], "unmatched":"deny", "deny_message":"Skip it."}
                }),
            )
            .await?,
        )?;
        assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
        let items = e.items(&a.id).await?;
        assert!(of_kind(&items, TimelineKind::Permission).is_empty());
        let calls = of_kind(&items, TimelineKind::ToolCall);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data["error"], "Skip it.", "{prompt}");
    }
    Ok(())
}

/// TS: "denying a $kind leaves one failed row". Codex settles the declined item without a
/// reason, so the row keeps the denial's.
#[tokio::test]
async fn denying_a_command_or_patch_leaves_one_failed_row() -> anyhow::Result<()> {
    for (prompt, id) in [("deny me", "cmd-deny"), ("deny me a patch", "patch-deny")] {
        let e = env().await?;
        let a = e.create(prompt).await?;
        deny_pending(&e, &a.id).await?;
        let items = e.items(&a.id).await?;
        let calls = of_kind(&items, TimelineKind::ToolCall);
        assert_eq!(calls.len(), 1, "{prompt}: {calls:?}");
        assert_eq!(calls[0].data["tool_call_id"], id);
        assert_eq!(calls[0].data["status"], "failed");
        assert_eq!(calls[0].data["error"], "Permission denied", "{prompt}");
    }
    Ok(())
}

/// TS: "an unsettled denial reason does not carry into the next turn".
#[tokio::test]
async fn an_unsettled_denial_does_not_carry_into_the_next_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("deny me but leave it").await?;
    deny_pending(&e, &a.id).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "settle it"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let calls = of_kind(&items, TimelineKind::ToolCall);
    let settled = calls.last().expect("the declined command's row");
    assert_eq!(settled.data["tool_call_id"], "cmd-deny");
    assert_eq!(settled.data["status"], "failed");
    assert_eq!(settled.data["error"], "Tool call failed");
    Ok(())
}

#[tokio::test]
async fn user_input_questions_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("ask a question").await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    assert_eq!(perm.data["question"], true);
    let qs = &perm.data["detail"]["questions"];
    assert_eq!(qs.as_array().map(Vec::len), Some(2), "{qs}");
    assert_eq!(qs[0]["question"], "Which color?");
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "submit",
               "answers": {"Which color?": "blue", "Your name?": "Mo"}}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let said = texts(&items, TimelineKind::AssistantMessage);
    let answers: Value = serde_json::from_str(
        said.last()
            .and_then(|s| s.strip_prefix("answers: "))
            .unwrap_or("null"),
    )?;
    assert_eq!(
        answers,
        json!({"color": {"answers": ["blue"]}, "name": {"answers": ["Mo"]}})
    );
    Ok(())
}

#[tokio::test]
async fn background_tasks_are_listed_and_stopped() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("run it in the background").await?;
    e.wait(&a.id).await?;
    let mut sub = e
        .ctx
        .subscribe_local(
            Caller::client("phone"),
            "agent.tasks",
            json!({"id": a.id}),
            None,
        )
        .await?;
    // The adapter lists the task after the turn ends: wait for the topic to deliver it.
    let mut current = sub.snapshot.clone().unwrap_or(json!([]));
    while current.as_array().is_some_and(|a| a.is_empty()) {
        current = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = sub.events.next().await {
                if let paseo_core::SubEvent::Delta { delta, .. } = ev {
                    return Some(delta);
                }
            }
            None
        })
        .await?
        .ok_or_else(|| anyhow::anyhow!("subscription ended"))?;
    }
    let tasks = e.call("agent.tasks", json!({"id": a.id})).await?;
    let listed = tasks["tasks"].as_array().cloned().unwrap_or_default();
    assert_eq!(listed.len(), 1, "{tasks}");
    assert!(
        listed[0]["started_at"].as_i64().is_some_and(|t| t > 0),
        "{tasks}"
    );
    assert_eq!(
        json!({"tasks": [strip_started(&listed[0])]}),
        json!({"tasks": [{"id": "bg1", "kind": "shell", "can_stop": true, "command": "sleep 100", "cwd": "/tmp", "pid": 4242}]})
    );
    assert_eq!(current, json!([listed[0].clone()]));
    let missing = e
        .call("agent.task.stop", json!({"id": a.id, "task_id": "nope"}))
        .await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));
    let r = e
        .call("agent.task.stop", json!({"id": a.id, "task_id": "bg1"}))
        .await?;
    assert_eq!(r, json!({"ok": true}));
    let tasks = e.call("agent.tasks", json!({"id": a.id})).await?;
    assert_eq!(tasks, json!({"tasks": []}));
    // The topic delivers the emptied list.
    let delta = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sub.events.next().await {
            if let paseo_core::SubEvent::Delta { delta, .. } = ev
                && delta == json!([])
            {
                return Some(delta);
            }
        }
        None
    })
    .await?;
    assert_eq!(delta, Some(json!([])));
    let log = e.log();
    let term = sent(&log, "thread/backgroundTerminals/terminate");
    assert_eq!(
        term.last().map(|m| &m["params"]["processId"]),
        Some(&json!("bg1"))
    );
    // Stopping all with none left is fine.
    e.call("agent.task.stop", json!({"id": a.id})).await?;
    Ok(())
}

/// Waits until the agent lists `n` background tasks.
async fn tasks_listed(e: &Env, id: &str, n: usize) -> anyhow::Result<()> {
    for _ in 0..200 {
        let tasks = e.call("agent.tasks", json!({"id": id})).await?;
        if tasks["tasks"].as_array().map(Vec::len) == Some(n) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("agent {id} never listed {n} background task(s)")
}

/// Like TS's `canStopRuntime`: an idle adapter whose session still runs background tasks is
/// not stopped, since the tasks would die with it. Once they end, idle stop applies again.
#[tokio::test]
async fn idle_stop_spares_an_adapter_with_background_tasks() -> anyhow::Result<()> {
    let e = env_with("idle_stop_secs = 1\n").await?;
    let procs = || -> i64 {
        e.ctx
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))
            .unwrap_or(-1)
    };
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents installed");
    let a = e.create("run it in the background").await?;
    e.wait(&a.id).await?;
    tasks_listed(&e, &a.id, 1).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    agents.stop_idle().await;
    assert_eq!(
        procs(),
        1,
        "the adapter holding a background task was stopped"
    );
    tasks_listed(&e, &a.id, 1).await?;

    e.call("agent.task.stop", json!({"id": a.id, "task_id": "bg1"}))
        .await?;
    tasks_listed(&e, &a.id, 0).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    agents.stop_idle().await;
    until("idle adapter stopped once its tasks ended", || procs() == 0).await?;
    Ok(())
}

/// TS idle-runtime-cleanup "repeated provider errors retry without postponing an already idle
/// runtime": a failed safety probe skips the sweep but keeps the idle clock, so the first
/// sweep whose probe succeeds stops the adapter without waiting a fresh idle period.
#[tokio::test]
async fn idle_stop_retries_a_failed_probe_without_restarting_the_idle_period() -> anyhow::Result<()>
{
    let e = env_with("idle_stop_secs = 1\n").await?;
    let procs = || -> i64 {
        e.ctx
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM agent_processes", [], |r| r.get(0))?))
            .unwrap_or(-1)
    };
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents installed");
    let a = e.create("hello").await?;
    e.wait(&a.id).await?;
    let flag = e.dir.path().join("repo/probe-fails");
    std::fs::write(&flag, "")?;
    // The daemon also sweeps every half second; each of those probes fails too.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    agents.stop_idle().await;
    assert_eq!(procs(), 1, "an adapter whose probe failed was stopped");
    std::fs::remove_file(&flag)?;
    // A failure that restarted the idle period would hold the adapter for
    // another second after the first successful probe.
    let removed = std::time::Instant::now();
    while procs() != 0 && removed.elapsed() < Duration::from_millis(900) {
        agents.stop_idle().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        procs(),
        0,
        "a failed probe restarted the idle period of an already idle adapter"
    );
    Ok(())
}

/// Like TS's `backgroundWork.count` on the agent: the record carries how many background tasks
/// run, so clients can count them without listing them.
#[tokio::test]
async fn the_agent_record_counts_its_background_tasks() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("run it in the background").await?;
    e.wait(&a.id).await?;
    tasks_listed(&e, &a.id, 1).await?;
    let count = || async {
        let agent = e.call("agent.get", json!({"id": a.id})).await?;
        anyhow::Ok(agent["background_tasks"].clone())
    };
    let mut seen = Value::Null;
    for _ in 0..200 {
        seen = count().await?;
        if seen == json!(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(seen, json!(1));
    e.call("agent.task.stop", json!({"id": a.id, "task_id": "bg1"}))
        .await?;
    for _ in 0..200 {
        seen = count().await?;
        if seen.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(seen, Value::Null, "a zero count is left out");
    Ok(())
}

/// A listed task without its daemon-stamped `started_at`.
fn strip_started(task: &Value) -> Value {
    let mut t = task.clone();
    if let Some(o) = t.as_object_mut() {
        o.remove("started_at");
    }
    t
}

#[tokio::test]
async fn a_failed_turn_is_an_error() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("fail please").await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    let items = e.items(&a.id).await?;
    let err = of_kind(&items, TimelineKind::Error);
    assert!(
        err.iter().any(|i| i.data["message"]
            .as_str()
            .is_some_and(|m| m.contains("boom"))),
        "{err:?}"
    );
    Ok(())
}

async fn import_thread(name: Option<&str>, history: bool) -> anyhow::Result<(Env, Agent)> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo)?;
    if let Some(name) = name {
        std::fs::write(repo.join("thread-name"), name)?;
    }
    if !history {
        std::fs::write(repo.join("no-history"), "")?;
    }
    let codex_home = home.join("codex-home");
    let day = codex_home.join("sessions/2026/12/19");
    std::fs::create_dir_all(&day)?;
    let meta = json!({"type": "session_meta",
        "payload": {"id": "thread-named", "cwd": std::fs::canonicalize(&repo)?}});
    std::fs::write(
        day.join("rollout-2026-12-19T00-00-00-thread-named.jsonl"),
        format!("{meta}\n"),
    )?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.codex]\nenv = {{ CODEX_PATH = {:?}, CODEX_HOME = {:?}, FAKE_CODEX_LOG = {:?} }}\n[agents.providers.fake]\ncommand = {:?}\nname = \"Fake\"\n",
            env!("CARGO_BIN_EXE_paseo-fake-codex"),
            codex_home.to_string_lossy(),
            home.join("codex.log").to_string_lossy(),
            env!("CARGO_BIN_EXE_paseo-fake-acp"),
        ),
    )?;
    let e = boot(dir, Db::open_in_memory()?).await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider": "codex", "session_id": "thread-named", "workspace_id": WS}),
        )
        .await?,
    )?;
    Ok((e, a))
}

#[tokio::test]
async fn import_keeps_native_archive_in_sync_across_switches() -> anyhow::Result<()> {
    let (e, a) = import_thread(None, true).await?;
    let id = &a.id;
    for provider in ["fake", "codex"] {
        e.call(
            "agent.provider.switch",
            json!({"id": id, "provider": provider, "prompt": "next"}),
        )
        .await?;
        let switched = e.wait(id).await?;
        assert_eq!(switched.provider, provider);
        assert_eq!(switched.status, AgentStatus::Idle);
    }
    let ids = |method| {
        sent(&e.log(), method)
            .into_iter()
            .map(|m| m["params"]["threadId"].clone())
            .collect::<Vec<_>>()
    };
    e.call("agent.archive", json!({"id": id})).await?;
    assert_eq!(ids("thread/archive"), ["thread-1", "thread-named"]);
    // A previous session can disappear while the chat is archived.
    std::fs::write(e.dir.path().join("repo/missing-thread"), "thread-named")?;
    e.call("agent.unarchive", json!({"id": id})).await?;
    assert_eq!(ids("thread/unarchive"), ["thread-1", "thread-named"]);
    assert_eq!(
        e.call("agent.get", json!({"id": id})).await?["archived"],
        false
    );
    Ok(())
}

#[tokio::test]
async fn import_keeps_chat_archived_when_current_restore_fails() -> anyhow::Result<()> {
    let (e, a) = import_thread(None, true).await?;
    let params = json!({"id": a.id});
    std::fs::write(e.dir.path().join("repo/missing-thread"), "thread-named")?;
    e.call("agent.archive", params.clone()).await?;
    assert!(e.call("agent.unarchive", params.clone()).await.is_err());
    assert_eq!(e.call("agent.get", params).await?["archived"], true);
    Ok(())
}

/// TS codex-app-server-agent "imports the native Codex thread name" and agent-manager
/// "imports a Codex thread title and retains local renames on reload": the thread's
/// trimmed name wins over its first prompt; a blank or missing name falls back to it.
#[tokio::test]
async fn import_keeps_the_codex_thread_name() -> anyhow::Result<()> {
    let cases = [
        (Some("Named Codex thread"), true, "Named Codex thread"),
        (
            Some("  升级多智能体协作配置  "),
            true,
            "升级多智能体协作配置",
        ),
        (None, true, "earlier"),
        (Some("   "), true, "earlier"),
        (Some("Empty history"), false, "Empty history"),
    ];
    for (name, history, expected) in cases {
        let (e, a) = import_thread(name, history).await?;
        assert_eq!(a.title, expected, "{name:?}");
        e.call(
            "agent.rename",
            json!({"id": a.id, "title": "Renamed in Paseo"}),
        )
        .await?;
        e.call("agent.session.reload", json!({"id": a.id})).await?;
        let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
        assert_eq!(after.title, "Renamed in Paseo", "{name:?}");
    }
    Ok(())
}

/// TS codex-custom-provider-import e2e: "import preserves the Codex thread model, reasoning
/// effort, and Plan mode".
#[tokio::test]
async fn import_keeps_the_codex_thread_model_effort_and_plan_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(repo.join("plan-thread"), "")?;
    let codex_home = home.join("codex-home");
    let day = codex_home.join("sessions/2026/12/19");
    std::fs::create_dir_all(&day)?;
    let meta = json!({"type": "session_meta",
        "payload": {"id": "thread-plan", "cwd": std::fs::canonicalize(&repo)?}});
    let prompt =
        json!({"type": "event_msg", "payload": {"type": "user_message", "message": "plan it"}});
    std::fs::write(
        day.join("rollout-2026-12-19T00-00-00-thread-plan.jsonl"),
        format!("{meta}\n{prompt}\n"),
    )?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.codex]\nenv = {{ CODEX_PATH = {:?}, FAKE_CODEX_LOG = {:?}, CODEX_HOME = {:?} }}\n",
            env!("CARGO_BIN_EXE_paseo-fake-codex"),
            home.join("codex.log").to_string_lossy(),
            codex_home.to_string_lossy(),
        ),
    )?;
    let e = boot(dir, Db::open_in_memory()?).await?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.import",
            json!({"provider": "codex", "session_id": "thread-plan", "workspace_id": WS}),
        )
        .await?,
    )?;
    assert_eq!(a.model.as_deref(), Some("gpt-big"));
    let current = |options: &Value, id: &str| {
        options["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == id)
            .map(|o| o["current"].clone())
            .unwrap_or_default()
    };
    let options = e.call("agent.options.list", json!({"id": a.id})).await?;
    assert_eq!(current(&options, "plan_mode"), "true", "{options}");
    assert_eq!(current(&options, "reasoning_effort"), "high", "{options}");

    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    e.call(
        "agent.set_option",
        json!({"id": a.id, "key": "plan_mode", "value": "false"}),
    )
    .await?;
    let options = e.call("agent.options.list", json!({"id": a.id})).await?;
    assert_eq!(current(&options, "plan_mode"), "false", "{options}");
    assert_eq!(current(&options, "reasoning_effort"), "high", "{options}");
    e.call("agent.prompt", json!({"id": a.id, "text": "more"}))
        .await?;
    e.wait(&a.id).await?;
    let log = e.log();
    let turns = sent(&log, "turn/start");
    assert_eq!(turns.len(), 2);
    let mode = &turns[0]["params"]["collaborationMode"];
    assert_eq!(mode["mode"], "plan");
    assert_eq!(mode["settings"]["model"], "gpt-big");
    assert_eq!(mode["settings"]["reasoning_effort"], "high");
    // gpt-big offers no Speed, so none is asked for (TS `service_tier: "default"`).
    assert_eq!(turns[0]["params"]["serviceTier"], "default");
    assert_eq!(turns[1]["params"]["collaborationMode"]["mode"], "default");
    assert_eq!(
        turns[1]["params"]["collaborationMode"]["settings"]["model"],
        "gpt-big"
    );
    Ok(())
}

#[tokio::test]
async fn failed_codex_resume_keeps_the_original_thread_for_retry() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("crash now").await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Error);
    let marker = e.dir.path().join("repo/fail-resume");
    std::fs::write(&marker, "")?;
    e.call("agent.prompt", json!({"id": a.id, "text":"must not run"}))
        .await?;
    let failed = e.wait(&a.id).await?;
    assert_eq!(failed.status, AgentStatus::Error);
    assert_eq!(failed.session_id.as_deref(), Some("thread-1"));
    assert_eq!(sent(&e.log(), "thread/start").len(), 1);
    assert_eq!(sent(&e.log(), "turn/start").len(), 1);
    std::fs::remove_file(marker)?;
    e.call("agent.prompt", json!({"id": a.id, "text":"retry"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(sent(&e.log(), "thread/resume").len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_crash_resumes_the_thread() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("crash now").await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Error);
    let items = e.items(&a.id).await?;
    assert!(
        of_kind(&items, TimelineKind::Error)
            .iter()
            .any(|i| i.data["message"]
                .as_str()
                .is_some_and(|m| m.contains("boom"))),
        "{items:?}"
    );
    // The next prompt starts a new app-server and resumes the thread.
    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let log = e.log();
    let resume = sent(&log, "thread/resume");
    assert_eq!(resume.len(), 1);
    assert_eq!(resume[0]["params"]["threadId"], "thread-1");
    assert!(resume[0]["params"].get("modelProvider").is_none());
    let items = e.items(&a.id).await?;
    assert_eq!(
        texts(&items, TimelineKind::AssistantMessage)
            .last()
            .map(String::as_str),
        Some("echo: hi")
    );
    Ok(())
}

// provider-instances.test.ts and codex-app-server-agent.ts `resolveResumeModelProvider`: Codex
// refuses a thread whose saved provider the launch does not define.
#[tokio::test]
async fn an_account_with_its_own_endpoint_resumes_a_thread_on_the_provider_it_was_saved_with()
-> anyhow::Result<()> {
    let e = env_with(
        "[agents.providers.work]\nextends = 'codex'\nname = 'Work'\nenv = { OPENAI_BASE_URL = 'http://127.0.0.1:1' }",
    )
    .await?;
    let a = e.create_on("work", "crash now").await?;
    // `work` is what an earlier version saved; a thread of the user's own login is on `openai`.
    let cases = [
        ("paseo:work", "paseo:work"),
        ("work", "work"),
        ("openai", "paseo:work"),
    ];
    for (n, (saved, expected)) in cases.into_iter().enumerate() {
        assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Error);
        std::fs::write(e.dir.path().join("repo/thread-provider"), saved)?;
        e.call("agent.prompt", json!({"id": a.id, "text": "crash now"}))
            .await?;
        e.wait(&a.id).await?;
        let log = e.log();
        let resumes = sent(&log, "thread/resume");
        assert_eq!(resumes.len(), n + 1);
        assert_eq!(resumes[n]["params"]["modelProvider"], expected, "{saved}");
    }
    Ok(())
}

#[tokio::test]
async fn removing_an_account_stops_its_agents_and_no_others() -> anyhow::Result<()> {
    let e = env().await?;
    let add = json!({"providers": {"codex-two": {"extends": "codex", "name": "Two"}}});
    e.call("provider.instances.patch", add).await?;
    let list = e.call("provider.list", json!({"probe": false})).await?;
    let two = |list: &Value| {
        let mut rows = list.as_array().into_iter().flatten().cloned();
        rows.find(|p| p["id"] == "codex-two")
    };
    assert_eq!(
        two(&list).map(|p| p["extends"].clone()),
        Some(json!("codex"))
    );

    let kept = e.create("hang").await?;
    let gone = e.create_on("codex-two", "hang").await?;
    until("both turns", || sent(&e.log(), "turn/start").len() == 2).await?;
    e.call("provider.instances.patch", json!({"remove": ["codex-two"]}))
        .await?;
    assert_eq!(e.wait(&gone.id).await?.status, AgentStatus::Error);
    assert_eq!(status(&e, &kept.id).await?, "running");
    let list = e.call("provider.list", json!({"probe": false})).await?;
    assert_eq!(two(&list), None);
    // Its conversation stays readable, and it cannot start again.
    assert!(!e.items(&gone.id).await?.is_empty());
    e.call("agent.prompt", json!({"id": gone.id, "text": "hi"}))
        .await
        .ok();
    e.wait(&gone.id).await?;
    assert_eq!(sent(&e.log(), "initialize").len(), 2);
    Ok(())
}

#[tokio::test]
async fn codex_provider_parity_conversation() -> anyhow::Result<()> {
    let expected: Value = serde_json::from_str(include_str!("fixtures/codex-conversation.jsonl"))?;
    let e = env().await?;
    let a = e.call("agent.create",json!({"workspace_id":WS,"provider":"codex","model":"gpt-big","prompt":"hang conversation"})).await?;
    let id = a["id"].as_str().expect("agent id");
    turn_started(&e).await?;
    e.call("agent.steer", json!({"id":id,"text":"nudge"}))
        .await?;
    for (index, choice) in ["accept", "submit"].into_iter().enumerate() {
        assert_eq!(e.wait(id).await?.status, AgentStatus::Blocked);
        let items = e.items(id).await?;
        let p = &of_kind(&items, TimelineKind::Permission)[index].data;
        let mut answer = json!({"id":id,"request_id":p["request_id"],"option_id":choice});
        if index == 1 {
            answer["answers"] = json!({"Which color?":"blue","Your name?":"Mo"});
        }
        e.call("agent.permission.respond", answer).await?;
        if index == 0 {
            until("command decision", || {
                e.log().iter().any(|m| m["result"]["decision"].is_string())
            })
            .await?;
        }
    }
    assert_eq!(e.wait(id).await?.status, AgentStatus::Idle);
    let log = e.log();
    let start = &sent(&log, "turn/start")[0]["params"];
    let reply = |key: &str| {
        log.iter()
            .find(|m| !m["result"][key].is_null())
            .map(|m| m["result"].clone())
    };
    let mut steer = sent(&log, "turn/steer")[0]["params"].clone();
    assert!(steer["clientUserMessageId"].is_string());
    steer["clientUserMessageId"] = json!("steer-1");
    assert_eq!(
        json!({
            "model":start["model"],"effort":start["effort"],
            "steer":steer,
            "text":texts(&e.items(id).await?,TimelineKind::AssistantMessage).join(""),
            "decision":reply("decision"),"answers":reply("answers")
        }),
        expected
    );
    Ok(())
}

#[tokio::test]
async fn codex_provider_parity_conversation_rewind() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("first").await?;
    e.wait(&a.id).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    e.wait(&a.id).await?;
    let r1 = of_kind(&e.items(&a.id).await?, TimelineKind::TurnEnd)
        .first()
        .and_then(|i| i.rev)
        .unwrap_or_default();
    assert!(r1 > 0);

    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert_eq!(res["agent"]["session_id"], "thread-1-fork", "{res}");
    let log = e.log();
    let forks = sent(&log, "thread/fork");
    assert_eq!(forks.len(), 1, "{log:#?}");
    assert_eq!(
        forks[0]["params"]["threadId"], "thread-1",
        "the original thread is forked"
    );
    let expected: Value = serde_json::from_str(include_str!("fixtures/codex-rewind.jsonl"))?;
    let params = &forks[0]["params"];
    for (key, value) in expected.as_object().expect("recorded fork") {
        assert_eq!(&params[key], value, "{key}");
    }
    assert_eq!(sent(&log, "thread/turns/list").len(), 2);
    assert!(sent(&log, "thread/revert").is_empty());
    Ok(())
}

#[tokio::test]
async fn a_skill_mention_anywhere_in_the_prompt_loads_the_skill() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("use /deploy, then /deploy again.").await?;
    e.wait(&a.id).await?;

    let log = e.log();
    let starts = sent(&log, "turn/start");
    assert_eq!(starts.len(), 1);
    let input = starts[0]["params"]["input"].as_array().expect("input");
    assert_eq!(
        input[0],
        json!({"type": "skill", "name": "deploy", "path": "/skills/deploy/SKILL.md"})
    );
    assert_eq!(input.len(), 2, "one skill input, once: {input:?}");
    assert_eq!(input[1]["text"], "use $deploy, then $deploy again.");
    Ok(())
}

#[tokio::test]
async fn paths_and_disabled_skills_load_nothing() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e
        .create("read /docs/api.md and /retired, ignore /nope")
        .await?;
    e.wait(&a.id).await?;

    // `/retired` names a skill Codex lists as disabled; `/docs/api.md` is a path.
    let log = e.log();
    let input = sent(&log, "turn/start")[0]["params"]["input"].clone();
    assert_eq!(input.as_array().map(Vec::len), Some(1), "{input}");
    assert_eq!(
        input[0]["text"],
        "read /docs/api.md and /retired, ignore /nope"
    );
    Ok(())
}

#[tokio::test]
async fn a_steer_with_a_skill_mention_waits_for_the_next_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("hang first").await?;
    turn_started(&e).await?;
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "now /deploy"}))
        .await?;
    assert_eq!(r["steered"], false);
    assert!(sent(&e.log(), "turn/steer").is_empty(), "not injected");

    // The running turn ends; the queued steer runs as the next turn, which loads the skill.
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "please finish"}))
        .await?;
    assert_eq!(r["steered"], true);
    e.wait(&a.id).await?;
    let log = e.log();
    let starts = sent(&log, "turn/start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1]["params"]["input"][0]["name"], "deploy");
    Ok(())
}

#[tokio::test]
async fn tool_policy_answers_plan_proposals_without_a_permission_card() -> anyhow::Result<()> {
    for approved in [false, true] {
        let e = env().await?;
        let grants = if approved {
            json!([{"kind":"tool","name":"CodexPlanApproval"}])
        } else {
            json!([])
        };
        let params = json!({
            "workspace_id":WS, "provider":"codex", "prompt":"replay:modern",
            "options":{"plan_mode":"true"},
            "tool_policy":{"preapproved":grants,"unmatched":"deny"}
        });
        let a: Agent = serde_json::from_value(e.call("agent.create", params).await?)?;
        assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
        let items = e.items(&a.id).await?;
        assert!(of_kind(&items, TimelineKind::Permission).is_empty());
        let plan = of_kind(&items, TimelineKind::ToolCall)
            .into_iter()
            .find(|item| item.data["detail"]["type"] == "plan")
            .expect("plan");
        assert_eq!(plan.data["output"]["approved"], approved);
        let log = e.log();
        let turns = sent(&log, "turn/start");
        assert_eq!(turns.len(), 1 + usize::from(approved));
        if approved {
            assert_eq!(turns[1]["params"]["collaborationMode"]["mode"], "default");
            assert!(
                turns[1]["params"]["input"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Check changes")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn codex_provider_parity_plan_compaction() -> anyhow::Result<()> {
    for line in include_str!("fixtures/codex-plan-compaction.jsonl").lines() {
        let case: Value = serde_json::from_str(line)?;
        let name = case["name"].as_str().unwrap();
        let e = env().await?;
        let params = json!({
            "workspace_id":WS, "provider":"codex", "prompt":format!("replay:{name}"),
            "options":{"plan_mode":"true","service_tier":"priority"}
        });
        let a: Agent = serde_json::from_value(e.call("agent.create", params).await?)?;
        e.wait(&a.id).await?;
        let items = e.items(&a.id).await?;
        let permissions = of_kind(&items, TimelineKind::Permission);
        assert_eq!(
            permissions.len(),
            usize::from(!case["proposal"].is_null()),
            "{name}"
        );
        if let Some(perm) = permissions.first() {
            assert_eq!(perm.data["detail"]["text"], case["proposal"]["plan"]);
            let actions: Vec<_> = perm.data["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["id"].clone())
                .collect();
            assert_eq!(json!(actions), case["proposal"]["actions"]);
            assert_eq!(of_kind(&items, TimelineKind::Plan).len(), 0);
            let response = json!({
                "id":a.id, "request_id":perm.data["request_id"], "option_id":case["decision"]
            });
            e.call("agent.permission.respond", response).await?;
            e.wait(&a.id).await?;
            // An old Implement tap after dismissal or approval cannot start another turn.
            let stale =
                json!({"id":a.id,"request_id":perm.data["request_id"],"option_id":"implement"});
            assert!(e.call("agent.permission.respond", stale).await.is_err());
            let history = e.items(&a.id).await?;
            let cards: Vec<_> = of_kind(&history, TimelineKind::ToolCall)
                .into_iter()
                .filter(|item| item.data["detail"]["type"] == "plan")
                .collect();
            assert_eq!(cards.len(), 1, "{name}");
            assert!(cards[0].done);
            assert_eq!(
                cards[0].data["output"]["approved"],
                case["decision"] == "implement"
            );
        }
        let log = e.log();
        let turns = sent(&log, "turn/start");
        assert_eq!(
            turns[0]["params"]["collaborationMode"]["mode"], "plan",
            "{name}"
        );
        if let Some(prompt) = case["followUp"].as_str() {
            assert_eq!(turns.len(), 2);
            assert_eq!(turns[1]["params"]["collaborationMode"]["mode"], "default");
            assert_eq!(turns[1]["params"]["serviceTier"], "priority");
            assert_eq!(turns[1]["params"]["input"][0]["text"], prompt);
        } else {
            assert_eq!(turns.len(), 1);
        }
        let options = e.call("agent.options.list", json!({"id":a.id})).await?;
        let plan = options["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "plan_mode")
            .unwrap();
        assert_eq!(plan["current"], case["planMode"].to_string());
        let expected = case["compactions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["thread"] == "test-thread" && e["status"] == "completed")
            .count();
        let notices: Vec<_> = texts(&items, TimelineKind::System)
            .into_iter()
            .filter(|s| s.to_lowercase().contains("compact"))
            .collect();
        assert_eq!(notices, vec!["Context compacted"; expected], "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn context_usage_tracks_last_turn_across_compaction() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create("usage:0").await?;
    for (n, count) in [6000, 8000, 2500].into_iter().enumerate() {
        if n > 0 {
            e.call(
                "agent.prompt",
                json!({"id":a.id,"text":format!("usage:{n}")}),
            )
            .await?;
        }
        let done = e.wait(&a.id).await?;
        let usage = json!(done)["last_usage"].clone();
        assert_eq!(usage["contextWindowUsedTokens"], count);
        assert_eq!(usage["contextWindowMaxTokens"], 10000);
        if n == 0 {
            assert_eq!(usage["cachedInputTokens"], 3000);
        }
        assert_eq!(
            e.call("agent.list", json!({})).await?[0]["last_usage"],
            usage
        );
    }
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    let db = e.ctx.db.clone();
    drop(e.ctx);
    let restarted = boot(e.dir, db).await?;
    let directory = restarted
        .ctx
        .subscribe_local(Caller::client("web"), "agents", Value::Null, None)
        .await?;
    let snapshot = directory.snapshot.unwrap_or_default();
    assert_eq!(snapshot[0]["last_usage"]["contextWindowUsedTokens"], 2500);
    assert_eq!(snapshot[0]["last_usage"]["contextWindowMaxTokens"], 10000);
    Ok(())
}

// ----- UserPromptSubmit hook rejections (TS "Codex prompt hook rejection") -----

const DEFAULT_HOOK_REJECTION: &str = "Prompt rejected by a UserPromptSubmit hook.";

/// A `hook/completed` notification for the fake's `script:` mode.
fn hook(thread: &str, turn: Value, event: &str, status: &str, entries: Value) -> Value {
    json!(["hook/completed", {"threadId": thread, "turnId": turn,
        "run": {"eventName": event, "status": status, "entries": entries}}])
}

/// A blocked or stopped `userPromptSubmit` hook on the running turn.
fn rejects(status: &str, kind: &str, text: &str) -> Value {
    hook(
        "@THREAD@",
        json!("@TURN@"),
        "userPromptSubmit",
        status,
        json!([{"kind": kind, "text": text}]),
    )
}

/// An item's start and completion.
fn item(thread: &str, turn: Value, item: Value) -> [Value; 2] {
    let params = json!({"threadId": thread, "turnId": turn, "item": item});
    [
        json!(["item/started", params]),
        json!(["item/completed", params]),
    ]
}

fn says(text: &str) -> [Value; 2] {
    item(
        "@THREAD@",
        json!("@TURN@"),
        json!({"type": "agentMessage", "id": "m-accepted", "text": text}),
    )
}

fn script(notify: Vec<Value>, status: &str, error: Value) -> String {
    format!(
        "script:{}",
        json!({"notify": notify, "status": status, "error": error})
    )
}

/// Run a scripted turn; the finished agent and its error messages.
async fn scripted(e: &Env, notify: Vec<Value>) -> anyhow::Result<(Agent, Vec<String>)> {
    scripted_as(e, notify, "completed", Value::Null).await
}

async fn scripted_as(
    e: &Env,
    notify: Vec<Value>,
    status: &str,
    error: Value,
) -> anyhow::Result<(Agent, Vec<String>)> {
    let a = e.create(&script(notify, status, error)).await?;
    let done = e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let errors = of_kind(&items, TimelineKind::Error)
        .iter()
        .map(|i| i.data["message"].as_str().unwrap_or_default().to_string())
        .collect();
    Ok((done, errors))
}

/// TS "shows a $status queued follow-up without failing accepted work in the same turn".
#[tokio::test]
async fn a_rejected_follow_up_shows_without_failing_accepted_work() -> anyhow::Result<()> {
    for (status, kind) in [("blocked", "feedback"), ("stopped", "stop")] {
        let e = env().await?;
        let mut notify = vec![
            hook(
                "@THREAD@",
                json!("@TURN@"),
                "userPromptSubmit",
                "completed",
                json!([]),
            ),
            rejects(status, kind, "Follow-up rejected"),
        ];
        notify.extend(says("Accepted work completed"));
        let (a, errors) = scripted(&e, notify).await?;
        assert_eq!(a.status, AgentStatus::Idle, "{status}");
        assert_eq!(errors, ["Follow-up rejected"], "{status}");
        let items = e.items(&a.id).await?;
        assert_eq!(
            texts(&items, TimelineKind::AssistantMessage),
            ["Accepted work completed"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn hook_feedback_is_trimmed_and_joined_or_uses_the_fallback() -> anyhow::Result<()> {
    let e = env().await?;
    let mut notify = vec![
        hook(
            "@THREAD@",
            json!("@TURN@"),
            "userPromptSubmit",
            "blocked",
            json!([]),
        ),
        hook(
            "@THREAD@",
            json!("@TURN@"),
            "userPromptSubmit",
            "stopped",
            json!([
                {"kind":"feedback","text":" first "}, {"kind":"context","text":"hidden"},
                {"kind":"stop","text":" "}, {"kind":"error","text":" second "}
            ]),
        ),
        hook(
            "@THREAD@",
            json!("@TURN@"),
            "userPromptSubmit",
            "blocked",
            json!([{"kind":"feedback"}]),
        ),
    ];
    notify.extend(says("Accepted"));
    let (_, errors) = scripted(&e, notify).await?;
    assert_eq!(errors, [DEFAULT_HOOK_REJECTION, "first\n\nsecond"]);
    Ok(())
}

/// TS "does not fail the foreground turn for an unrelated hook".
#[tokio::test]
async fn unrelated_hooks_neither_show_nor_fail_the_turn() -> anyhow::Result<()> {
    for (event, status, turn, thread) in [
        ("preToolUse", "blocked", json!("@TURN@"), "@THREAD@"),
        ("userPromptSubmit", "completed", json!("@TURN@"), "@THREAD@"),
        ("userPromptSubmit", "failed", json!("@TURN@"), "@THREAD@"),
        (
            "userPromptSubmit",
            "blocked",
            json!("older-turn"),
            "@THREAD@",
        ),
        ("userPromptSubmit", "blocked", Value::Null, "@THREAD@"),
        (
            "userPromptSubmit",
            "blocked",
            json!("@TURN@"),
            "child-thread",
        ),
    ] {
        let e = env().await?;
        let entries = json!([{"kind": "feedback", "text": "Unrelated feedback"}]);
        let case = format!("{event} {status} {turn} {thread}");
        let (a, errors) = scripted(&e, vec![hook(thread, turn, event, status, entries)]).await?;
        assert_eq!(a.status, AgentStatus::Idle, "{case}");
        assert!(errors.is_empty(), "{case}: {errors:?}");
    }
    Ok(())
}

fn accepts_input(thread: &str, turn: &str) -> [Value; 2] {
    item(
        thread,
        json!(turn),
        json!({"type":"userMessage","id":"accepted-input",
          "content":[{"type":"text","text":"Accepted prompt"}]}),
    )
}

/// TS "fails a fully $status manager run and permits a corrected submission".
#[tokio::test]
async fn a_fully_rejected_prompt_fails_and_a_corrected_one_runs() -> anyhow::Result<()> {
    let reason = "Remove the disallowed text and retry.";
    for (status, kind) in [("blocked", "feedback"), ("stopped", "stop")] {
        let e = env().await?;
        let (a, errors) = scripted(&e, vec![rejects(status, kind, reason)]).await?;
        assert_eq!(a.status, AgentStatus::Error, "{status}");
        // The hook's notification, then the failed turn's error.
        assert_eq!(errors, [reason, reason], "{status}");
        e.call("agent.prompt", json!({"id": a.id, "text": "corrected"}))
            .await?;
        let again = e.wait(&a.id).await?;
        assert_eq!(again.status, AgentStatus::Idle, "{status}");
        let items = e.items(&a.id).await?;
        assert!(
            texts(&items, TimelineKind::AssistantMessage).contains(&"echo: corrected".into()),
            "{status}"
        );
    }
    Ok(())
}

/// TS "provides an actionable failure when the blocking hook has no feedback".
#[tokio::test]
async fn a_rejection_without_feedback_fails_with_an_actionable_message() -> anyhow::Result<()> {
    let e = env().await?;
    let notify = vec![hook(
        "@THREAD@",
        json!("@TURN@"),
        "userPromptSubmit",
        "blocked",
        json!([]),
    )];
    let (a, errors) = scripted(&e, notify).await?;
    assert_eq!(a.status, AgentStatus::Error);
    assert_eq!(errors, [DEFAULT_HOOK_REJECTION, DEFAULT_HOOK_REJECTION]);
    Ok(())
}

/// TS "retains the first supplied rejection reason".
#[tokio::test]
async fn a_rejected_turn_fails_with_the_first_supplied_reason() -> anyhow::Result<()> {
    for (first, second, expected) in [
        ("First reason", "", "First reason"),
        ("", "Later reason", "Later reason"),
        ("First reason", "Later reason", "First reason"),
    ] {
        let e = env().await?;
        let notify = vec![
            rejects("stopped", "stop", first),
            rejects("stopped", "stop", second),
        ];
        let (a, errors) = scripted(&e, notify).await?;
        assert_eq!(a.status, AgentStatus::Error);
        assert_eq!(
            errors.last().map(String::as_str),
            Some(expected),
            "{errors:?}"
        );
    }
    Ok(())
}

/// TS "keeps an accepted input successful when rejected input arrives $order it".
#[tokio::test]
async fn accepted_input_keeps_a_turn_with_a_rejection_successful() -> anyhow::Result<()> {
    for accept_first in [false, true] {
        let e = env().await?;
        let reject = rejects("blocked", "feedback", "Rejected follow-up");
        let accept = accepts_input("@THREAD@", "@TURN@").to_vec();
        let notify = if accept_first {
            [accept, vec![reject]].concat()
        } else {
            [vec![reject], accept].concat()
        };
        let (a, errors) = scripted(&e, notify).await?;
        assert_eq!(a.status, AgentStatus::Idle, "accept first: {accept_first}");
        assert_eq!(errors, ["Rejected follow-up"]);
    }
    Ok(())
}

/// TS "preserves native $status outcomes after a rejected prompt".
#[tokio::test]
async fn native_turn_outcomes_win_over_a_rejection() -> anyhow::Result<()> {
    let e = env().await?;
    let reject = || vec![rejects("blocked", "feedback", "Rejected prompt")];
    let failure = json!({"message": "Native failure"});
    let (a, errors) = scripted_as(&e, reject(), "failed", failure).await?;
    assert_eq!(a.status, AgentStatus::Error);
    assert_eq!(errors.len(), 2);
    assert!(errors[1].starts_with("Native failure"), "{errors:?}");

    let e = env().await?;
    let (a, errors) = scripted_as(&e, reject(), "interrupted", Value::Null).await?;
    assert_eq!(a.status, AgentStatus::Idle);
    assert_eq!(errors, ["Rejected prompt"]);
    let items = e.items(&a.id).await?;
    assert_eq!(
        of_kind(&items, TimelineKind::TurnEnd)[0].data["reason"],
        "cancelled"
    );
    Ok(())
}

/// TS "does not count foreign input as accepted work" and "does not count
/// pre-prompt $housekeeping as accepted task work".
#[tokio::test]
async fn foreign_input_and_housekeeping_are_not_accepted_work() -> anyhow::Result<()> {
    let compaction = json!({"type": "contextCompaction", "id": "pre-prompt-compaction"});
    let context = json!({"type": "hookPrompt", "id": "hook-context",
        "fragments": [{"text": "Housekeeping context", "hookRunId": "hook-run"}]});
    let cases: [(&str, Vec<Value>); 4] = [
        (
            "older turn",
            accepts_input("@THREAD@", "older-turn").to_vec(),
        ),
        (
            "child thread",
            accepts_input("child-thread", "@TURN@").to_vec(),
        ),
        (
            "compaction",
            item("@THREAD@", json!("@TURN@"), compaction).to_vec(),
        ),
        (
            "hook context",
            item("@THREAD@", json!("@TURN@"), context).to_vec(),
        ),
    ];
    for (name, before) in cases {
        let e = env().await?;
        let notify = [
            before,
            vec![rejects("blocked", "feedback", "Rejected prompt")],
        ]
        .concat();
        let (a, errors) = scripted(&e, notify).await?;
        assert_eq!(a.status, AgentStatus::Error, "{name}");
        assert_eq!(errors, ["Rejected prompt", "Rejected prompt"], "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn rejection_does_not_override_an_item_without_a_turn_id() -> anyhow::Result<()> {
    for event in [
        json!(["item/started", {"threadId":"@THREAD@", "item":{"type":"userMessage"}}]),
        json!(["codex/event/item_completed", {"msg":{"thread_id":"@THREAD@", "type":"item_completed","item":{"type":"agentMessage"}}}]),
    ] {
        let e = env().await?;
        let (a, errors) =
            scripted(&e, vec![event, rejects("blocked", "feedback", "Rejected")]).await?;
        assert_eq!(a.status, AgentStatus::Idle);
        assert_eq!(errors, ["Rejected"]);
    }
    Ok(())
}
