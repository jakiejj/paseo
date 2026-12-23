//! Agent events reach the daemon through the agent interface when the agent
//! session holder runs the agents: a phone push and the turn-end jj
//! checkpoint for every turn, once, across front replacements.
//!
//! - A turn that ends while no front runs is pushed and checkpointed by the
//!   next front, and its attention item reaches the daemon's table.
//! - A front killed while a push waits out its grace leaves the push and
//!   the checkpoint to the next front, which does each once.
//! - A front replaced with nothing new repeats neither.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use paseo_protocol::types::AgentStatus;
use serde_json::{Value, json};

use super::holder_boot::{STORE, TIMEOUT, unix_client};
use super::holder_start::{alive, daemon, get, holder_pid, marked_home, signal, stop, until};

pub(super) type Pushes = Arc<Mutex<Vec<String>>>;

pub async fn delivers_agent_events() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pe").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let result = run(&home).await;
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

/// A stand-in ntfy server: the body of every post.
pub(super) async fn ntfy() -> anyhow::Result<(String, Pushes)> {
    let pushes: Pushes = Arc::default();
    let p = pushes.clone();
    let app = axum::Router::new().fallback(move |body: String| {
        let p = p.clone();
        async move {
            if let Ok(mut v) = p.lock() {
                v.push(body);
            }
            "{}"
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((url, pushes))
}

pub(super) fn pushed(pushes: &Pushes) -> Vec<String> {
    pushes.lock().map(|v| v.clone()).unwrap_or_default()
}

fn jj(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = std::process::Command::new("jj")
        .args(args)
        .current_dir(dir)
        .output()?;
    ensure!(out.status.success(), "jj {args:?}: {out:?}");
    Ok(())
}

/// The agent's turn checkpoints in the workspace's operation log.
async fn turn_ops(client: &Client, workspace: &str, agent: &str) -> anyhow::Result<usize> {
    let log = client
        .call("jj.op.log", json!({"workspace_id": workspace}), None)
        .await?;
    Ok(log
        .as_array()
        .into_iter()
        .flatten()
        .filter(|op| op["kind"] == "turn" && op["agent_id"] == agent)
        .count())
}

async fn until_turn_ops(
    client: &Client,
    workspace: &str,
    agent: &str,
    n: usize,
) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while turn_ops(client, workspace, agent).await? < n {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("{n} turn checkpoints"))?
}

/// `agent.finished` events the holder recorded.
fn recorded_finishes(home: &Path) -> usize {
    let count = || -> anyhow::Result<i64> {
        let db = rusqlite::Connection::open_with_flags(
            home.join(STORE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(db.query_row(
            "SELECT count(*) FROM changes WHERE topic='agent.events' \
             AND json_extract(delta, '$.kind')='agent.finished'",
            [],
            |r| r.get(0),
        )?)
    };
    count().map_or(0, |n| n as usize)
}

async fn until_status(client: &Client, id: &str, status: AgentStatus) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while get(client, id).await?.status != status {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("agent {id} never {status:?}"))?
}

async fn run(home: &Path) -> anyhow::Result<()> {
    let (url, pushes) = ntfy().await?;
    let (port, token) = marked_home(
        home,
        &format!("\n[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n"),
    )
    .await?;
    let work = home.join("work");
    jj(&work, &["git", "init", "--colocate"])?;
    jj(&work, &["config", "set", "--repo", "user.name", "Test"])?;
    jj(
        &work,
        &["config", "set", "--repo", "user.email", "t@example.com"],
    )?;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    let mut front = daemon(home, 1)?;
    let local = unix_client(home, &mut front).await?;
    let holder = holder_pid(home)?;
    let opened = local
        .call("project.open", json!({"path": work}), None)
        .await?;
    let workspace = opened["workspace"]["id"]
        .as_str()
        .context("workspace")?
        .to_owned();
    local.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    let created = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "events"}),
            None,
        )
        .await?;
    let id = created["id"].as_str().context("agent id")?.to_owned();

    // A turn that ends while no front runs.
    ws.call(
        "agent.prompt",
        json!({"id": id, "text": "wait for holder-stop-first", "op": "gated"}),
        None,
    )
    .await?;
    until_status(&ws, &id, AgentStatus::Running).await?;
    ws.shutdown().await;
    stop(home, front).await?;
    ensure!(alive(holder), "the holder outlives its front");
    std::fs::write(work.join("turn.txt"), "written during the turn\n")?;
    std::fs::write(home.join("holder-stop-first"), "")?;
    until("the holder to finish the turn", || {
        recorded_finishes(home) == 1
    })
    .await?;
    ensure!(pushed(&pushes).is_empty(), "pushed with no front");

    let mut front = daemon(home, 2)?;
    unix_client(home, &mut front).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    until("the push of the turn that ended", || {
        pushed(&pushes).len() == 1
    })
    .await?;
    ensure!(
        pushed(&pushes)[0].contains("finished"),
        "{:?}",
        pushed(&pushes)
    );
    until_turn_ops(&ws, &workspace, &id, 1).await?;
    let attention = ws.call("attention.list", json!({}), None).await?;
    ensure!(
        attention.as_array().is_some_and(|items| items
            .iter()
            .any(|a| a["kind"] == "agent_finished" && a["target"] == id.as_str())),
        "the finished item reaches the daemon: {attention}"
    );

    // Another agent's turn ends (another agent: the same one within the
    // debounce would not notify) and the front dies within the push's grace.
    let second = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "second"}),
            None,
        )
        .await?;
    let second = second["id"].as_str().context("second id")?.to_owned();
    std::fs::write(work.join("second.txt"), "written by the second agent\n")?;
    // A first prompt carries the jj instructions, whose text the fake reads
    // as "hang"; an open gate ends the turn first.
    std::fs::write(home.join("holder-stop-second"), "")?;
    ws.call(
        "agent.prompt",
        json!({"id": second, "text": "holder-stop-second turn", "op": "second"}),
        None,
    )
    .await?;
    until("the second turn's events", || recorded_finishes(home) == 2).await?;
    let pid = front.id().context("front pid")?;
    signal(pid, "-KILL")?;
    let _ = front.wait().await;
    ensure!(alive(holder), "the holder outlives a killed front");
    ensure!(pushed(&pushes).len() == 1, "pushed within the grace");
    ws.shutdown().await;

    let mut front = daemon(home, 3)?;
    unix_client(home, &mut front).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    until("the push the killed front left", || {
        pushed(&pushes).len() == 2
    })
    .await?;
    until_turn_ops(&ws, &workspace, &second, 1).await?;
    ws.shutdown().await;

    // Nothing new: the next front repeats nothing.
    stop(home, front).await?;
    let mut front = daemon(home, 4)?;
    unix_client(home, &mut front).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let bodies: Vec<Value> = pushed(&pushes).into_iter().map(Value::String).collect();
    ensure!(bodies.len() == 2, "pushes: {bodies:?}");
    for agent in [&id, &second] {
        let ops = turn_ops(&ws, &workspace, agent).await?;
        ensure!(ops == 1, "{ops} turn checkpoints for {agent}'s one turn");
    }

    // A permission raises the app's needs-input dot (the agent's
    // `permission_pending` item) on the daemon, and answering clears it.
    let asking = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "asks"}),
            None,
        )
        .await?;
    let asking = asking["id"].as_str().context("asking id")?.to_owned();
    ws.call(
        "agent.prompt",
        json!({"id": asking, "text": "needs permission", "op": "asks"}),
        None,
    )
    .await?;
    until_status(&ws, &asking, AgentStatus::Blocked).await?;
    until_permission_item(&ws, &asking, true).await?;
    let pending = ws.call("agent.permissions", json!({}), None).await?;
    let request = pending
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["agent_id"] == asking.as_str())
        .context("the pending permission")?;
    ws.call(
        "agent.permission.respond",
        json!({"id": asking, "request_id": request["request_id"], "option_id": "accept"}),
        None,
    )
    .await?;
    until_permission_item(&ws, &asking, false).await?;
    ws.shutdown().await;
    stop(home, front).await?;
    Ok(())
}

/// Until `agent`'s `permission_pending` attention item is there (`open`) or gone.
async fn until_permission_item(client: &Client, agent: &str, open: bool) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let items = client.call("attention.list", json!({}), None).await?;
            let found = items.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|a| a["kind"] == "permission_pending" && a["target"] == agent)
            });
            if found == open {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("{agent}'s permission item never open={open}"))?
}
