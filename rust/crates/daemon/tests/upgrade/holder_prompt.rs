//! `agent.prompt` through a marked daemon front: the daemon checks the
//! caller's workspace, the persistent holder checks lineage, attributes the
//! sender and applies the op key once, and remains the only provider owner
//! across a daemon replacement.

use std::process::Stdio;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_protocol::types::Agent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use super::holder_boot::{
    FAKE_CODEX, OWNER, STORE, TIMEOUT, WS, daemon, provider_pid, provider_requests, unix_client,
};

const CLIENT: &str = "holder-prompt";
const FIRST: &str = "first through the daemon";
const SECOND: &str = "second through the replacement";

fn turn_texts(calls: &[Value]) -> Vec<String> {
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

fn count(calls: &[Value], method: &str) -> usize {
    calls.iter().filter(|call| call["method"] == method).count()
}

async fn queue(client: &Client, id: &Value) -> anyhow::Result<Vec<Value>> {
    Ok(serde_json::from_value(
        client.call("agent.queue", id.clone(), None).await?,
    )?)
}

pub async fn forwards_prompts() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pp").tempdir_in("/tmp")?;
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

    let mut owner = Command::new(executable)
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")))
        .env("HOME", home)
        .env(OWNER, home)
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
    let (token, agent_token) = {
        let ctx = Ctx::open(Config::load(home)?)?;
        let client = ctx.auth.issue_client(CLIENT).await?.1;
        let agent = ctx
            .auth
            .issue_agent("holder-self", &initial.id, WS)
            .await?
            .1;
        (client, agent)
    };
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
    // The owner's op record lives in the holder store, not the daemon's.
    let owner_op = ws
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": "ignored", "op": "fixture-queue"}),
            None,
        )
        .await?;
    assert_eq!(owner_op["prompt"], blocked[0]["id"]);
    assert_eq!(owner_op["position"], 1);

    // The holder owns lineage: an agent may prompt only its descendants.
    let agent = Client::connect(&ws_url, &agent_token).await?;
    let denied = agent
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": FIRST}),
            None,
        )
        .await
        .expect_err("an agent is not its own child");
    assert_eq!(denied.code, "forbidden");
    assert!(
        denied.message.contains("not one of your child agents"),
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
    assert!(owner.try_wait()?.is_none(), "the holder kept running");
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
    let tables: u64 = host.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('agents', 'prompt_ops')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 0);
    drop(owner.stdin.take());
    ensure!(
        tokio::time::timeout(TIMEOUT, owner.wait())
            .await??
            .success()
    );
    Ok(())
}
