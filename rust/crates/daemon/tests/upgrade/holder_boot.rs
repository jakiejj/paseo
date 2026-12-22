#[path = "../../../agents/tests/fixtures/fake_codex.rs"]
pub mod fake_codex;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
use async_trait::async_trait;
use paseo_agents::{Agents, holder};
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx};
use paseo_protocol::types::{Agent, AgentStatus, Workspace, WorkspaceKind};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

pub const OWNER: &str = "PASEO_E2E_HOLDER_OWNER";
pub const FAKE_CODEX: &str = "PASEO_E2E_HOLDER_CODEX";
pub(super) const STORE: &str = "agent-runtime/paseo.db";
pub(super) const WS: &str = "wks_holder_fixture";
/// A second workspace of the same project, for cross-workspace scope.
pub(super) const WS_B: &str = "wks_holder_fixture_b";
/// A bound on waits for a holder-fixture step (a daemon or holder start or
/// stop, a turn, a report). Generous so a loaded host does not fail a run;
/// every wait polls its condition and returns as soon as it holds.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);

struct FixtureWorkspace(PathBuf);

#[async_trait]
impl WorkspaceService for FixtureWorkspace {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        if id != WS && id != WS_B {
            return Err(ApiError::not_found(format!("no workspace {id}")));
        }
        Ok(Workspace {
            id: id.into(),
            project_id: "prj_holder_fixture".into(),
            kind: WorkspaceKind::Main,
            path: self.0.to_string_lossy().into_owned(),
            title: "Holder fixture".into(),
            jj: None,
            bookmark: None,
            populate: None,
            caches: vec![],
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

    async fn ensure_for_dir(&self, _: &str) -> ApiResult<Workspace> {
        self.get(WS).await
    }
}

pub async fn run_owner() -> anyhow::Result<()> {
    let home = PathBuf::from(std::env::var_os(OWNER).context("holder fixture home")?);
    let store = home.join(STORE);
    ensure!(home.join("agent-store.owner").canonicalize()? == store);
    let owner_lock = holder::OwnerLock::claim(&home)?;

    // As `daemon holder-run` does: the store keeps the host's id, so the
    // agents' refs and tokens name this host.
    let host = paseo_core::ctx::host_id(&Db::open(&home.join("paseo.db"))?)?;
    let db = Db::open(&store)?;
    db.migrate(&[&paseo_core::ctx::MIGRATIONS])?;
    db.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('host_id', ?1)",
            [&host],
        )?;
        Ok(())
    })?;
    let ctx = Ctx::with_db(Config::load(&home)?, db)?;
    ensure!(
        ctx.host_id == host,
        "the fixture store did not keep the host id"
    );
    paseo_daemon::holder_use_host_accounts(&ctx, &home);
    let workspace: Arc<dyn WorkspaceService> = Arc::new(FixtureWorkspace(home.join("repo")));
    ctx.services.put(workspace);
    let mut registry = ctx.new_registry();
    paseo_agents::init(&ctx, &mut registry).await?;
    ctx.install_registry(registry);
    let listener = holder::Listener::bind_for_store(
        ctx.services.get::<Agents>().context("agent runtime")?,
        &store,
        &owner_lock,
    )?;
    paseo_agents::start(&ctx).await?;
    let run = async {
        let created = ctx
            .call_local(
                Caller::Internal,
                "agent.create",
                json!({"workspace_id": WS, "provider": "codex", "prompt": "needs permission"}),
                None,
                None,
            )
            .await?;
        let agent: Agent = serde_json::from_value(
            ctx.call_local(
                Caller::Internal,
                "agent.wait",
                json!({"id": created["id"], "timeout_ms": 10_000}),
                None,
                None,
            )
            .await?,
        )?;
        ensure!(agent.status == AgentStatus::Blocked && agent.session_id.is_some());
        let queued = ctx
            .call_local(
                Caller::Internal,
                "agent.prompt",
                json!({"id": agent.id, "text": "queued while blocked", "op": "fixture-queue"}),
                None,
                None,
            )
            .await?;
        ensure!(queued["queued"] == json!(true));
        println!("holder-agent {}", serde_json::to_string(&agent)?);
        let mut stop = tokio::io::stdin();
        let mut byte = [0];
        tokio::select! {
            result = listener.serve() => result,
            result = stop.read(&mut byte) => result.map(|_| ()).map_err(Into::into),
        }
    }
    .await;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    run
}

pub(super) fn daemon(home: &Path, attach: bool) -> anyhow::Result<Child> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_paseo"));
    command
        .args(["daemon", "run"])
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")))
        .env("HOME", home)
        .env("PASEO_RS_HOME", home)
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if attach {
        command.arg("--holder-fixture");
    }
    Ok(command.spawn()?)
}

pub(super) async fn unix_client(home: &Path, child: &mut Child) -> anyhow::Result<Client> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(status) = child.try_wait()? {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    pipe.read_to_string(&mut stderr).await?;
                }
                anyhow::bail!("fixture daemon exited before serving ({status}): {stderr}");
            }
            if let Ok(client) = Client::connect_unix(&home.join("paseo.sock")).await {
                return Ok(client);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

pub(super) fn provider_pid(store: &Path, agent: &Agent) -> anyhow::Result<u32> {
    let db =
        rusqlite::Connection::open_with_flags(store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(db.query_row(
        "SELECT pid FROM agent_processes WHERE agent_id = ?1",
        [&agent.id],
        |row| row.get(0),
    )?)
}

pub(super) fn provider_requests(home: &Path) -> anyhow::Result<Vec<Value>> {
    Ok(std::fs::read_to_string(home.join("codex.log"))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<_, _>>()?)
}

/// The Paseo MCP endpoint and agent token the runtime gave the provider at
/// its last launch (Codex's `mcp_servers` config). In a holder these come
/// from the holder: the daemon only answers for them.
pub(super) fn launch_token(home: &Path) -> anyhow::Result<(String, String)> {
    let launched = provider_requests(home)?
        .into_iter()
        .rev()
        .find(|c| matches!(c["method"].as_str(), Some("thread/start" | "thread/resume")))
        .context("no provider launch")?;
    let paseo = &launched["params"]["config"]["mcp_servers"]["paseo"];
    let token = paseo["http_headers"]["Authorization"]
        .as_str()
        .and_then(|h| h.strip_prefix("Bearer "))
        .with_context(|| format!("no MCP token in {launched}"))?;
    let url = paseo["url"].as_str().context("no MCP url")?;
    Ok((url.to_owned(), token.to_owned()))
}

pub async fn boots_and_reattaches() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("ph").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let store = home.join(STORE);
    paseo_core::fsutil::private_dir(&home.join("agent-runtime"))?;
    std::fs::create_dir(home.join("repo"))?;
    drop(Db::open(&store)?);
    std::os::unix::fs::symlink(&store, home.join("agent-store.owner"))?;
    let port = super::free_port()?;
    let executable = std::env::current_exe()?;
    let log = home.join("codex.log");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
             [terminals]\nagent_hooks = false\n\n\
             [agents]\nprobe = false\n\n\
             [agents.providers.codex]\nadapter = \"native\"\ncommand = {executable:?}\nargs = [\"app-server\"]\n\
             env = {{ {FAKE_CODEX} = \"1\", FAKE_CODEX_LOG = {log:?} }}\n",
        ),
    )?;
    let token = {
        let ctx = Ctx::open(Config::load(home)?)?;
        ctx.auth.issue_client("holder-smoke").await?.1
    };

    let mut owner = Command::new(executable)
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")))
        .env("HOME", home)
        .env(OWNER, home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let owner_pid = owner.id().context("holder pid")?;
    let mut report = BufReader::new(owner.stdout.take().context("holder stdout")?).lines();
    let line = tokio::time::timeout(TIMEOUT, report.next_line())
        .await??
        .context("holder agent report")?;
    let initial: Agent = serde_json::from_str(
        line.strip_prefix("holder-agent ")
            .context("holder agent report prefix")?,
    )?;

    let initial_provider = provider_pid(&store, &initial)?;
    let mut first = daemon(home, true)?;
    let first_pid = first.id().context("initial daemon pid")?;
    let local = unix_client(home, &mut first).await?;
    let id = json!({"id": initial.id});
    assert_eq!(
        local.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    let permissions = local.call("agent.permissions", id.clone(), None).await?;
    let queue = local.call("agent.queue", id.clone(), None).await?;
    ensure!(
        permissions
            .as_array()
            .is_some_and(|requests| requests.len() == 1)
    );
    ensure!(queue.as_array().is_some_and(|prompts| prompts.len() == 1));
    local.shutdown().await;
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    ensure!(first.wait().await?.success());

    let mut second = daemon(home, true)?;
    let local = unix_client(home, &mut second).await?;
    assert_ne!(second.id().context("replacement daemon pid")?, first_pid);
    assert_eq!(owner.id(), Some(owner_pid));
    assert!(owner.try_wait()?.is_none());
    assert_eq!(provider_pid(&store, &initial)?, initial_provider);
    assert_eq!(
        local.call("agent.list", json!({}), None).await?,
        json!([initial])
    );
    let ws = Client::connect(&format!("ws://127.0.0.1:{port}/ws"), &token).await?;
    assert_eq!(
        ws.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    assert_eq!(
        ws.call("agent.permissions", id.clone(), None).await?,
        permissions
    );
    // The app reads every agent's pending permissions with no id.
    assert_eq!(
        ws.call("agent.permissions", json!({}), None).await?,
        permissions
    );
    assert_eq!(ws.call("agent.queue", id.clone(), None).await?, queue);
    let request = &permissions[0];
    let answer = json!({
        "id": initial.id,
        "request_id": request["request_id"],
        "option_id": "accept",
    });
    let item = ws
        .call("agent.permission.respond", answer.clone(), None)
        .await?;
    assert_eq!(item["id"], request["item_id"]);
    assert_eq!(item["data"]["answered_by"], "holder-smoke");
    assert_eq!(
        ws.call("agent.permission.respond", answer, None)
            .await
            .expect_err("permission settled")
            .code,
        "not_found"
    );
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if ws.call("agent.get", id.clone(), None).await?["status"] == "idle"
                && ws.call("agent.queue", id.clone(), None).await? == json!([])
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let calls = provider_requests(home)?;
    for (method, expected) in [
        ("initialize", 1),
        ("thread/start", 1),
        ("thread/resume", 0),
        ("turn/start", 2),
    ] {
        assert_eq!(
            calls.iter().filter(|call| call["method"] == method).count(),
            expected,
            "{method}"
        );
    }
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["result"]["decision"] == "accept")
            .count(),
        1,
    );
    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    ensure!(second.wait().await?.success());

    let host = rusqlite::Connection::open(home.join("paseo.db"))?;
    assert_eq!(
        host.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'agents'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );
    drop(owner.stdin.take());
    ensure!(
        tokio::time::timeout(TIMEOUT, owner.wait())
            .await??
            .success()
    );
    let legacy = daemon(home, false)?.wait_with_output().await?;
    assert!(!legacy.status.success());
    assert!(
        String::from_utf8_lossy(&legacy.stderr)
            .contains("requires a daemon that supports the agent session holder")
    );
    let unavailable = daemon(home, true)?.wait_with_output().await?;
    assert!(!unavailable.status.success());
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains("attach to marked agent holder"));
    Ok(())
}
