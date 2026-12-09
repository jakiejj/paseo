//! A Bakery-shaped home (a cluster, a schedule and a heartbeat on a Codex
//! agent) cut over to the agent session holder: the front keeps the
//! host-owned cluster and schedules, their agent calls reach the one holder
//! runtime, the runtime's other methods are forwarded to the holder, and
//! what neither serves is fenced. The cutover still refuses workspace-target
//! schedules, threads and other providers.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use serde_json::{Value, json};

use super::holder_boot::{
    FAKE_CODEX, STORE, TIMEOUT, launch_token, provider_requests, unix_client,
};
use super::holder_cutover::{MARKER, cutover, daemon, legacy_rows, refused, run_turn};
use super::holder_prompt::{count, turn_texts};
use super::holder_start::{CLIENT, alive, holder_pid, signal, stop, until};

const SCHEDULED: &str = "scheduled check of the build queue";
const HEARTBEAT: &str = "heartbeat: report progress";
const FENCED: &str = "not served while the agent session holder owns this home's agents";

pub async fn keeps_host_services() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pm").tempdir_in("/tmp")?;
    let root = temp.path().canonicalize()?;
    let home = root.join("home");
    std::fs::create_dir(&home)?;
    let result = run(&root, &home).await;
    if result.is_err() {
        for log in ["agent-runtime/holder.log", "daemon.log"] {
            let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(40).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    if let Ok(Some(pid)) = paseo_daemon::pidfile::running(&home) {
        let _ = signal(pid, "-KILL");
    }
    if let Ok(pid) = holder_pid(&home)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    result
}

fn sql(home: &Path, statement: &str) -> anyhow::Result<usize> {
    let db = rusqlite::Connection::open(home.join("paseo.db"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db.execute(statement, [])?)
}

fn rows(home: &Path, table: &str) -> anyhow::Result<i64> {
    let db = rusqlite::Connection::open_with_flags(
        home.join("paseo.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
}

async fn fenced(
    client: &Client,
    method: &str,
    params: Value,
    host: Option<String>,
) -> anyhow::Result<()> {
    let error = client
        .call(method, params, host)
        .await
        .err()
        .with_context(|| format!("{method} was served"))?;
    ensure!(
        error.code == "unavailable" && error.message.contains(FENCED),
        "{method}: {error:?}"
    );
    Ok(())
}

/// One MCP JSON-RPC request to `url` with `token`, as an agent sends it.
async fn mcp(url: &str, token: &str, body: Value) -> anyhow::Result<(u16, Value)> {
    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .body(body.to_string())
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

/// A sent run of `schedule` that started at or after `since`.
async fn sent(client: &Client, schedule: &str, since: i64) -> anyhow::Result<Value> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let logs = client
                .call("schedule.logs", json!({"id": schedule}), None)
                .await?;
            if let Some(run) = logs.as_array().into_iter().flatten().find(|run| {
                run["status"] == "sent" && run["started_at"].as_i64().is_some_and(|t| t >= since)
            }) {
                return anyhow::Ok(run.clone());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("schedule {schedule} sent nothing"))?
}

async fn run(root: &Path, home: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(home.join("work"))?;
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
    let token = Ctx::open(Config::load(home)?)?
        .auth
        .issue_client(CLIENT)
        .await?
        .1;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    // The legacy daemon: a Codex agent with a finished turn, and a cluster.
    let mut legacy = daemon(home, "legacy-1", &[])?;
    let local = unix_client(home, &mut legacy).await?;
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"]
        .as_str()
        .context("workspace")?
        .to_owned();
    let ws = Client::connect(&ws_url, &token).await?;
    let created = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "Bakery agent"}),
            None,
        )
        .await?;
    let id = created["id"].as_str().context("agent id")?.to_owned();
    run_turn(home, &ws, &id, "first legacy turn", "legacy-1").await?;
    let cluster = ws
        .call(
            "cluster.create",
            json!({"name": "bakery-shaped", "address": "none"}),
            None,
        )
        .await?;
    let cluster_id = cluster["id"].as_str().context("cluster id")?.to_owned();
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, legacy).await?;

    // A schedule on the agent and the agent's own heartbeat, both paused.
    let ctx = Ctx::open(Config::load(home)?)?;
    let host_id = ctx.host_id.clone();
    let agent_token = ctx
        .auth
        .issue_agent("bakery-agent", &id, &workspace)
        .await?
        .1;
    drop(ctx);
    let mut legacy = daemon(home, "legacy-2", &[])?;
    unix_client(home, &mut legacy).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    let schedule = ws
        .call(
            "schedule.create",
            json!({
                "name": "build-queue", "prompt": SCHEDULED,
                "cadence": {"type": "every", "every_ms": 1000},
                "target": {"kind": "agent", "agent_id": id},
            }),
            None,
        )
        .await?;
    let agent = Client::connect(&ws_url, &agent_token).await?;
    let heartbeat = agent
        .call(
            "heartbeat.create",
            json!({"name": "progress", "prompt": HEARTBEAT, "every_ms": 1000}),
            None,
        )
        .await?;
    agent.shutdown().await;
    let schedules = [
        schedule["id"].as_str().context("schedule id")?.to_owned(),
        heartbeat["id"].as_str().context("heartbeat id")?.to_owned(),
    ];
    for id in &schedules {
        ws.call("schedule.pause", json!({"id": id, "paused": true}), None)
            .await?;
    }
    ws.shutdown().await;
    stop(home, legacy).await?;
    let clustered = rows(home, "cluster_entries")?;
    ensure!(clustered > 0, "the cluster wrote no entries");
    assert_eq!(rows(home, "schedules")?, 2);
    let legacy_agents = legacy_rows(home)?;

    // What the front cannot carry is still refused, on a disposable copy.
    let copy = root.join("copy");
    let copied = std::process::Command::new("cp")
        .args(["-a"])
        .arg(home)
        .arg(&copy)
        .status()?;
    ensure!(copied.success());
    let definition = json!({
        "name": "nightly", "prompt": "build", "cadence": {"type": "every", "every_ms": 60000},
        "target": {"kind": "workspace", "workspace_id": workspace, "provider": "codex"},
    });
    let target = definition["target"].to_string();
    sql(
        &copy,
        &format!(
            "INSERT INTO schedules(id, name, target, heartbeat, definition, next_at, paused) \
             VALUES ('sch_workspace', 'nightly', '{target}', 0, '{definition}', NULL, 1)"
        ),
    )?;
    refused(&cutover(&copy, &[]).await?, "target a workspace")?;
    sql(&copy, "DELETE FROM schedules WHERE id='sch_workspace'")?;
    sql(
        &copy,
        "INSERT INTO threads(id, title, created_by, created_at) VALUES ('thr_1', 'standup', 'me', 1)",
    )?;
    refused(&cutover(&copy, &[]).await?, "threads row(s)")?;
    sql(&copy, "DELETE FROM threads")?;
    sql(
        &copy,
        "UPDATE agents SET json=json_set(json, '$.provider', 'opencode')",
    )?;
    refused(
        &cutover(&copy, &[]).await?,
        "provider other than native Codex or Claude Code",
    )?;
    ensure!(
        !copy.join(MARKER).exists(),
        "a refused cutover marked the copy"
    );

    // The cutover keeps the cluster and the schedules in the host database.
    let done = cutover(home, &[]).await?;
    ensure!(done.status.success(), "{done:?}");
    assert_eq!(rows(home, "cluster_entries")?, clustered);
    assert_eq!(rows(home, "schedules")?, 2);

    // The front starts the holder and serves the host-owned services.
    let mut front = daemon(
        home,
        "front",
        &["--holder-fixture", "--holder-fixture-start"],
    )?;
    unix_client(home, &mut front).await?.shutdown().await;
    let holder = holder_pid(home)?;
    let ws = Client::connect(&ws_url, &token).await?;
    let record = ws.call("cluster.get", json!({}), None).await?;
    assert_eq!(record["id"], cluster_id.as_str());
    let hosts = ws.call("host.list", json!({}), None).await?;
    ensure!(
        hosts
            .as_array()
            .is_some_and(|h| h.iter().any(|h| h["id"] == host_id.as_str())),
        "{hosts}"
    );
    let listed = ws.call("schedule.list", json!({}), None).await?;
    let mut ids: Vec<_> = listed
        .as_array()
        .context("schedules")?
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    let mut expected = schedules.to_vec();
    expected.sort();
    assert_eq!(ids, expected);

    // Resumed, both deliver into the holder's agent through its one provider.
    let calls = provider_requests(home)?;
    let (initialized, resumed) = (count(&calls, "initialize"), count(&calls, "thread/resume"));
    let since = paseo_daemon::upgrade::now_ms();
    for id in &schedules {
        ws.call("schedule.pause", json!({"id": id, "paused": false}), None)
            .await?;
    }
    for id in &schedules {
        let run = sent(&ws, id, since).await?;
        ensure!(
            run["detail"].as_str().is_some_and(|d| !d.is_empty()),
            "{run}"
        );
    }
    for id in &schedules {
        ws.call("schedule.pause", json!({"id": id, "paused": true}), None)
            .await?;
    }
    until("the scheduled turns", || {
        provider_requests(home).is_ok_and(|calls| {
            let turns = turn_texts(&calls);
            turns.iter().any(|t| t.contains(SCHEDULED))
                && turns.iter().any(|t| t.contains(HEARTBEAT))
        })
    })
    .await?;
    let calls = provider_requests(home)?;
    assert_eq!(
        count(&calls, "initialize"),
        initialized + 1,
        "one provider, in the holder"
    );
    assert_eq!(count(&calls, "thread/resume"), resumed + 1);
    assert_eq!(holder_pid(home)?, holder);

    // The agent's own token is the one the holder issued at its launch: the
    // front's MCP endpoint answers it as that agent. The token the legacy
    // daemon issued for it is stale.
    let (url, bearer) = launch_token(home)?;
    let (status, tools) = mcp(
        &url,
        &bearer,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await?;
    ensure!(status == 200, "{status}: {tools}");
    ensure!(
        tools["result"]["tools"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["name"] == "heartbeat_create")),
        "{tools}"
    );
    let (status, beat) = mcp(
        &url,
        &bearer,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "heartbeat_create", "arguments": {
                "name": "self-check", "prompt": "report", "every_ms": 3_600_000,
            }},
        }),
    )
    .await?;
    ensure!(
        status == 200 && beat["result"]["isError"] != true,
        "{status}: {beat}"
    );
    let listed = ws.call("schedule.list", json!({}), None).await?;
    ensure!(
        listed.as_array().is_some_and(|all| all.iter().any(|s| {
            s["heartbeat"] == true
                && s["definition"]["name"] == "self-check"
                && s["definition"]["target"]["agent_id"] == id.as_str()
        })),
        "{listed}"
    );
    let (status, _) = mcp(
        &url,
        &agent_token,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    )
    .await?;
    assert_eq!(status, 401, "the pre-cutover agent token");

    // Revoked in the holder's store, the agent's token stops answering on
    // the front: MCP verifies each request, and a WebSocket already holding
    // it is cut (the front asks the holder again while it is open).
    let holding = Client::connect(&ws_url, &bearer).await?;
    let revoked = rusqlite::Connection::open(home.join(STORE))?.execute(
        "UPDATE tokens SET revoked_at = ?2 WHERE agent_id = ?1 AND revoked_at IS NULL",
        rusqlite::params![id, paseo_daemon::upgrade::now_ms()],
    )?;
    ensure!(revoked >= 1, "no live holder token for {id}");
    tokio::time::timeout(TIMEOUT, holding.closed())
        .await
        .context("the revoked agent's WebSocket stayed open")?;
    ensure!(
        holding.close_reason().is_some_and(|(code, _)| code == 4003),
        "{:?}",
        holding.close_reason()
    );
    let (status, _) = mcp(
        &url,
        &bearer,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}),
    )
    .await?;
    assert_eq!(status, 401, "the revoked holder token");

    // The runtime's other methods reach the holder, also when addressed to
    // this host; the threads, which the holder does not serve, are fenced.
    for (method, params) in [
        ("agent.wait", json!({"id": id, "timeout_ms": 0})),
        ("agent.timeline.get", json!({"id": id, "limit": 1})),
    ] {
        ws.call(method, params.clone(), None)
            .await
            .with_context(|| format!("{method} locally"))?;
        ws.call(method, params, Some(host_id.clone()))
            .await
            .with_context(|| format!("{method} addressed to this host"))?;
    }
    ws.call("provider.list", json!({}), None).await?;
    fenced(&ws, "thread.list", json!({}), None).await?;
    fenced(&ws, "thread.list", json!({}), Some(host_id.clone())).await?;

    // With the runtime's methods forwarded, the front runs a workspace
    // schedule: its agent is created in the holder, waited for and archived.
    let created = ws
        .call("schedule.create", definition.clone(), None)
        .await
        .context("create a workspace schedule")?;
    let created_id = created["id"].as_str().context("schedule id")?.to_owned();
    // Due now rather than at its first cadence.
    let next = paseo_daemon::upgrade::now_ms();
    sql(
        home,
        &format!("UPDATE schedules SET next_at={next} WHERE id='{created_id}'"),
    )?;
    let run = tokio::time::timeout(TIMEOUT, async {
        loop {
            let logs = ws
                .call("schedule.logs", json!({"id": created_id}), None)
                .await?;
            if let Some(run) = logs
                .as_array()
                .and_then(|l| l.first())
                .filter(|r| r["status"] != "running")
            {
                return anyhow::Ok(run.clone());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("the workspace schedule did not run")??;
    ensure!(run["status"] == "sent", "{run}");
    sql(
        home,
        &format!("UPDATE schedules SET paused=1 WHERE id='{created_id}'"),
    )?;
    let scheduled = run["detail"].as_str().context("scheduled agent id")?;
    let scheduled = ws.call("agent.get", json!({"id": scheduled}), None).await?;
    ensure!(scheduled["archived"] == true, "{scheduled}");
    let live = ws
        .call("agent.list", json!({"archived": false}), None)
        .await?;
    ensure!(live.as_array().is_some_and(|a| a.len() == 1), "{live}");
    // agent.archive reaches the holder too, here addressed to this host.
    let archived = ws
        .call("agent.archive", json!({"id": id}), Some(host_id.clone()))
        .await
        .context("agent.archive addressed to this host")?;
    ensure!(archived["archived"] == true, "{archived}");
    let live = ws
        .call("agent.list", json!({"archived": false}), None)
        .await?;
    ensure!(live.as_array().is_some_and(|a| a.is_empty()), "{live}");

    // The legacy rows stay as the cutover found them.
    assert_eq!(legacy_rows(home)?, legacy_agents);
    ws.shutdown().await;
    stop(home, front).await?;
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;
    Ok(())
}
