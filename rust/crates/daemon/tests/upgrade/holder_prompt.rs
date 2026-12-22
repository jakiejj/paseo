//! `agent.prompt` through a marked daemon front: the daemon checks the
//! caller's workspace, the persistent holder checks lineage, attributes the
//! sender and applies the op key once, and remains the only provider owner
//! across a daemon replacement.

use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_protocol::types::Agent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

use super::holder_boot::{
    FAKE_CODEX, OWNER, STORE, TIMEOUT, daemon, provider_pid, provider_requests, unix_client,
};

const CLIENT: &str = "holder-prompt";
const FIRST: &str = "first through the daemon";
const SECOND: &str = "second through the replacement";

pub(super) fn turn_texts(calls: &[Value]) -> Vec<String> {
    calls
        .iter()
        .filter(|call| call["method"] == "turn/start")
        .map(|call| {
            call["params"]["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|input| input["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

pub(super) fn count(calls: &[Value], method: &str) -> usize {
    calls.iter().filter(|call| call["method"] == method).count()
}

pub(super) async fn queue(client: &Client, id: &Value) -> anyhow::Result<Vec<Value>> {
    Ok(serde_json::from_value(
        client.call("agent.queue", id.clone(), None).await?,
    )?)
}

/// A marked home whose persistent holder owns one agent, blocked on a
/// permission with one prompt queued, plus a client and an agent token.
pub(super) struct Fixture {
    _temp: tempfile::TempDir,
    pub home: PathBuf,
    pub store: PathBuf,
    pub port: u16,
    pub owner: Child,
    /// Kept open so the holder never writes to a closed pipe.
    _report: Lines<BufReader<ChildStdout>>,
    pub initial: Agent,
    pub initial_provider: u32,
    pub token: String,
    pub agent_token: String,
}

impl Fixture {
    /// `extra` is appended to config.toml.
    pub async fn start(prefix: &str, extra: &str) -> anyhow::Result<Self> {
        let temp = tempfile::Builder::new().prefix(prefix).tempdir_in("/tmp")?;
        let home = temp.path().canonicalize()?;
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
                 env = {{ {FAKE_CODEX} = \"1\", FAKE_CODEX_LOG = {log:?} }}\n{extra}",
            ),
        )?;

        let mut owner = Command::new(executable)
            .env_clear()
            .envs(
                std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")),
            )
            .env("HOME", &home)
            .env(OWNER, &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut report = BufReader::new(owner.stdout.take().context("holder stdout")?).lines();
        let line = tokio::time::timeout(TIMEOUT, report.next_line())
            .await??
            .context("holder agent report")?;
        let initial: Agent = serde_json::from_str(
            line.strip_prefix("holder-agent ")
                .context("holder agent report prefix")?,
        )?;
        let initial_provider = provider_pid(&store, &initial)?;
        let token = Ctx::open(Config::load(&home)?)?
            .auth
            .issue_client(CLIENT)
            .await?
            .1;
        // The agent's own token is the one its holder issued at launch.
        let agent_token = tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Ok((_, token)) = super::holder_boot::launch_token(&home) {
                    return token;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .context("the initial agent's launch token")?;
        Ok(Self {
            _temp: temp,
            home,
            store,
            port,
            owner,
            _report: report,
            initial,
            initial_provider,
            token,
            agent_token,
        })
    }

    /// Stop the holder and check it exited cleanly.
    pub async fn stop_owner(&mut self) -> anyhow::Result<()> {
        drop(self.owner.stdin.take());
        ensure!(
            tokio::time::timeout(TIMEOUT, self.owner.wait())
                .await??
                .success()
        );
        Ok(())
    }
}

pub async fn forwards_prompts() -> anyhow::Result<()> {
    let mut fixture = Fixture::start("pp", "").await?;
    let (home, store) = (fixture.home.clone(), fixture.store.clone());
    let home = home.as_path();
    let port = fixture.port;
    let initial = fixture.initial.clone();
    let initial_provider = fixture.initial_provider;
    let (token, agent_token) = (fixture.token.clone(), fixture.agent_token.clone());
    let id = json!({"id": initial.id});
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    // First daemon front.
    let mut first = daemon(home, true)?;
    let local = unix_client(home, &mut first).await?;
    let ws = Client::connect(&ws_url, &token).await?;
    let blocked = queue(&ws, &id).await?;
    ensure!(
        blocked.len() == 1,
        "the owner queued one prompt: {blocked:?}"
    );

    let empty = ws
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": "  "}),
            None,
        )
        .await
        .expect_err("empty prompt");
    assert_eq!(empty.code, "bad_request");
    let missing = ws
        .call(
            "agent.prompt",
            json!({"id": "agt_missing", "text": FIRST}),
            None,
        )
        .await
        .expect_err("unknown agent");
    assert_eq!(missing.code, "not_found");

    // Larger than the holder's hello frame: images travel with the prompt.
    let image = json!({"mime": "image/png", "base64": "A".repeat(16 * 1024)});
    let first_prompt = json!({
        "id": initial.id, "text": FIRST, "images": [image], "op": "front-1",
    });
    let accepted = ws.call("agent.prompt", first_prompt.clone(), None).await?;
    assert_eq!(accepted["queued"], true);
    assert_eq!(accepted["position"], 2);
    assert_eq!(
        ws.call("agent.prompt", first_prompt.clone(), None).await?,
        accepted,
        "a retried op returns the stored result"
    );
    // The owner's op record lives in the holder store, not the daemon's: the
    // owner queued another prompt under this op, so this one is refused
    // instead of sent as new.
    let owner_op = ws
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": "ignored", "op": "fixture-queue"}),
            None,
        )
        .await
        .expect_err("the op belongs to another prompt");
    assert_eq!(owner_op.code, "conflict", "{owner_op:?}");
    assert!(
        owner_op
            .message
            .contains("already used for a different prompt"),
        "{owner_op:?}"
    );
    assert_eq!(blocked[0]["text"], "queued while blocked");

    // The holder owns the self check: an agent may prompt any agent but
    // itself.
    let agent = Client::connect(&ws_url, &agent_token).await?;
    let denied = agent
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": FIRST}),
            None,
        )
        .await
        .expect_err("an agent cannot prompt itself");
    assert_eq!(denied.code, "forbidden");
    assert!(
        denied.message.contains("cannot prompt itself"),
        "{denied:?}"
    );
    agent.shutdown().await;

    let queued = queue(&ws, &id).await?;
    ensure!(queued.len() == 2, "one prompt admitted: {queued:?}");
    assert_eq!(queued[1]["id"], accepted["prompt"]);
    assert_eq!(queued[1]["text"], FIRST);
    assert_eq!(queued[1]["sender"], CLIENT);
    assert_eq!(queued[1]["images"], 1);
    assert!(queued[1].get("from_agent").is_none());
    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    ensure!(first.wait().await?.success());

    // Replacement front: the lost-response retry and a new prompt.
    let mut second = daemon(home, true)?;
    let local = unix_client(home, &mut second).await?;
    let ws = Client::connect(&ws_url, &token).await?;
    assert!(
        fixture.owner.try_wait()?.is_none(),
        "the holder kept running"
    );
    assert_eq!(provider_pid(&store, &initial)?, initial_provider);
    assert_eq!(
        ws.call("agent.prompt", first_prompt, None).await?,
        accepted,
        "the op record survives the daemon replacement"
    );
    let next = ws
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": SECOND, "op": "front-2"}),
            None,
        )
        .await?;
    assert_eq!(next["queued"], true);
    assert_eq!(next["position"], 3);
    let queued = queue(&ws, &id).await?;
    let texts: Vec<_> = queued.iter().map(|prompt| &prompt["text"]).collect();
    assert_eq!(texts, [&blocked[0]["text"], &json!(FIRST), &json!(SECOND)]);

    let request = ws.call("agent.permissions", id.clone(), None).await?[0].clone();
    ws.call(
        "agent.permission.respond",
        json!({
            "id": initial.id,
            "request_id": request["request_id"],
            "option_id": "accept",
        }),
        None,
    )
    .await?;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if ws.call("agent.get", id.clone(), None).await?["status"] == "idle"
                && queue(&ws, &id).await?.is_empty()
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await??;

    // One provider owner: one process, one thread, each prompt sent once in order.
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "initialize"), 1);
    assert_eq!(count(&calls, "thread/start"), 1);
    assert_eq!(count(&calls, "thread/resume"), 0);
    let turns = turn_texts(&calls);
    let expected = [
        "needs permission",
        blocked[0]["text"].as_str().context("queued text")?,
        FIRST,
        SECOND,
    ];
    ensure!(
        turns.len() == expected.len()
            && turns
                .iter()
                .zip(expected)
                .all(|(turn, text)| turn.contains(text)),
        "provider turns {turns:?}, expected {expected:?}"
    );
    assert_eq!(provider_pid(&store, &initial)?, initial_provider);
    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    ensure!(second.wait().await?.success());

    // The daemon kept no agent or op records of its own.
    let host = rusqlite::Connection::open(home.join("paseo.db"))?;
    let tables: i64 = host.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('agents', 'prompt_ops')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 0);
    fixture.stop_owner().await
}

/// The holder checks a client's grants against the daemon's accounts, the
/// only copy: a viewer reads through it and is refused a write, and once
/// the account is revoked the holder refuses it even while the front still
/// lets the open connection's call through.
pub async fn checks_account_grants() -> anyhow::Result<()> {
    use paseo_core::permissions::{Permission, PermissionSet};
    let mut fixture = Fixture::start("pa", "").await?;
    let home = fixture.home.clone();
    let db = Db::open(&home.join("paseo.db"))?;
    let host = paseo_core::ctx::host_id(&db)?;
    let auth = paseo_core::auth::Auth::open(&db, &host, paseo_core::events::Events::default())?;
    let viewer = auth
        .create_account("Viewer", PermissionSet::of(&[Permission::WorkspaceRead]))
        .await?;
    let (_, token) = auth.issue_client_for("viewer-phone", &viewer).await?;

    let mut front = daemon(&home, true)?;
    let local = unix_client(&home, &mut front).await?;
    let ws = Client::connect(&format!("ws://127.0.0.1:{}/ws", fixture.port), &token).await?;
    let id = json!({"id": fixture.initial.id});
    // `agent.timeline.get` runs in the holder; the front only forwards it.
    let items = ws.call("agent.timeline.get", id.clone(), None).await?;
    ensure!(
        items.as_array().is_some_and(|i| !i.is_empty()),
        "a viewer reads the timeline: {items}"
    );
    let write = ws
        .call(
            "agent.prompt",
            json!({"id": fixture.initial.id, "text": "from a viewer"}),
            None,
        )
        .await
        .expect_err("a viewer cannot prompt");
    assert_eq!(write.code, "forbidden", "{write:?}");
    assert_eq!(queue(&ws, &id).await?.len(), 1, "nothing was queued");

    // Revoked in the daemon's database by another process: the front's
    // grants are cached, so the holder's own check is what refuses it.
    assert!(auth.revoke_account(&viewer).await?);
    let cut = ws
        .call("agent.timeline.get", id.clone(), None)
        .await
        .expect_err("a revoked account reads nothing through the holder");
    assert_eq!(cut.code, "forbidden", "{cut:?}");
    assert!(cut.message.contains(&viewer), "{cut:?}");

    // An operator's agent in the holder acts for the operator, and revoking
    // the operator through the daemon cancels its turn in the holder.
    let operator = auth
        .create_account(
            "Operator",
            paseo_core::permissions::preset("operator").unwrap_or_default(),
        )
        .await?;
    let (_, op_token) = auth.issue_client_for("operator-phone", &operator).await?;
    let op = Client::connect(&format!("ws://127.0.0.1:{}/ws", fixture.port), &op_token).await?;
    let created = op
        .call(
            "agent.create",
            json!({"workspace_id": super::holder_boot::WS, "provider": "codex", "prompt": "needs permission"}),
            None,
        )
        .await?;
    let theirs = json!({"id": created["id"], "timeout_ms": 30_000});
    let blocked = op.call("agent.wait", theirs.clone(), None).await?;
    ensure!(blocked["status"] == "blocked", "{blocked}");
    let id = created["id"].as_str().unwrap_or_default().to_owned();
    let recorded: Option<String> = Db::open(&fixture.store)?
        .call(move |c| {
            Ok(
                c.query_row("SELECT account_id FROM agents WHERE id=?1", [id], |r| {
                    r.get(0)
                })?,
            )
        })
        .await?;
    ensure!(
        recorded.as_deref() == Some(operator.as_str()),
        "the holder records the operator: {recorded:?}"
    );
    let owner = Client::connect(
        &format!("ws://127.0.0.1:{}/ws", fixture.port),
        &fixture.token,
    )
    .await?;
    owner
        .call(
            "access.account.revoke",
            json!({"accountId": operator}),
            None,
        )
        .await?;
    let ended = owner.call("agent.wait", theirs, None).await?;
    ensure!(
        ended["status"] == "idle",
        "the revoked operator's turn ran on: {ended}"
    );
    owner.shutdown().await;
    op.shutdown().await;

    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(&home, TIMEOUT).await?;
    ensure!(front.wait().await?.success());
    fixture.stop_owner().await
}
