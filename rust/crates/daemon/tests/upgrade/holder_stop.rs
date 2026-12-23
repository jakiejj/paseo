//! Graceful stop of an authenticated local owner, including a drain with a durable queue.

use std::path::Path;
use std::process::{Output, Stdio};

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::holder_boot::{STORE, TIMEOUT, provider_pid, provider_requests, unix_client};
use super::holder_prompt::{queue, turn_texts};
use super::holder_start::{
    alive, command, daemon, get, holder_pid, marked_home, owned, signal, stop, until,
};

const FIRST: &str = "holder-stop-first";
const SECOND: &str = "holder-stop-second";

pub async fn stops_gracefully() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pst").tempdir_in("/tmp")?;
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
    for group in paseo_provider::procs::live_recorded(&home.join(STORE)).unwrap_or_default() {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{group}")])
            .status();
    }
    result
}

async fn create(client: &Client, workspace: &str, prompt: &str) -> anyhow::Result<Agent> {
    Ok(serde_json::from_value(client.call(
        "agent.create",
        json!({"workspace_id": workspace, "provider": "codex", "prompt": prompt, "op": prompt}),
        None,
    ).await?)?)
}

async fn with_state(client: &Client, id: &str, status: AgentStatus) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if get(client, id).await?.status == status {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("agent {id} did not reach {status:?}"))?
}

/// The stop failed, and its report names each of `facts`.
fn refused(out: Output, facts: &[&str]) -> anyhow::Result<()> {
    let stderr = String::from_utf8(out.stderr)?;
    ensure!(
        !out.status.success() && facts.iter().all(|fact| stderr.contains(fact)),
        "{stderr}"
    );
    Ok(())
}

async fn status(home: &Path) -> anyhow::Result<Value> {
    let out = command(home, &["daemon", "holder-status"]).output().await?;
    ensure!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout)?;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("holder-status "))
        .context("status report")?;
    Ok(serde_json::from_str(line)?)
}

async fn enqueue(client: &Client, id: &str, text: &str) -> anyhow::Result<()> {
    let result = client
        .call(
            "agent.prompt",
            json!({"id": id, "text": text, "op": text}),
            None,
        )
        .await?;
    assert_eq!(result["position"], 1, "{result}");
    Ok(())
}

fn saw_turn(home: &Path, text: &str) -> bool {
    provider_requests(home)
        .is_ok_and(|calls| turn_texts(&calls).iter().any(|turn| turn.contains(text)))
}

fn observed_drain(home: &Path, seconds: u64) -> bool {
    std::fs::read_to_string(home.join("agent-runtime/holder.log")).is_ok_and(|log| {
        log.lines().any(|line| {
            line.contains("agent holder draining for stop")
                && line.contains(&format!("wait_secs={seconds}"))
        })
    })
}

async fn refuse_unknown_secret(home: &Path) -> anyhow::Result<()> {
    let endpoint = home.join("agent-holder");
    let mut hello: Value = serde_json::from_slice(&std::fs::read(endpoint.join("endpoint.json"))?)?;
    hello["secret"] = json!("wrong-secret");
    hello["probe"] = json!(true);
    hello["stop_wait_secs"] = json!(0);
    let frame = serde_json::to_vec(&hello)?;
    let mut socket = tokio::net::UnixStream::connect(endpoint.join("s")).await?;
    socket.write_u32(frame.len().try_into()?).await?;
    socket.write_all(&frame).await?;
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(TIMEOUT, socket.read(&mut byte)).await??,
        0
    );
    Ok(())
}

/// A stop names the store it means. The holder drops a hello for another
/// store, and the CLI refuses an endpoint that does not own the marked store.
async fn refuse_wrong_store(home: &Path, owner: u32) -> anyhow::Result<()> {
    let endpoint = home.join("agent-holder");
    let record = endpoint.join("endpoint.json");
    let original = std::fs::read(&record)?;
    let mut hello: Value = serde_json::from_slice(&original)?;
    let other = home.join("other-agents.db");
    hello["store"] = json!(other);
    hello["probe"] = json!(true);
    hello["stop_wait_secs"] = json!(0);
    let frame = serde_json::to_vec(&hello)?;
    let mut socket = tokio::net::UnixStream::connect(endpoint.join("s")).await?;
    socket.write_u32(frame.len().try_into()?).await?;
    socket.write_all(&frame).await?;
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(TIMEOUT, socket.read(&mut byte)).await??,
        0
    );

    let mut forged: Value = serde_json::from_slice(&original)?;
    forged["store"] = json!(other);
    std::fs::write(&record, serde_json::to_vec(&forged)?)?;
    let out = command(home, &["daemon", "holder-stop"]).output().await;
    std::fs::write(&record, &original)?;
    refused(out?, &["does not own the marked store"])?;
    ensure!(
        alive(owner) && owned(home)?,
        "a wrong-store stop reached the holder"
    );
    Ok(())
}

async fn run(home: &Path) -> anyhow::Result<()> {
    marked_home(home, "").await?;
    let mut front = daemon(home, 1)?;
    let client = unix_client(home, &mut front).await?;
    let owner = holder_pid(home)?;
    refuse_unknown_secret(home).await?;
    refuse_wrong_store(home, owner).await?;
    refused(
        command(home, &["daemon", "holder-stop", "--wait", "6m"])
            .output()
            .await?,
        &["expected a duration"],
    )?;
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let approval = create(&client, workspace, "needs permission").await?;
    with_state(&client, &approval.id, AgentStatus::Blocked).await?;
    let initial = status(home).await?;
    let running_holder = client
        .call("daemon.holder.status", json!({"include_busy": true}), None)
        .await?;
    assert_eq!(running_holder["pid"], owner);
    assert_eq!(running_holder["busy_agents"][0]["id"], approval.id);
    let refused_restart = client
        .call(
            "daemon.holder.restart",
            json!({"expected_pid": owner}),
            None,
        )
        .await
        .expect_err("restart must refuse an unresolved approval");
    assert!(refused_restart.message.contains("waiting for approval"));
    assert!(refused_restart.message.contains(&approval.id));
    refused(
        command(home, &["daemon", "holder-stop"]).output().await?,
        &["waiting for approval", &approval.id],
    )?;
    refused(
        command(home, &["daemon", "holder-stop", "--wait"])
            .output()
            .await?,
        &["waiting for approval", &approval.id],
    )?;
    assert_eq!(
        status(home).await?["facts"]["lease"],
        initial["facts"]["lease"]
    );
    let pending = client
        .call("agent.permissions", json!({"id": approval.id}), None)
        .await?;
    client.call(
        "agent.permission.respond",
        json!({"id": approval.id, "request_id": pending[0]["request_id"], "option_id": "accept"}),
        None,
    ).await?;
    with_state(&client, &approval.id, AgentStatus::Idle).await?;

    let first = create(&client, workspace, FIRST).await?;
    let second = create(&client, workspace, SECOND).await?;
    until("both controlled turns to start", || {
        saw_turn(home, FIRST) && saw_turn(home, SECOND)
    })
    .await?;
    enqueue(&client, &first.id, "resume after timeout").await?;
    enqueue(&client, &second.id, "resume after restart").await?;
    refused(
        command(home, &["daemon", "holder-stop"]).output().await?,
        &["agent busy: ", &first.id, &second.id],
    )?;
    let timeout = command(home, &["daemon", "holder-stop", "--wait", "5"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    until("the stop to drain", || observed_drain(home, 5)).await?;
    let rejected = client
        .call(
            "agent.prompt",
            json!({"id": first.id, "text": "refuse during stop", "op": "stop-refusal"}),
            None,
        )
        .await
        .expect_err("stop must pause prompt admission");
    ensure!(
        rejected.message.contains("draining for a stop"),
        "{rejected}"
    );
    // Forwarded mutations close with prompt admission; ones that only
    // reduce or relabel work stay open so the stop can finish.
    let steered = client
        .call(
            "agent.steer",
            json!({"id": first.id, "text": "refuse steer during stop"}),
            None,
        )
        .await
        .expect_err("stop must pause forwarded mutations");
    ensure!(steered.message.contains("draining for a stop"), "{steered}");
    let renamed = client
        .call(
            "agent.rename",
            json!({"id": first.id, "title": "renamed during stop"}),
            None,
        )
        .await?;
    assert_eq!(renamed["title"], "renamed during stop");
    std::fs::write(home.join(FIRST), "")?;
    with_state(&client, &first.id, AgentStatus::Idle).await?;
    assert!(!saw_turn(home, "resume after timeout"));
    refused(
        timeout.wait_with_output().await?,
        &["timed out waiting for active agent work", &second.id],
    )?;
    until("the held queue to resume after timeout", || {
        saw_turn(home, "resume after timeout")
    })
    .await?;
    with_state(&client, &first.id, AgentStatus::Idle).await?;
    assert_eq!(holder_pid(home)?, owner);
    assert_eq!(
        status(home).await?["facts"]["lease"],
        initial["facts"]["lease"]
    );

    let provider = provider_pid(&home.join(STORE), &second)?;
    client.shutdown().await;
    stop(home, front).await?;
    let stopping = command(home, &["daemon", "holder-stop", "--wait", "10s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    until("the daemon-independent stop to drain", || {
        observed_drain(home, 10)
    })
    .await?;
    std::fs::write(home.join(SECOND), "")?;
    let out = stopping.wait_with_output().await?;
    ensure!(out.status.success(), "{out:?}");
    until("holder process exit", || !alive(owner)).await?;
    ensure!(!alive(provider) && !owned(home)? && !home.join("agent-holder").exists());
    assert_eq!(status(home).await?["state"], "stopped");
    assert!(!saw_turn(home, "resume after restart"));

    let mut front = daemon(home, 2)?;
    let client = unix_client(home, &mut front).await?;
    until("durable queue replay", || {
        saw_turn(home, "resume after restart")
    })
    .await?;
    with_state(&client, &second.id, AgentStatus::Idle).await?;
    assert!(queue(&client, &json!({"id": second.id})).await?.is_empty());
    let calls = provider_requests(home)?;
    assert_eq!(
        turn_texts(&calls)
            .iter()
            .filter(|turn| turn.contains("resume after restart"))
            .count(),
        1
    );
    let front_pid = front.id().context("front process")?;
    let owner_before = holder_pid(home)?;
    client.shutdown().await;
    let restart = command(
        home,
        &["--json", "daemon", "holder-restart", "--wait", "2s"],
    )
    .output()
    .await?;
    ensure!(restart.status.success(), "{restart:?}");
    let restarted: Value = serde_json::from_slice(&restart.stdout)?;
    assert_eq!(restarted["previous_pid"], owner_before);
    assert_ne!(restarted["pid"], owner_before);
    let client = unix_client(home, &mut front).await?;
    let replacement = client.call("daemon.holder.status", json!({}), None).await?;
    assert_eq!(replacement["pid"], holder_pid(home)?);
    assert_eq!(paseo_daemon::pidfile::running(home)?, Some(front_pid));
    assert_eq!(get(&client, &second.id).await?.status, AgentStatus::Idle);
    ensure!(!alive(owner_before), "the previous holder still runs");

    client
        .call(
            "agent.prompt",
            json!({"id": approval.id, "text": "needs permission"}),
            None,
        )
        .await?;
    with_state(&client, &approval.id, AgentStatus::Blocked).await?;
    let force_owner = holder_pid(home)?;
    let stale = client
        .call(
            "daemon.holder.restart",
            json!({"expected_pid": owner_before, "force": true}),
            None,
        )
        .await
        .expect_err("force must not signal a replacement holder");
    assert!(stale.message.contains("agent holder changed"));
    assert_eq!(holder_pid(home)?, force_owner);
    let forced = command(home, &["--json", "daemon", "holder-restart", "--force"])
        .output()
        .await?;
    ensure!(forced.status.success(), "{forced:?}");
    let forced: Value = serde_json::from_slice(&forced.stdout)?;
    assert_eq!(forced["previous_pid"], force_owner);
    assert_ne!(forced["pid"], force_owner);
    client.shutdown().await;
    let client = unix_client(home, &mut front).await?;
    assert_eq!(paseo_daemon::pidfile::running(home)?, Some(front_pid));
    assert_eq!(get(&client, &approval.id).await?.status, AgentStatus::Idle);
    let permissions = client
        .call("agent.permissions", json!({"id": approval.id}), None)
        .await?;
    assert_eq!(permissions, json!([]));
    client.shutdown().await;
    stop(home, front).await?;
    let out = command(home, &["daemon", "holder-stop"]).output().await?;
    ensure!(out.status.success(), "{out:?}");
    assert_eq!(status(home).await?["state"], "stopped");
    Ok(())
}
