use std::path::Path;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};

use super::holder_boot::{STORE, TIMEOUT, provider_pid};
use super::holder_bump::{base_protocol, built, candidate, outcome, prompt};
use super::holder_enable::{ENABLED, cli, deploy, idle, isolated};
use super::holder_start::{alive, get, holder_pid, signal};
use super::holder_upgrade::{local, owner};

const FIRST: &str = "first turn, before the cutover";
const CUTOVER: &str = "first turn in the holder";
const BLOCKED: &str = "needs permission across the deploy";
const QUEUED: &str = "queued behind the approval";
const KILLED: &str = "needs permission when the front dies";
const REFRESHED: &str = "after the holder refresh";
const RESTARTED: &str = "after the restart";

pub async fn qualifies(provider: &'static str) -> anyhow::Result<()> {
    isolated(move |home| Box::pin(async move { run(&home, provider).await })).await
}

fn config(home: &Path, port: u16, extra: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let route = |id: &str, more: &str| {
        let log = home.join(format!("acp-{id}.log"));
        format!(
            "\n[agents.providers.{id}]\ncommand = {exe:?}\n{more}\
             env = {{ {fake} = \"1\", FAKE_ACP_LOG = {log:?}{env} }}\n",
            fake = super::FAKE_ENV,
            env = if id == "antigravity" {
                ", FAKE_ACP_REPLAY_AFTER_LOAD = \"1\""
            } else {
                ""
            },
        )
    };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
             [terminals]\nagent_hooks = false\n\n\
             [agents]\nprobe = false\n{}{}{}\n\
             [upgrade]\ntrial_secs = 2\ndrain_secs = 5\nhealth_every_secs = 1\ncanary = false\n{extra}",
            route("antigravity", "args = [\"acp\"]\n"),
            route("codex", ""),
            route("custom", "name = \"Custom ACP\"\n"),
        ),
    )?;
    Ok(())
}

fn received(home: &Path, provider: &str) -> anyhow::Result<Vec<Value>> {
    let text = std::fs::read_to_string(home.join(format!("acp-{provider}.log")))?;
    Ok(text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect())
}

fn method_count(calls: &[Value], method: &str) -> usize {
    calls.iter().filter(|c| c["method"] == method).count()
}

fn prompts(calls: &[Value]) -> Vec<String> {
    calls
        .iter()
        .filter(|c| c["method"] == "session/prompt")
        .map(|c| c["params"]["prompt"].to_string())
        .collect()
}

async fn block(client: &Client, id: &str, text: &str, op: &str) -> anyhow::Result<Value> {
    prompt(client, id, text, op).await?;
    tokio::time::timeout(TIMEOUT, async {
        while get(client, id).await?.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the turn did not block on its permission")??;
    let pending = client
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(
        pending.as_array().is_some_and(|p| p.len() == 1),
        "{pending}"
    );
    Ok(pending)
}

async fn same_session(client: &Client, id: &str, session: &str) -> anyhow::Result<Agent> {
    let agent = idle(client, id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(session),
        "the agent left session {session}: {agent:?}"
    );
    Ok(agent)
}

async fn stop_front(home: &Path, how: &str) -> anyhow::Result<()> {
    let front = owner(home).context("no daemon")?;
    signal(front, how)?;
    tokio::time::timeout(TIMEOUT, async {
        while alive(front) || owner(home) == Some(front) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("the daemon outlived {how}"))
}

async fn start_front(bin: &Path, home: &Path, name: &str) -> anyhow::Result<Client> {
    let mut child = cli(bin, home, &["daemon", "run"])
        .stdout(std::fs::File::create(home.join(format!("{name}.out")))?)
        .stderr(std::fs::File::create(home.join(format!("{name}.err")))?)
        .kill_on_drop(false)
        .spawn()?;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(status) = child.try_wait()? {
                let err = std::fs::read_to_string(home.join(format!("{name}.err")))?;
                anyhow::bail!("{name} exited {status}: {err}");
            }
            if let Ok(client) = Client::connect_unix(&home.join("paseo.sock")).await
                && client.call("daemon.status", json!({}), None).await.is_ok()
                && owner(home) == child.id()
            {
                return Ok(client);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("{name} did not serve"))?
}

async fn run(home: &Path, provider: &str) -> anyhow::Result<()> {
    let port = super::free_port()?;
    std::fs::create_dir(home.join("work"))?;
    config(home, port, "")?;
    let protocol = base_protocol(home).await?;
    let build = candidate(home, protocol)?;
    let bin = home.join("bin/paseo");
    std::fs::copy(&build, &bin)?;

    cli(&bin, home, &["daemon", "run"])
        .stdout(std::fs::File::create(home.join("daemon.out"))?)
        .stderr(std::fs::File::create(home.join("daemon.err"))?)
        .kill_on_drop(false)
        .spawn()?;
    let client = local(home).await?;
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        client
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": provider, "prompt": FIRST, "mode": "default"}),
                None,
            )
            .await?,
    )?;
    let id = created.id.clone();
    let session = idle(&client, &id)
        .await?
        .session_id
        .context("no provider session")?;
    client.shutdown().await;

    config(home, port, ENABLED)?;
    let (attempt, passed) = deploy(&bin, home, &build, "cutover", &["--skip-preflight"]).await?;
    ensure!(
        passed,
        "the cutover did not pass: {:?}",
        outcome(home, &attempt)
    );
    let holder = holder_pid(home)?;
    ensure!(alive(holder));

    let client = local(home).await?;
    prompt(&client, &id, CUTOVER, "cutover").await?;
    same_session(&client, &id, &session).await?;
    let loads = method_count(&received(home, provider)?, "session/load");
    ensure!(loads >= 1, "the holder did not load the session");

    let pending = block(&client, &id, BLOCKED, "blocked").await?;
    let queued = json!({"id": id, "text": QUEUED, "op": "queued"});
    let accepted = client.call("agent.prompt", queued.clone(), None).await?;
    ensure!(accepted["position"] == 1, "{accepted}");
    let store = home.join(STORE);
    let agent = get(&client, &id).await?;
    let process = provider_pid(&store, &agent)?;
    client.shutdown().await;
    let serving = owner(home).context("no daemon")?;
    let (attempt, passed) = deploy(&bin, home, &build, "attach", &[]).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the deploy did not pass: {records:?}");
    ensure!(
        records
            .iter()
            .all(|r| r.holder_refresh.is_none() && r.holder_bump.is_none()),
        "{records:?}"
    );
    ensure!(
        owner(home).is_some_and(|d| d != serving),
        "the front stayed"
    );
    ensure!(holder_pid(home)? == holder, "the holder changed");
    ensure!(
        provider_pid(&store, &agent)? == process && alive(process),
        "the provider process changed"
    );
    let client = local(home).await?;
    ensure!(get(&client, &id).await?.status == AgentStatus::Blocked);
    let still = client
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(still == pending, "{still} != {pending}");
    ensure!(client.call("agent.prompt", queued, None).await? == accepted);
    let answer = json!({"id": id, "request_id": pending[0]["request_id"], "option_id": "allow"});
    let answered = client
        .call("agent.permission.respond", answer.clone(), None)
        .await?;
    ensure!(answered.is_object(), "{answered}");
    ensure!(
        client
            .call("agent.permission.respond", answer, None)
            .await
            .is_err(),
        "the approval was answered twice"
    );
    same_session(&client, &id, &session).await?;

    let pending = block(&client, &id, KILLED, "killed").await?;
    client.shutdown().await;
    stop_front(home, "-KILL").await?;
    let client = start_front(&bin, home, "daemon-2").await?;
    ensure!(holder_pid(home)? == holder, "the holder changed");
    ensure!(provider_pid(&store, &agent)? == process && alive(process));
    ensure!(get(&client, &id).await?.status == AgentStatus::Blocked);
    let still = client
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(still == pending, "{still} != {pending}");
    client.call("agent.cancel", json!({"id": id}), None).await?;
    same_session(&client, &id, &session).await?;
    let none = client
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(none.as_array().is_some_and(Vec::is_empty), "{none}");
    client.shutdown().await;

    let next = built(home, protocol, "qualify-refresh")?;
    let (attempt, passed) = deploy(&bin, home, &next, "refresh", &[]).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the refresh did not pass: {records:?}");
    ensure!(
        records.last().is_some_and(|r| r.holder_refresh.is_some()),
        "{records:?}"
    );
    let refreshed = holder_pid(home)?;
    ensure!(refreshed != holder && !alive(holder) && !alive(process));
    let client = local(home).await?;
    prompt(&client, &id, REFRESHED, "refreshed").await?;
    same_session(&client, &id, &session).await?;
    client.shutdown().await;

    stop_front(home, "-TERM").await?;
    let stopped = cli(&bin, home, &["daemon", "holder-stop"]).output().await?;
    ensure!(stopped.status.success(), "holder-stop: {stopped:?}");
    ensure!(!alive(refreshed), "the holder kept running");
    let client = start_front(&bin, home, "daemon-3").await?;
    let restarted = holder_pid(home)?;
    ensure!(restarted != refreshed && alive(restarted));
    prompt(&client, &id, RESTARTED, "restarted").await?;
    same_session(&client, &id, &session).await?;
    client.shutdown().await;

    let calls = received(home, provider)?;
    ensure!(
        method_count(&calls, "session/new") == 1,
        "more than one provider session: {calls:?}"
    );
    let turns = prompts(&calls);
    let expected = [
        FIRST, CUTOVER, BLOCKED, QUEUED, KILLED, REFRESHED, RESTARTED,
    ];
    ensure!(
        turns.len() == expected.len() && turns.iter().zip(expected).all(|(t, e)| t.contains(e)),
        "provider turns {turns:?}, expected {expected:?}"
    );
    Ok(())
}
