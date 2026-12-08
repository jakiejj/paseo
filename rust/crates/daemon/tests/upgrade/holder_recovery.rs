//! A marked home whose daemon-started holder stops answering, then dies,
//! while a failed upgrade hands back: the standby and every later start
//! fail closed with the diagnosis, `paseo daemon holder-status` reads the
//! state without changing the home, and a start succeeds only in the states
//! it calls safe. Nothing removes the stale endpoint or starts a
//! replacement owner on its own.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use paseo_daemon::upgrade::{UpgradeOutcome, UpgradeRecord};
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

use super::holder_boot::{STORE, TIMEOUT, provider_pid, provider_requests, unix_client};
use super::holder_prompt::count;
use super::holder_start::{
    ENDPOINT, OWNER_LOCK, alive, command, daemon, endpoint, get, holder_pid, marked_home, owned,
    signal, stop, until,
};
use super::holder_upgrade::{UPGRADE, clean_env, command_of, local, owner, record, upgrade};

const KEEP_MARKER: &str = "Keep the marker";
const SERVE_AGAIN_FAILED: &str = "serving again failed";

pub async fn recovers() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pr").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let result = run(home).await;
    if result.is_err() {
        eprintln!("history: {:#?}", paseo_daemon::upgrade::history(home));
        let mut logs = vec![
            PathBuf::from("agent-runtime/holder.log"),
            PathBuf::from("daemon.log"),
        ];
        for entry in std::fs::read_dir(home)?.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".err") {
                logs.push(entry.file_name().into());
            }
        }
        for log in logs {
            let text = std::fs::read_to_string(home.join(&log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(30).collect();
            eprintln!(
                "--- {}\n{}",
                log.display(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    // Whatever is left: a daemon, the holder (maybe stopped), its adapters.
    if let Some(pid) = owner(home) {
        let _ = signal(pid, "-KILL");
    }
    if let Ok(pid) = holder_pid(home)
        && alive(pid)
    {
        let _ = signal(pid, "-CONT");
        let _ = signal(pid, "-KILL");
    }
    for group in paseo_agents::live_adapter_groups(&home.join(STORE)).unwrap_or_default() {
        kill_group(group);
    }
    result
}

fn kill_group(group: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{group}")])
        .status();
}

/// `paseo daemon holder-status` as JSON; it always exits 0.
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

fn expect(status: &Value, state: &str, retry: &str) -> anyhow::Result<()> {
    ensure!(
        status["state"] == state && status["retry"] == retry,
        "expected {state}/{retry}: {status:#}"
    );
    Ok(())
}

/// What a read-only status check must leave alone.
fn snapshot(home: &Path) -> anyhow::Result<Vec<String>> {
    let mut seen = vec![format!(
        "marker {}",
        std::fs::read_link(home.join("agent-store.owner"))?.display()
    )];
    for path in [
        OWNER_LOCK,
        STORE,
        "agent-holder",
        ENDPOINT,
        "agent-holder/s",
    ] {
        seen.push(match std::fs::symlink_metadata(home.join(path)) {
            Ok(m) => format!(
                "{path} {} {} {} {}",
                m.ino(),
                m.len(),
                m.mtime_nsec(),
                m.mode()
            ),
            Err(_) => format!("{path} absent"),
        });
    }
    seen.push(format!(
        "lock {}",
        std::fs::read_to_string(home.join(OWNER_LOCK)).unwrap_or_default()
    ));
    Ok(seen)
}

/// The service daemon, from the stable path an upgrade installs over.
fn service(bin: &Path, home: &Path, run: usize) -> anyhow::Result<Child> {
    let mut command = Command::new(bin);
    command.args([
        "daemon",
        "run",
        "--holder-fixture",
        "--holder-fixture-start",
    ]);
    clean_env(&mut command, home);
    Ok(command
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(
            home.join(format!("service-{run}.out")),
        )?)
        .stderr(std::fs::File::create(
            home.join(format!("service-{run}.err")),
        )?)
        .kill_on_drop(true)
        .spawn()?)
}

/// A failed-trial attempt whose candidate attached to the holder, then
/// `fault` hits the holder. Returns the attempt's final record, after the
/// standby has tried to serve again.
async fn hand_back_with(
    home: &Path,
    bin: &Path,
    client: Client,
    service_pid: u32,
    fault: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<UpgradeRecord> {
    let attempt = upgrade(
        &client,
        json!({
            "candidate": env!("CARGO_BIN_EXE_paseo"), "install": bin,
            "trial_secs": 60, "skip_preflight": true, "force": true,
        }),
    )
    .await?;
    record(home, &attempt, |r| r.outcome == UpgradeOutcome::Trial).await?;
    client.shutdown().await;
    // The candidate serves on the handed-over sockets, attached to the holder.
    let trial = local(home).await?;
    let candidate = owner(home).context("trial candidate")?;
    ensure!(candidate != service_pid && command_of(candidate).contains("--child"));
    trial.shutdown().await;
    fault()?;
    let failed = record(home, &attempt, |r| {
        r.outcome == UpgradeOutcome::Fail
            && r.reason
                .as_deref()
                .is_some_and(|reason| reason.contains(SERVE_AGAIN_FAILED))
    })
    .await?;
    Ok(failed)
}

async fn run(home: &Path) -> anyhow::Result<()> {
    // A home that was never cut over has nothing to diagnose, and the
    // check creates nothing in it.
    let legacy = status(home).await?;
    expect(&legacy, "not_marked", "safe")?;
    ensure!(
        std::fs::read_dir(home)?.next().is_none(),
        "holder-status wrote to the home"
    );

    let store = home.join(STORE);
    marked_home(home, UPGRADE).await?;
    let before_any = status(home).await?;
    expect(&before_any, "stopped", "safe")?;
    ensure!(
        !home.join(OWNER_LOCK).exists(),
        "the check took the owner lock"
    );

    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let mut first = service(&bin, home, 1)?;
    let first_pid = first.id().context("service pid")?;
    let client = unix_client(home, &mut first).await?;
    let holder = holder_pid(home)?;
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        client
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": "codex", "prompt": "needs permission"}),
                None,
            )
            .await?,
    )?;
    let id = created.id.clone();
    let mut agent = get(&client, &id).await?;
    tokio::time::timeout(TIMEOUT, async {
        while agent.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
            agent = get(&client, &id).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("the first turn did not block on its permission")??;
    let provider = provider_pid(&store, &agent)?;

    // Serving: the lock owner, the recorded holder and the process that
    // answers the probe are one pid, and the check leaves the lease alone.
    let serving = status(home).await?;
    expect(&serving, "serving", "safe")?;
    let facts = &serving["facts"];
    for key in ["lock_pid", "recorded_pid", "peer_pid"] {
        ensure!(facts[key] == holder, "{key}: {serving:#}");
    }
    ensure!(facts["daemon_pid"] == first_pid, "{serving:#}");
    ensure!(
        facts["live_adapters"]
            .as_array()
            .is_some_and(|groups| groups.contains(&json!(provider))),
        "{serving:#}"
    );
    assert_eq!(get(&client, &id).await?, agent);

    // 1. The holder stops answering during a failed trial: the candidate's
    // holder check fails the trial, and the standby will not serve again.
    let failed = hand_back_with(home, &bin, client, first_pid, || signal(holder, "-STOP")).await?;
    let reason = failed.reason.clone().unwrap_or_default();
    for needle in ["agent holder", "agent holder unreachable", "SIGCONT"] {
        ensure!(reason.contains(needle), "{needle:?} in {reason}");
    }
    let exited = tokio::time::timeout(TIMEOUT, first.wait()).await??;
    ensure!(!exited.success(), "the standby kept serving: {exited}");
    ensure!(owner(home).is_none(), "a daemon runs without its holder");
    ensure!(alive(holder) && holder_pid(home)? == holder);
    let published = endpoint(home)?;

    let unreachable = status(home).await?;
    expect(&unreachable, "unreachable", "manual")?;
    ensure!(unreachable["facts"]["lock_pid"] == holder);
    ensure!(unreachable["facts"]["lock_process"]["stopped"] == true);
    ensure!(
        unreachable["next"]
            .as_str()
            .is_some_and(|n| n.contains("SIGCONT")),
        "{unreachable:#}"
    );
    // A retry now fails closed the same way and starts no second owner.
    let snap = snapshot(home)?;
    let refused = tokio::time::timeout(TIMEOUT, daemon(home, 2)?.wait_with_output()).await??;
    ensure!(
        !refused.status.success(),
        "a daemon attached to a stopped holder"
    );
    let stderr = std::fs::read_to_string(home.join("daemon-2.err"))?;
    ensure!(
        stderr.contains("agent holder unreachable") && stderr.contains("SIGCONT"),
        "{stderr}"
    );
    assert_eq!(snapshot(home)?, snap);
    assert_eq!(endpoint(home)?, published);

    // 2. Resumed, it is safe to retry: the next daemon attaches to the same
    // holder, agent and provider.
    signal(holder, "-CONT")?;
    expect(&status(home).await?, "serving", "safe")?;
    let mut second = service(&bin, home, 3)?;
    let second_pid = second.id().context("service pid")?;
    let client = unix_client(home, &mut second).await?;
    assert_eq!(holder_pid(home)?, holder);
    assert_eq!(get(&client, &id).await?, agent);
    assert_eq!(provider_pid(&store, &agent)?, provider);

    // 3. The holder dies during a failed trial: same fail-closed standby,
    // now with a stale endpoint that nothing removes.
    let failed = hand_back_with(home, &bin, client, second_pid, || signal(holder, "-KILL")).await?;
    until("the killed holder to exit", || !alive(holder)).await?;
    let reason = failed.reason.clone().unwrap_or_default();
    for needle in ["agent holder died", KEEP_MARKER] {
        ensure!(reason.contains(needle), "{needle:?} in {reason}");
    }
    ensure!(
        !reason.to_lowercase().contains("remove the marker"),
        "{reason}"
    );
    let exited = tokio::time::timeout(TIMEOUT, second.wait()).await??;
    ensure!(!exited.success(), "the standby kept serving: {exited}");
    ensure!(owner(home).is_none(), "a daemon runs without its holder");

    let snap = snapshot(home)?;
    let died = status(home).await?;
    expect(&died, "died", "manual")?;
    ensure!(died["facts"]["lock_pid"].is_null() && died["facts"]["endpoint"] == true);
    let next = died["next"].as_str().unwrap_or_default();
    ensure!(
        next.contains(KEEP_MARKER) && !next.to_lowercase().contains("remove the marker"),
        "{died:#}"
    );
    assert_eq!(snapshot(home)?, snap, "holder-status changed the home");
    let initialized = count(&provider_requests(home)?, "initialize");
    let refused = tokio::time::timeout(TIMEOUT, daemon(home, 4)?.wait_with_output()).await??;
    ensure!(
        !refused.status.success(),
        "a daemon started without its holder"
    );
    let stderr = std::fs::read_to_string(home.join("daemon-4.err"))?;
    ensure!(
        stderr.contains("agent holder died") && stderr.contains("attach to marked agent holder"),
        "{stderr}"
    );
    ensure!(!owned(home)?, "a replacement holder was started");
    assert_eq!(snapshot(home)?, snap, "the failed start changed the home");
    assert_eq!(count(&provider_requests(home)?, "initialize"), initialized);

    // 4. Operator recovery, outside the product: once no holder or adapter
    // of this home runs, the operator clears the stale endpoint. The check
    // then calls a start safe, and the new holder reopens the same store.
    for group in died["facts"]["live_adapters"]
        .as_array()
        .context("live adapters")?
    {
        kill_group(u32::try_from(group.as_u64().context("group")?)?);
    }
    std::fs::remove_dir_all(home.join("agent-holder"))?;
    expect(&status(home).await?, "stopped", "safe")?;
    let mut third = daemon(home, 5)?;
    let client = unix_client(home, &mut third).await?;
    let restarted = holder_pid(home)?;
    ensure!(restarted != holder && alive(restarted));
    let reopened = get(&client, &id).await?;
    assert_eq!(reopened.id, id);
    assert_eq!(reopened.session_id, agent.session_id);
    client.shutdown().await;
    stop(home, third).await?;
    let after = status(home).await?;
    expect(&after, "serving", "safe")?;
    ensure!(after["facts"]["daemon_pid"].is_null() && after["facts"]["lock_pid"] == restarted);

    // A clean stop leaves nothing behind: safe to start again.
    signal(restarted, "-TERM")?;
    until("the holder to stop", || !alive(restarted)).await?;
    let stopped = status(home).await?;
    expect(&stopped, "stopped", "safe")?;
    ensure!(stopped["facts"]["endpoint"] == false);
    Ok(())
}
