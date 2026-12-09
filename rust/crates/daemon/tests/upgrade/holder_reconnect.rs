//! An attached daemon after transient holder socket loss: it reattaches to
//! the same holder generation and process, only while it still holds the
//! lease, and never launches an owner. Idempotent requests (reads, and a
//! prompt or create with an `op`) are sent again after a lost reply and
//! applied once, with the original caller; others report an unknown outcome.
//! Status probes never move the lease. A foreign controller, a new holder
//! generation and a missing endpoint fence the daemon for good.
//!
//! The holder drops chosen replies after applying them
//! (`PASEO_HOLDER_FAULT_DROP_REPLY`, the `holder-fault` feature).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};
use tokio::process::Child;

use super::holder_boot::{STORE, TIMEOUT, provider_requests, unix_client};
use super::holder_prompt::{count, queue, turn_texts};
use super::holder_start::{
    CLIENT, ENDPOINT, alive, command, get, holder_pid, marked_home, owned, signal, stop, until,
};

const FAULTS: &str = "agent.create:create-lost,agent.get,agent.prompt:prompt-lost,\
     agent.prompt,agent.permission.respond,agent.prompt:self-denied";
const LOST: &str = "sent again after its reply was lost";
const NO_OP: &str = "sent once without an op";
const REATTACHED: &str = "reattached to the agent holder";

pub async fn reconnects() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pc").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let mut holders = Vec::new();
    let result = run(home, &mut holders).await;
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
    // Whatever is left: a daemon, holders (maybe stopped), their adapters.
    if let Ok(Some(pid)) = paseo_daemon::pidfile::running(home) {
        let _ = signal(pid, "-KILL");
    }
    if let Ok(pid) = holder_pid(home) {
        holders.push(pid);
    }
    for pid in holders {
        if alive(pid) {
            let _ = signal(pid, "-CONT");
            let _ = signal(pid, "-KILL");
        }
    }
    for group in paseo_agents::live_adapter_groups(&home.join(STORE)).unwrap_or_default() {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{group}")])
            .status();
    }
    result
}

fn daemon(home: &Path, run: usize) -> anyhow::Result<Child> {
    Ok(command(
        home,
        &[
            "daemon",
            "run",
            "--holder-fixture",
            "--holder-fixture-start",
        ],
    )
    .env("PASEO_HOLDER_FAULT_DROP_REPLY", FAULTS)
    .stdout(std::fs::File::create(
        home.join(format!("daemon-{run}.out")),
    )?)
    .stderr(std::fs::File::create(
        home.join(format!("daemon-{run}.err")),
    )?)
    .spawn()?)
}

fn reattached(home: &Path) -> usize {
    std::fs::read_to_string(home.join("daemon.log"))
        .unwrap_or_default()
        .matches(REATTACHED)
        .count()
}

async fn status(home: &Path) -> anyhow::Result<Value> {
    let out = command(home, &["daemon", "holder-status"]).output().await?;
    ensure!(out.status.success(), "holder-status: {out:?}");
    let text = String::from_utf8(out.stdout)?;
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("holder-status "))
        .with_context(|| format!("holder-status output: {text}"))?;
    Ok(serde_json::from_str(line)?)
}

async fn serving(home: &Path) -> anyhow::Result<(u64, u64)> {
    let status = status(home).await?;
    ensure!(status["state"] == "serving", "{status:#}");
    Ok((
        status["facts"]["lock_pid"].as_u64().context("lock pid")?,
        status["facts"]["lease"].as_u64().context("lease")?,
    ))
}

fn texts(queued: &[Value]) -> Vec<&str> {
    queued.iter().filter_map(|p| p["text"].as_str()).collect()
}

async fn fails(client: &Client, method: &str, params: Value) -> anyhow::Result<(String, String)> {
    let error = client
        .call(method, params, None)
        .await
        .err()
        .with_context(|| format!("{method} succeeded"))?;
    Ok((error.code, error.message))
}

async fn run(home: &Path, holders: &mut Vec<u32>) -> anyhow::Result<()> {
    let store = home.join(STORE);
    let (port, token) = marked_home(home, "").await?;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");
    let mut first = daemon(home, 1)?;
    let local = unix_client(home, &mut first).await?;
    let holder = holder_pid(home)?;
    holders.push(holder);
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"]
        .as_str()
        .context("workspace")?
        .to_owned();
    local.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    ensure!(reattached(home) == 0);

    // Same-op lost replies: the holder applied the create, then the prompt;
    // the daemon reattaches and sends each again, and the op applies once.
    let create = json!({
        "workspace_id": workspace, "provider": "codex",
        "prompt": "needs permission", "op": "create-lost",
    });
    let created: Agent =
        serde_json::from_value(ws.call("agent.create", create.clone(), None).await?)?;
    ensure!(
        reattached(home) == 1,
        "the lost create reply reattached once"
    );
    let again: Agent = serde_json::from_value(ws.call("agent.create", create, None).await?)?;
    assert_eq!(again.id, created.id);
    let listed = ws.call("agent.list", json!({}), None).await?;
    ensure!(listed.as_array().is_some_and(|a| a.len() == 1), "{listed}");
    let id = created.id.clone();
    let idv = json!({"id": id});
    // A lost read reply is read again.
    let mut agent = get(&ws, &id).await?;
    ensure!(reattached(home) == 2, "the lost read reply reattached");
    tokio::time::timeout(TIMEOUT, async {
        while agent.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
            agent = get(&ws, &id).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("the first turn did not block on its permission")??;
    let (lock, lease) = serving(home).await?;
    ensure!(lock == u64::from(holder) && lease == 3, "lease {lease}");

    let lost = json!({"id": id, "text": LOST, "op": "prompt-lost"});
    let accepted = ws.call("agent.prompt", lost.clone(), None).await?;
    assert_eq!(accepted["position"], 1);
    ensure!(reattached(home) == 3);
    assert_eq!(ws.call("agent.prompt", lost, None).await?, accepted);
    let queued = queue(&ws, &idv).await?;
    assert_eq!(texts(&queued), [LOST]);
    // Sent again as the original caller.
    assert_eq!(queued[0]["sender"], CLIENT);

    // Not idempotent: a prompt without an op is never sent twice.
    let (code, message) = fails(&ws, "agent.prompt", json!({"id": id, "text": NO_OP})).await?;
    assert_eq!(code, "unavailable");
    ensure!(
        message.contains("it may have been applied, so it was not sent again"),
        "{message}"
    );
    assert_eq!(texts(&queue(&ws, &idv).await?), [LOST, NO_OP]);
    ensure!(reattached(home) == 4, "the next request reattached");
    ws.shutdown().await;

    // Authorization holds on the retried request: the agent's own token is
    // refused again, not sent with the daemon's authority.
    stop(home, first).await?;
    let agent_token = Ctx::open(Config::load(home)?)?
        .auth
        .issue_agent("holder-self", &id, &workspace)
        .await?
        .1;
    let mut second = daemon(home, 2)?;
    unix_client(home, &mut second).await?.shutdown().await;
    let own = Client::connect(&ws_url, &agent_token).await?;
    let before = reattached(home);
    let (code, message) = fails(
        &own,
        "agent.prompt",
        json!({"id": id, "text": "not my child", "op": "self-denied"}),
    )
    .await?;
    assert_eq!(code, "forbidden", "{message}");
    ensure!(
        reattached(home) == before + 1,
        "the lost refusal was sent again"
    );
    own.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    assert_eq!(texts(&queue(&ws, &idv).await?), [LOST, NO_OP]);

    // Not idempotent: a permission answer is never sent twice. The answer
    // took, and the turn and queue run once each.
    let pending = ws.call("agent.permissions", idv.clone(), None).await?;
    let (code, message) = fails(
        &ws,
        "agent.permission.respond",
        json!({"id": id, "request_id": pending[0]["request_id"], "option_id": "accept"}),
    )
    .await?;
    assert_eq!(code, "unavailable");
    ensure!(message.contains("was not sent again"), "{message}");
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if get(&ws, &id).await?.status == AgentStatus::Idle
                && queue(&ws, &idv).await?.is_empty()
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("the turn and queue did not finish")??;
    let pending = ws.call("agent.permissions", idv.clone(), None).await?;
    ensure!(pending.as_array().is_some_and(Vec::is_empty), "{pending}");
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "initialize"), 1);
    let turns = turn_texts(&calls);
    let expected = ["needs permission", LOST, NO_OP];
    ensure!(
        turns.len() == expected.len()
            && turns
                .iter()
                .zip(expected)
                .all(|(turn, text)| turn.contains(text)),
        "provider turns {turns:?}"
    );

    // Status versus reconnect: probes never take or move the lease, and an
    // attached daemon goes on without reattaching.
    let (_, lease) = serving(home).await?;
    let before = reattached(home);
    for _ in 0..2 {
        assert_eq!(serving(home).await?.1, lease);
    }
    get(&ws, &id).await?;
    assert_eq!(reattached(home), before);
    assert_eq!(serving(home).await?.1, lease);

    // A stopped holder is unreachable: the daemon reports it and does not
    // reattach until it answers again, then reattaches to the same process.
    signal(holder, "-STOP")?;
    let (code, _) = fails(&ws, "agent.get", idv.clone()).await?;
    assert_eq!(code, "unavailable");
    let stopped = status(home).await?;
    ensure!(
        stopped["state"] == "unreachable" && stopped["retry"] == "manual",
        "{stopped:#}"
    );
    signal(holder, "-CONT")?;
    get(&ws, &id).await?;
    ensure!(reattached(home) > before);
    let (lock, resumed) = serving(home).await?;
    ensure!(lock == u64::from(holder) && resumed > lease);

    // A foreign controller takes the lease: the daemon never takes it back,
    // and stays fenced after the other one leaves.
    let foreign = paseo_agents::holder::Controller::connect_to_store(home, &store).await?;
    let (code, message) = fails(&ws, "agent.get", idv.clone()).await?;
    assert_eq!(code, "unavailable");
    ensure!(
        message.contains("another controller took the lease")
            && message.contains("restart the daemon"),
        "{message}"
    );
    drop(foreign);
    let started = Instant::now();
    let (_, message) = fails(&ws, "agent.get", idv.clone()).await?;
    ensure!(message.contains("fenced"), "{message}");
    ensure!(
        started.elapsed() < Duration::from_secs(2),
        "a fenced link tried the holder"
    );
    assert_eq!(holder_pid(home)?, holder);
    ws.shutdown().await;
    stop(home, second).await?;

    // A restarted daemon attaches again from the start.
    let mut third = daemon(home, 3)?;
    unix_client(home, &mut third).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    assert_eq!(get(&ws, &id).await?.id, id);

    // A new holder generation behind the daemon's back is never adopted.
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;
    let mut replacement = command(home, &["daemon", "holder-run"])
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(home.join("holder-run.err"))?)
        .spawn()?;
    let replaced = replacement.id().context("replacement holder")?;
    holders.push(replaced);
    until("the replacement endpoint", || home.join(ENDPOINT).exists()).await?;
    let (code, message) = fails(&ws, "agent.get", idv.clone()).await?;
    assert_eq!(code, "unavailable");
    ensure!(message.contains("new holder generation"), "{message}");
    let (lock, lease) = serving(home).await?;
    ensure!(
        lock == u64::from(replaced) && lease == 0,
        "the daemon attached to it"
    );
    ws.shutdown().await;
    stop(home, third).await?;

    // A holder that stopped leaves no endpoint: the daemon stays fenced and
    // launches nothing.
    let mut fourth = daemon(home, 4)?;
    unix_client(home, &mut fourth).await?.shutdown().await;
    let ws = Client::connect(&ws_url, &token).await?;
    assert_eq!(get(&ws, &id).await?.id, id);
    signal(replaced, "-TERM")?;
    tokio::time::timeout(TIMEOUT, replacement.wait()).await??;
    let (code, message) = fails(&ws, "agent.get", idv.clone()).await?;
    assert_eq!(code, "unavailable");
    ensure!(message.contains("endpoint is gone"), "{message}");
    ensure!(!owned(home)?, "the daemon launched a holder");
    let stopped = status(home).await?;
    ensure!(stopped["state"] == "stopped", "{stopped:#}");
    ws.shutdown().await;
    stop(home, fourth).await?;
    Ok(())
}
