//! A Bakery-shaped home (a cluster, a schedule and a heartbeat on a Codex
//! agent, a workspace-target schedule, and a thread the agent is a member
//! of) cut over to the agent session holder: the front keeps the host-owned
//! cluster, schedules and threads, and their agent calls reach the one
//! holder runtime. The runtime's other methods are forwarded to the holder
//! and what neither serves is fenced. A workspace run creates, waits for and
//! archives its agent in the holder; a thread post prompts its member there;
//! the member answers with the token the holder issued, under the thread's
//! membership and the agent scope rule. The cutover still refuses other
//! providers.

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
const WORKSPACE_RUN: &str = "nightly workspace run";
const BEFORE: &str = "posted before the cutover";
const ASK: &str = "please check the QA run";
const REPLY: &str = "QA run checked";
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

/// One MCP `tools/call` as the agent with `token`; returns its `result`.
async fn tool(url: &str, token: &str, name: &str, arguments: Value) -> anyhow::Result<Value> {
    let (status, body) = mcp(
        url,
        token,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }),
    )
    .await?;
    ensure!(status == 200, "{name}: {status}: {body}");
    Ok(body["result"].clone())
}

/// A succeeded run of `schedule` that started at or after `since`.
async fn succeeded(client: &Client, schedule: &str, since: i64) -> anyhow::Result<Value> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let logs = client
                .call("schedule.logs", json!({"id": schedule}), None)
                .await?;
            if let Some(run) = logs["runs"].as_array().into_iter().flatten().find(|run| {
                run["status"] == "succeeded"
                    && run["started_at"].as_i64().is_some_and(|t| t >= since)
            }) {
                return anyhow::Ok(run.clone());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("schedule {schedule} had no succeeded run"))?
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
    // Not the agent's descendant: out of its scope.
    let outsider = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "Outsider"}),
            None,
        )
        .await?;
    let outsider = outsider["id"].as_str().context("outsider id")?.to_owned();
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
    let nightly = ws
        .call(
            "schedule.create",
            json!({
                "name": "nightly", "prompt": WORKSPACE_RUN,
                "cadence": {"type": "every", "every_ms": 1000},
                "target": {"kind": "workspace", "workspace_id": workspace, "provider": "codex"},
            }),
            None,
        )
        .await?;
    let nightly = nightly["id"].as_str().context("nightly id")?.to_owned();
    ws.call(
        "schedule.pause",
        json!({"id": nightly, "paused": true}),
        None,
    )
    .await?;
    let thread = ws
        .call(
            "thread.create",
            json!({"title": "Luna QA", "workspace": workspace, "members": [id]}),
            None,
        )
        .await?;
    let thread = thread["id"].as_str().context("thread id")?.to_owned();
    ws.call("thread.post", json!({"id": thread, "text": BEFORE}), None)
        .await?;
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
    assert_eq!(rows(home, "schedules")?, 3);
    assert_eq!(rows(home, "threads")?, 1);
    let legacy_agents = legacy_rows(home)?;

    // What the front cannot carry is still refused, on a disposable copy.
    let copy = root.join("copy");
    let copied = std::process::Command::new("cp")
        .args(["-a"])
        .arg(home)
        .arg(&copy)
        .status()?;
    ensure!(copied.success());
    sql(
        &copy,
        "UPDATE agents SET json=json_set(json, '$.provider', 'opencode')",
    )?;
    refused(
        &cutover(&copy, &[]).await?,
        "provider other than Codex, Claude Code, Antigravity or a custom ACP provider",
    )?;
    ensure!(
        !copy.join(MARKER).exists(),
        "a refused cutover marked the copy"
    );

    // The cutover keeps the cluster, the schedules (the workspace one too)
    // and the thread in the host database.
    let done = cutover(home, &[]).await?;
    ensure!(done.status.success(), "{done:?}");
    assert_eq!(rows(home, "cluster_entries")?, clustered);
    assert_eq!(rows(home, "schedules")?, 3);
    assert_eq!(rows(home, "threads")?, 1);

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
    let mut ids: Vec<_> = listed["schedules"]
        .as_array()
        .context("schedules")?
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    let mut expected = schedules.to_vec();
    expected.push(nightly.clone());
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
        let run = succeeded(&ws, id, since).await?;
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
    for name in [
        "heartbeat_create",
        "schedule_create",
        "schedule_list",
        "schedule_inspect",
        "schedule_logs",
        "schedule_pause",
        "schedule_update",
        "schedule_run_once",
        "schedule_delete",
    ] {
        ensure!(
            tools["result"]["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["name"] == name)),
            "{name}: {tools}"
        );
    }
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
        listed["schedules"]
            .as_array()
            .is_some_and(|all| all.iter().any(|s| {
                s["heartbeat"] == true
                    && s["definition"]["name"] == "self-check"
                    && s["definition"]["target"]["agent_id"] == id.as_str()
            })),
        "{listed}"
    );
    // Over MCP the agent sees the workspace schedule and reads its runs;
    // schedules it may not see (heartbeats, the agent-target one) stay hidden.
    let text = |r: &Value| -> anyhow::Result<Value> {
        ensure!(r["isError"] != true, "{r}");
        Ok(serde_json::from_str(
            r["content"][0]["text"].as_str().context("tool text")?,
        )?)
    };
    // Both results are objects, so MCP returns them as structured content too, as on TS.
    let raw = tool(&url, &bearer, "schedule_list", json!({})).await?;
    let listed = text(&raw)?;
    ensure!(raw["structuredContent"] == listed, "{raw}");
    ensure!(
        listed["schedules"]
            .as_array()
            .is_some_and(|l| l.len() == 1 && l[0]["id"] == nightly.as_str()),
        "{listed}"
    );
    let raw = tool(&url, &bearer, "schedule_logs", json!({"id": nightly})).await?;
    let logs = text(&raw)?;
    ensure!(
        logs["runs"].is_array() && raw["structuredContent"] == logs,
        "{raw}"
    );
    let hidden = tool(&url, &bearer, "schedule_logs", json!({"id": schedules[0]})).await?;
    ensure!(
        hidden["isError"] == true && hidden.to_string().contains("not found"),
        "{hidden}"
    );
    let (status, _) = mcp(
        &url,
        &agent_token,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    )
    .await?;
    assert_eq!(status, 401, "the pre-cutover agent token");

    // The thread, its member and its post survive the cutover.
    let read = ws.call("thread.get", json!({"id": thread}), None).await?;
    let me = format!("{host_id}/{id}");
    ensure!(
        read["thread"]["members"]
            .as_array()
            .is_some_and(|m| m.len() == 1 && m[0]["agent"] == me.as_str())
            && read["posts"][0]["text"] == BEFORE,
        "{read}"
    );
    // A user post mentioning the member prompts it in the holder.
    let posted = ws
        .call(
            "thread.post",
            json!({"id": thread, "text": ASK, "mentions": [id]}),
            None,
        )
        .await?;
    assert_eq!(posted["delivered"], json!([me]), "{posted}");
    until("the thread prompt in the holder", || {
        provider_requests(home)
            .is_ok_and(|calls| turn_texts(&calls).iter().any(|t| t.contains(ASK)))
    })
    .await?;
    // The member answers with the token the holder issued: the front checks
    // it with the holder, then the thread's membership.
    let reply = tool(
        &url,
        &bearer,
        "thread_post",
        json!({"id": thread, "text": REPLY}),
    )
    .await?;
    ensure!(reply["isError"] != true, "{reply}");
    let read = ws
        .call("thread.get", json!({"id": thread, "after_seq": 2}), None)
        .await?;
    ensure!(
        read["posts"][0]["text"] == REPLY
            && read["posts"][0]["author_kind"] == "agent"
            && read["posts"][0]["author_id"] == me.as_str(),
        "{read}"
    );
    // Scope: the agent adds an agent that is not its descendant, but may
    // not remove it again.
    let joined = tool(
        &url,
        &bearer,
        "thread_join",
        json!({"id": thread, "agent": outsider}),
    )
    .await?;
    ensure!(joined["isError"] != true, "{joined}");
    let denied = tool(
        &url,
        &bearer,
        "thread_leave",
        json!({"id": thread, "agent": outsider}),
    )
    .await?;
    ensure!(
        denied["isError"] == true
            && denied
                .to_string()
                .contains("not you or one of your child agents"),
        "{denied}"
    );
    // Membership: once removed, the agent cannot post or read.
    ws.call("thread.leave", json!({"id": thread, "agent": id}), None)
        .await?;
    let refused_post = tool(
        &url,
        &bearer,
        "thread_post",
        json!({"id": thread, "text": "again"}),
    )
    .await?;
    ensure!(
        refused_post["isError"] == true
            && refused_post
                .to_string()
                .contains("only threads they are members of"),
        "{refused_post}"
    );
    let listed = tool(&url, &bearer, "thread_list", json!({})).await?;
    ensure!(!listed.to_string().contains(&thread), "{listed}");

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
    // this host.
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
    // Runtime names neither the front nor the holder serves are fenced, also when
    // addressed to this host.
    fenced(&ws, "profiles.no_such_method", json!({}), None).await?;
    fenced(
        &ws,
        "profiles.no_such_method",
        json!({}),
        Some(host_id.clone()),
    )
    .await?;

    // The workspace schedule creates its agent in the holder, waits for its
    // turn and archives it, through the front.
    let since = paseo_daemon::upgrade::now_ms();
    ws.call(
        "schedule.pause",
        json!({"id": nightly, "paused": false}),
        None,
    )
    .await?;
    let run = succeeded(&ws, &nightly, since).await?;
    ws.call(
        "schedule.pause",
        json!({"id": nightly, "paused": true}),
        None,
    )
    .await?;
    let made = run["agent_id"]
        .as_str()
        .context("the run's agent")?
        .to_owned();
    ensure!(made != id && made != outsider, "{run}");
    ensure!(
        run["workspace_id"] == workspace.as_str() && run["detail"].is_null(),
        "{run}"
    );
    let ran = ws.call("agent.get", json!({"id": made}), None).await?;
    ensure!(
        ran["archived"] == true && ran["workspace_id"] == workspace.as_str(),
        "{ran}"
    );
    ensure!(
        turn_texts(&provider_requests(home)?)
            .iter()
            .any(|t| t.contains(WORKSPACE_RUN)),
        "the workspace run's turn did not reach a provider"
    );
    let live = ws
        .call("agent.list", json!({"archived": false}), None)
        .await?;
    ensure!(
        live.as_array()
            .is_some_and(|a| a.len() == 2 && a.iter().all(|a| a["id"] != made.as_str())),
        "{live}"
    );
    assert_eq!(holder_pid(home)?, holder);
    // agent.archive reaches the holder too, here addressed to this host.
    let archived = ws
        .call("agent.archive", json!({"id": id}), Some(host_id.clone()))
        .await
        .context("agent.archive addressed to this host")?;
    ensure!(archived["archived"] == true, "{archived}");
    let live = ws
        .call("agent.list", json!({"archived": false}), None)
        .await?;
    ensure!(
        live.as_array()
            .is_some_and(|a| a.len() == 1 && a[0]["id"] == outsider.as_str()),
        "{live}"
    );

    // The legacy rows stay as the cutover found them.
    assert_eq!(legacy_rows(home)?, legacy_agents);
    ws.shutdown().await;
    stop(home, front).await?;
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;
    Ok(())
}
