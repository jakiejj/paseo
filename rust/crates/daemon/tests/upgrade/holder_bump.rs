//! Holder protocol bumps on a home cut over with `[holder] enabled`: the
//! candidate speaks another agent session holder protocol, so it cannot
//! attach to the running holder, and the upgrade replaces the holder too
//! (`paseo_daemon::upgrade`'s `holder_bump`). The candidate is this build
//! behind a script that sets `PASEO_HOLDER_FAULT_PROTOCOL`, which a
//! `holder-fixture` build reads. The installed build is such a script too:
//! a process inherits the variable, so each build sets its own.
//!
//! - [`bumps_and_passes`]: an ordinary deploy, preflight included, while a
//!   turn waits on its approval with a prompt queued. The old holder cannot
//!   stop gracefully within `drain_secs`, so it gets SIGTERM; the candidate's
//!   holder recovers the interrupted turn and runs the queue in the same
//!   provider session. A `--rollback` deploy then bumps back down.
//! - [`hands_back`]: the trial fails after the candidate's holder left the
//!   store in a format this build does not read. The standby stops that
//!   holder, restores the store snapshot, starts its own holder and serves
//!   again.
//!
//! - [`refreshes`]: candidates of the same protocol but another build. With
//!   the agent idle the standby replaces the holder (a holder refresh) and
//!   the session carries on. With a turn running, preflight waits for it to
//!   end and then refreshes. Another binary with the same holder code keeps
//!   the holder at once, with a turn running. With a turn waiting on its approval, preflight
//!   keeps the holder and the turn at once: only a person can end that turn,
//!   so waiting `refresh_wait_secs` would only delay the upgrade. A turn that starts
//!   after preflight chose a refresh (held at the test-only refresh gate)
//!   makes the standby keep the holder too.
//!
//! Each holder, the ones the standby starts included, hands its provider
//! sessions the front's MCP endpoint.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use paseo_daemon::upgrade::{HolderBump, HolderRefresh, UpgradeOutcome, history};
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};

use super::holder_boot::{STORE, TIMEOUT, provider_requests};
use super::holder_enable::{
    ENABLED, cli, config, config_upgrade, deploy, finish_deploy, idle, isolated, start_deploy,
};
use super::holder_prompt::{count, turn_texts};
use super::holder_start::{alive, get, holder_pid, signal};
use super::holder_upgrade::{command_of, local, owner, record};

const FIRST: &str = "first turn, in the holder";
const BLOCKED: &str = "needs permission across the bump";
const QUEUED: &str = "queued across the bump";
const AFTER: &str = "after the bump";
const BACK: &str = "after the bump back";

pub async fn bumps_and_passes() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { pass(&home).await })).await
}

pub async fn hands_back() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { fail(&home).await })).await
}

pub async fn refreshes() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { refresh(&home).await })).await
}

pub async fn refresh_hands_back_busy() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { fail_refresh(&home).await })).await
}

#[cfg(feature = "extras")]
pub async fn replaces_old_once_idle() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { old_holder(&home).await })).await
}

/// A home cut over to the holder by a deploy, served from `bin`, with an
/// idle agent that has a provider session.
struct Home {
    port: u16,
    bin: PathBuf,
    serving: u32,
    holder: u32,
    protocol: u32,
    id: String,
    session: String,
}

async fn cut_over(home: &Path) -> anyhow::Result<Home> {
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
    local(home).await?.shutdown().await;
    config(home, port, ENABLED)?;
    let (attempt, passed) = deploy(&bin, home, &build, "cutover", &["--skip-preflight"]).await?;
    ensure!(
        passed,
        "the cutover did not pass: {:?}",
        outcome(home, &attempt)
    );
    ensure!(endpoint_protocol(home)? == protocol);
    let client = local(home).await?;
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        client
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": "codex", "prompt": FIRST}),
                None,
            )
            .await?,
    )?;
    let session = idle(&client, &created.id)
        .await?
        .session_id
        .context("no provider session")?;
    client.shutdown().await;
    Ok(Home {
        port,
        bin,
        serving: owner(home).context("no daemon")?,
        holder: holder_pid(home)?,
        protocol,
        id: created.id,
        session,
    })
}

/// This build's holder protocol.
pub(super) async fn base_protocol(home: &Path) -> anyhow::Result<u32> {
    let said = cli(
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        home,
        &["daemon", "holder-capable"],
    )
    .output()
    .await?;
    let said = String::from_utf8_lossy(&said.stdout);
    Ok(said
        .trim()
        .strip_prefix("holder-capable protocol ")
        .and_then(|rest| rest.split(' ').next())
        .with_context(|| format!("holder-capable said {said:?}"))?
        .parse()?)
}

/// This build, speaking holder protocol `protocol` and reporting the holder
/// build `build`.
pub(super) fn built(home: &Path, protocol: u32, build: &str) -> anyhow::Result<PathBuf> {
    let real = home.join("bin/paseo-real");
    let script = home.join(format!("bin/paseo-{build}"));
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nPASEO_HOLDER_FAULT_PROTOCOL={protocol} PASEO_HOLDER_FAULT_BUILD={build} exec '{}' \"$@\"\n",
            real.display()
        ),
    )?;
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(script)
}

/// This build, speaking holder protocol `protocol`.
pub(super) fn candidate(home: &Path, protocol: u32) -> anyhow::Result<PathBuf> {
    let real = home.join("bin/paseo-real");
    std::fs::create_dir_all(home.join("bin"))?;
    if !real.exists() {
        std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &real)?;
    }
    let script = home.join(format!("bin/paseo-protocol-{protocol}"));
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nPASEO_HOLDER_FAULT_PROTOCOL={protocol} exec '{}' \"$@\"\n",
            real.display()
        ),
    )?;
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(script)
}

/// The protocol in the running holder's endpoint record.
fn endpoint_protocol(home: &Path) -> anyhow::Result<u32> {
    let record: Value =
        serde_json::from_slice(&std::fs::read(home.join("agent-holder/endpoint.json"))?)?;
    Ok(u32::try_from(
        record["protocol"].as_u64().context("no protocol")?,
    )?)
}

pub(super) fn outcome(home: &Path, attempt: &str) -> Vec<paseo_daemon::upgrade::UpgradeRecord> {
    history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect()
}

/// The trial record's note on the holder replacement.
pub(super) fn bump_note(home: &Path, attempt: &str) -> anyhow::Result<String> {
    outcome(home, attempt)
        .into_iter()
        .find(|r| r.outcome == UpgradeOutcome::Trial)
        .and_then(|r| r.reason)
        .with_context(|| format!("no trial note: {:?}", outcome(home, attempt)))
}

/// The provider session launches (`thread/start`, `thread/resume`) so far:
/// each one's Paseo MCP URL is the front's.
fn mcp_urls_are_the_fronts(calls: &[Value], port: u16) -> anyhow::Result<usize> {
    let url = format!("http://127.0.0.1:{port}/mcp");
    let launches: Vec<&Value> = calls
        .iter()
        .filter(|c| c["method"] == "thread/start" || c["method"] == "thread/resume")
        .collect();
    for call in &launches {
        let got = &call["params"]["config"]["mcp_servers"]["paseo"]["url"];
        ensure!(
            got == url.as_str(),
            "{} with MCP URL {got}, not {url}",
            call["method"]
        );
    }
    Ok(launches.len())
}

pub(super) async fn prompt(
    client: &Client,
    id: &str,
    text: &str,
    op: &str,
) -> anyhow::Result<Value> {
    Ok(client
        .call(
            "agent.prompt",
            json!({"id": id, "text": text, "op": op}),
            None,
        )
        .await?)
}

async fn pass(home: &Path) -> anyhow::Result<()> {
    let h = cut_over(home).await?;
    let bumped = h.protocol + 1;
    let candidate = candidate(home, bumped)?;

    // A turn waiting on its approval, a prompt queued behind it.
    let client = local(home).await?;
    prompt(&client, &h.id, BLOCKED, "blocked-once").await?;
    tokio::time::timeout(TIMEOUT, async {
        while get(&client, &h.id).await?.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the turn did not block on its permission")??;
    let accepted = prompt(&client, &h.id, QUEUED, "queued-once").await?;
    ensure!(accepted["position"] == 1, "{accepted}");
    client.shutdown().await;

    // The ordinary deploy of a build with another holder protocol.
    let (attempt, passed) = deploy(&h.bin, home, &candidate, "bump", &[]).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the bump did not pass: {records:?}");
    let last = records.last().context("no record")?;
    ensure!(
        last.holder_bump
            == Some(HolderBump {
                from: h.protocol,
                to: bumped
            }),
        "{last:?}"
    );
    let note = bump_note(home, &attempt)?;
    ensure!(
        note.contains(&format!("agent holder protocol {} to {bumped}", h.protocol))
            && note.contains("SIGTERM"),
        "{note}"
    );
    let holder = holder_pid(home)?;
    ensure!(holder != h.holder && alive(holder) && !alive(h.holder));
    ensure!(endpoint_protocol(home)? == bumped);
    ensure!(!home.join(format!("upgrade/{attempt}.agents.db")).exists());
    let serving = owner(home).context("no daemon")?;
    ensure!(serving != h.serving && command_of(serving).contains("paseo-real"));

    // The interrupted turn ends, its queue runs, in the same provider session.
    let client = local(home).await?;
    let agent = idle(&client, &h.id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(h.session.as_str()),
        "{agent:?}"
    );
    let pending = client
        .call("agent.permissions", json!({"id": h.id}), None)
        .await?;
    ensure!(pending.as_array().is_some_and(Vec::is_empty), "{pending}");
    prompt(&client, &h.id, AFTER, "after-bump").await?;
    idle(&client, &h.id).await?;
    client.shutdown().await;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1, "one provider session");
    let turns = turn_texts(&calls);
    let expected = [FIRST, BLOCKED, QUEUED, AFTER];
    ensure!(
        turns.len() == expected.len() && turns.iter().zip(expected).all(|(t, e)| t.contains(e)),
        "provider turns {turns:?}, expected {expected:?}"
    );

    // Back to the previous build: a bump the other way.
    let install = h.bin.display().to_string();
    let started = cli(
        &h.bin,
        home,
        &[
            "--json",
            "daemon",
            "upgrade",
            "--rollback",
            "--install",
            &install,
            "--label",
            "rollback",
            "--skip-preflight",
        ],
    )
    .output()
    .await?;
    ensure!(started.status.success(), "rollback: {started:?}");
    let started: Value = serde_json::from_slice(&started.stdout)?;
    let attempt = started["attempt"].as_str().context("attempt")?.to_owned();
    let done = record(home, &attempt, |r| r.outcome.finished()).await?;
    ensure!(done.outcome == UpgradeOutcome::Pass, "{done:?}");
    ensure!(
        done.holder_bump
            == Some(HolderBump {
                from: bumped,
                to: h.protocol
            }),
        "{done:?}"
    );
    ensure!(endpoint_protocol(home)? == h.protocol);
    let back = holder_pid(home)?;
    ensure!(back != holder && alive(back) && !alive(holder));
    let client = local(home).await?;
    prompt(&client, &h.id, BACK, "after-rollback").await?;
    let agent = idle(&client, &h.id).await?;
    ensure!(agent.session_id.as_deref() == Some(h.session.as_str()));
    client.shutdown().await;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1, "one provider session");
    ensure!(turn_texts(&calls).last().is_some_and(|t| t.contains(BACK)));
    // The cutover's holder, the bumped one and the one bumped back each
    // launched the session.
    let launches = mcp_urls_are_the_fronts(&calls, h.port)?;
    ensure!(launches >= 3, "{launches} provider session launches");
    Ok(())
}

async fn refresh(home: &Path) -> anyhow::Result<()> {
    let h = cut_over(home).await?;
    // Read by the daemon the next deploy starts: its preflight waits up to a
    // minute for busy agents.
    config_upgrade(home, h.port, "refresh_wait_secs = 60\n", ENABLED)?;

    // Idle: another build of the same protocol replaces the holder.
    let next = built(home, h.protocol, "refresh-1")?;
    let (attempt, passed) = deploy(&h.bin, home, &next, "refresh", &[]).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the refresh did not pass: {records:?}");
    let last = records.last().context("no record")?;
    ensure!(
        last.holder_bump.is_none()
            && last.holder_refresh
                == Some(HolderRefresh {
                    from: Some(paseo_daemon::HOLDER_CODE.into()),
                    to: "refresh-1".into(),
                }),
        "{last:?}"
    );
    let note = bump_note(home, &attempt)?;
    ensure!(
        note.contains("agent holder build") && note.contains("stopped idle"),
        "{note}"
    );
    let holder = holder_pid(home)?;
    ensure!(holder != h.holder && alive(holder) && !alive(h.holder));
    ensure!(endpoint_protocol(home)? == h.protocol);
    let client = local(home).await?;
    prompt(&client, &h.id, AFTER, "after-refresh").await?;
    let agent = idle(&client, &h.id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(h.session.as_str()),
        "{agent:?}"
    );

    // Running, then idle within the wait: preflight waits, then the holder
    // is replaced. The old daemon serves meanwhile, so the turn can be ended.
    running(&client, &h.id, "hang-at-refresh-2").await?;
    client.shutdown().await;
    let waits = said(home, WAITS);
    let later = built(home, h.protocol, "refresh-2")?;
    let attempt = start_deploy(&h.bin, home, &later, "wait", &[]).await?;
    until_said(home, WAITS, waits).await?;
    // Read by the daemon this deploy starts: it gives up at once.
    config_upgrade(home, h.port, "refresh_wait_secs = 2\n", ENABLED)?;
    let client = local(home).await?;
    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    client.shutdown().await;
    let passed = finish_deploy(&h.bin, home, &attempt).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the waiting refresh did not pass: {records:?}");
    let last = records.last().context("no record")?;
    ensure!(
        last.holder_refresh
            == Some(HolderRefresh {
                from: Some("refresh-1".into()),
                to: "refresh-2".into(),
            }),
        "{last:?}"
    );
    let replaced = holder_pid(home)?;
    ensure!(replaced != holder && alive(replaced) && !alive(holder));

    // Another binary with the same holder code (an app, docs or script
    // change): preflight keeps the holder at once, without waiting for the
    // running turn, and the turn carries on.
    let client = local(home).await?;
    idle(&client, &h.id).await?;
    running(&client, &h.id, "hang-at-same-code").await?;
    client.shutdown().await;
    config_upgrade(home, h.port, "refresh_wait_secs = 60\n", ENABLED)?;
    let waits = said(home, WAITS);
    let same = said(home, SAME);
    let script = built(home, h.protocol, "refresh-2")?;
    let other = home.join("bin/paseo-refresh-2-again");
    let text = std::fs::read_to_string(&script)?;
    std::fs::write(&other, format!("{text}# another binary\n"))?;
    std::fs::set_permissions(&other, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let (attempt, passed) = deploy(&h.bin, home, &other, "same-code", &[]).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the same-code deploy did not pass: {records:?}");
    ensure!(
        said(home, SAME) > same && said(home, WAITS) == waits,
        "preflight waited for busy agents on the same holder code"
    );
    ensure!(
        records
            .iter()
            .all(|r| r.holder_refresh.is_none() && r.holder_bump.is_none()),
        "{records:?}"
    );
    ensure!(
        holder_pid(home)? == replaced && alive(replaced),
        "the holder with the same code was replaced"
    );
    let client = local(home).await?;
    ensure!(get(&client, &h.id).await?.status == AgentStatus::Running);
    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    client.shutdown().await;

    // Waiting on its approval: only a person can end the turn, so the next
    // build keeps the holder without waiting for it.
    let client = local(home).await?;
    idle(&client, &h.id).await?;
    blocked(&client, &h.id, "blocked-at-refresh-3").await?;
    client.shutdown().await;
    config_upgrade(home, h.port, "refresh_wait_secs = 60\n", ENABLED)?;
    let waits = said(home, WAITS);
    let skips = said(home, SKIPS);
    let kept = built(home, h.protocol, "refresh-3")?;
    let (attempt, passed) = deploy(&h.bin, home, &kept, "busy", &[]).await?;
    ensure!(
        said(home, WAITS) == waits && said(home, SKIPS) > skips,
        "preflight waited on a turn that waits on a person"
    );
    let records = outcome(home, &attempt);
    ensure!(passed, "the busy deploy did not pass: {records:?}");
    ensure!(
        records
            .iter()
            .all(|r| r.holder_refresh.is_none() && r.holder_bump.is_none()),
        "{records:?}"
    );
    ensure!(
        holder_pid(home)? == replaced && alive(replaced),
        "the busy holder was replaced"
    );
    let client = local(home).await?;
    ensure!(get(&client, &h.id).await?.status == AgentStatus::Blocked);

    // Idle at preflight, but a turn starts before the standby stops the
    // holder: the holder refuses to stop and keeps the turn.
    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    idle(&client, &h.id).await?;
    client.shutdown().await;
    let gate = home.join("upgrade/refresh-gate");
    std::fs::write(&gate, b"")?;
    let raced = built(home, h.protocol, "refresh-4")?;
    let attempt = start_deploy(&h.bin, home, &raced, "race", &[]).await?;
    let reached = home.join("upgrade/refresh-gate.reached");
    tokio::time::timeout(TIMEOUT, async {
        while !reached.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("preflight did not reach the refresh gate")?;
    let client = local(home).await?;
    blocked(&client, &h.id, "blocked-after-preflight").await?;
    client.shutdown().await;
    std::fs::remove_file(&gate)?;
    let passed = finish_deploy(&h.bin, home, &attempt).await?;
    let records = outcome(home, &attempt);
    ensure!(passed, "the raced deploy did not pass: {records:?}");
    ensure!(
        records.iter().any(|r| r
            .holder_refresh
            .as_ref()
            .is_some_and(|r| r.to == "refresh-4")),
        "preflight chose no refresh: {records:?}"
    );
    ensure!(
        records.last().is_some_and(|r| r.holder_refresh.is_none()),
        "{records:?}"
    );
    let note = bump_note(home, &attempt)?;
    ensure!(note.contains("kept, not refresh-4"), "{note}");
    ensure!(
        holder_pid(home)? == replaced && alive(replaced),
        "the holder with a turn was replaced"
    );
    let client = local(home).await?;
    ensure!(get(&client, &h.id).await?.status == AgentStatus::Blocked);
    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    client.shutdown().await;

    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1, "one provider session");
    let launches = mcp_urls_are_the_fronts(&calls, h.port)?;
    ensure!(launches >= 3, "{launches} provider session launches");
    Ok(())
}

/// A deploy kept the holder because an agent was busy. The daemon says so once,
/// never touches the running turn, and replaces the holder when it ends. A
/// holder that still reports another build after that is left alone.
#[cfg(feature = "extras")]
async fn old_holder(home: &Path) -> anyhow::Result<()> {
    const ALERTED: &str = "agent holder still runs an old build";
    const REPLACED: &str = "agents are idle: replacing the agent holder";
    let h = cut_over(home).await?;
    let (url, pushes) = super::holder_events::ntfy().await?;
    let extra =
        format!("{ENABLED}\n[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n");
    let keys = "refresh_idle_secs = 2\nrefresh_alert_secs = 1\n";
    config_upgrade(home, h.port, keys, &extra)?;
    let client = local(home).await?;
    // Preflight does not wait for a turn that waits on a person.
    blocked(&client, &h.id, "blocked-across-deploy").await?;
    client.shutdown().await;
    let next = built(home, h.protocol, "stale-1")?;
    let (attempt, passed) = deploy(&h.bin, home, &next, "stale", &[]).await?;
    ensure!(passed, "{:?}", outcome(home, &attempt));
    until_said(home, ALERTED, 0).await?;
    // Longer than the idle wait and the alert wait.
    tokio::time::sleep(Duration::from_secs(4)).await;
    ensure!(said(home, ALERTED) == 1, "alerted more than once");
    let alerts: Vec<String> = super::holder_events::pushed(&pushes)
        .into_iter()
        .filter(|p| p.contains("Waiting for"))
        .collect();
    ensure!(
        alerts.len() == 1 && alerts[0].contains(" in work") && !alerts[0].contains(FIRST),
        "{alerts:?}"
    );
    ensure!(holder_pid(home)? == h.holder && alive(h.holder));
    let client = local(home).await?;
    ensure!(get(&client, &h.id).await?.status == AgentStatus::Blocked);
    let status = holder_update(&client, "pending").await?;
    ensure!(status["update"]["since"].is_i64(), "{status}");
    ensure!(status["busy_agents"][0]["id"] == h.id, "{status}");

    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    client.shutdown().await;
    until_said(home, REPLACED, 0).await?;
    let holder = replaced(home, h.holder).await?;
    let client = local(home).await?;
    prompt(&client, &h.id, AFTER, "after-replace").await?;
    let agent = idle(&client, &h.id).await?;
    ensure!(agent.session_id.as_deref() == Some(h.session.as_str()));
    holder_update(&client, "current").await?;
    client.shutdown().await;
    // Idle again for longer than the idle wait: the new holder has this build.
    tokio::time::sleep(Duration::from_secs(4)).await;
    ensure!(said(home, REPLACED) == 1 && holder_pid(home)? == holder);

    // As if a restart for the next build had left a holder of another build.
    // Also with notifications off: the alert waits for CI.
    config_upgrade(home, h.port, keys, ENABLED)?;
    rusqlite::Connection::open(home.join("paseo.db"))?.execute(
        "INSERT INTO kv (k, v) VALUES ('upgrade.stale_holder', ?1)",
        [json!({"pid": h.holder, "since": 0, "tried": "stale-2"}).to_string()],
    )?;
    let client = local(home).await?;
    blocked(&client, &h.id, "blocked-across-second").await?;
    client.shutdown().await;
    let next = built(home, h.protocol, "stale-2")?;
    let (attempt, passed) = deploy(&h.bin, home, &next, "tried", &[]).await?;
    ensure!(passed, "{:?}", outcome(home, &attempt));
    until_said(home, ALERTED, 1).await?;
    let client = local(home).await?;
    client
        .call("agent.cancel", json!({"id": h.id}), None)
        .await?;
    idle(&client, &h.id).await?;
    holder_update(&client, "kept").await?;
    client.shutdown().await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    ensure!(
        said(home, REPLACED) == 1 && holder_pid(home)? == holder,
        "restarted the holder again for a build it was already restarted for"
    );
    let alert = std::fs::read_to_string(home.join("upgrade/old-holder-alert"))?;
    ensure!(alert.contains(" in work"), "{alert}");
    Ok(())
}

/// `daemon.holder.status` once it reports `state`.
#[cfg(feature = "extras")]
async fn holder_update(client: &Client, state: &str) -> anyhow::Result<serde_json::Value> {
    let mut last = serde_json::Value::Null;
    let wait = async {
        loop {
            let params = json!({"include_busy": true});
            last = client.call("daemon.holder.status", params, None).await?;
            if last["update"]["state"] == state {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let waited = tokio::time::timeout(TIMEOUT, wait).await;
    waited.with_context(|| format!("holder update never became {state}: {last}"))??;
    Ok(last)
}

/// The holder that serves after `old`.
#[cfg(feature = "extras")]
async fn replaced(home: &Path, old: u32) -> anyhow::Result<u32> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Ok(pid) = holder_pid(home)
                && pid != old
                && alive(pid)
                && !alive(old)
                && local(home).await.is_ok()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("the old holder was not replaced")
}

/// What the daemon logs when a refresh waits for busy agents.
const WAITS: &str = "refresh waits for busy agents to go idle";
/// What the daemon logs when a busy agent waits on a person.
const SKIPS: &str = "agents wait on a person";
/// What the daemon logs when the candidate has the running holder's code.
const SAME: &str = "agent holder kept: same holder code";

/// Prompt `id` with a turn that runs until it is cancelled, and wait until
/// it runs.
async fn running(client: &Client, id: &str, op: &str) -> anyhow::Result<()> {
    prompt(client, id, "hang until cancelled", op).await?;
    tokio::time::timeout(TIMEOUT, async {
        while get(client, id).await?.status != AgentStatus::Running {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the turn did not start")?
}

/// Prompt `id` with a turn that waits on its approval, and wait until it does.
pub(super) async fn blocked(client: &Client, id: &str, op: &str) -> anyhow::Result<()> {
    prompt(client, id, BLOCKED, op).await?;
    tokio::time::timeout(TIMEOUT, async {
        while get(client, id).await?.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the turn did not block on its permission")?
}

/// How often the daemon log says `text`.
fn said(home: &Path, text: &str) -> usize {
    std::fs::read_to_string(home.join("daemon.log"))
        .unwrap_or_default()
        .matches(text)
        .count()
}

/// Until the daemon log says `text` more often than `before`.
async fn until_said(home: &Path, text: &str, before: usize) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while said(home, text) <= before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("the daemon never said {text:?}"))
}

// A compatible holder can accept new work during the trial. The standby
// must reconnect to that owner if the candidate daemon subsequently dies.
async fn fail_refresh(home: &Path) -> anyhow::Result<()> {
    let h = cut_over(home).await?;
    let candidate = built(home, h.protocol, "refresh-then-fail")?;
    let attempt = start_deploy(
        &h.bin,
        home,
        &candidate,
        "refresh-then-fail",
        &["--skip-preflight", "--trial-secs", "600"],
    )
    .await?;
    let record_trial = record(home, &attempt, |r| r.outcome == UpgradeOutcome::Trial).await?;
    ensure!(record_trial.holder_refresh.is_some(), "{record_trial:?}");
    let holder = holder_pid(home)?;
    ensure!(holder != h.holder && alive(holder));
    let trial = local(home).await?;
    let child = owner(home).context("trial candidate")?;
    ensure!(child != h.serving && command_of(child).contains("--child"));
    blocked(&trial, &h.id, "blocked-in-trial").await?;
    let id = json!({"id":h.id});
    let pending = trial.call("agent.permissions", id.clone(), None).await?;
    ensure!(pending[0]["request_id"].is_string(), "{pending}");
    ensure!(prompt(&trial, &h.id, QUEUED, "queued-in-trial").await?["position"] == 1);
    trial.shutdown().await;
    signal(child, "-KILL")?;
    let failed = record(home, &attempt, |r| r.outcome.finished()).await?;
    ensure!(
        failed.outcome == UpgradeOutcome::Fail && !failed.agent_store_restored,
        "{failed:?}"
    );
    let client = local(home).await?;
    ensure!(owner(home) == Some(h.serving));
    ensure!(
        holder_pid(home)? == holder && alive(holder),
        "the failed refresh killed the busy holder"
    );
    ensure!(!home.join(format!("upgrade/{attempt}.agents.db")).exists());
    assert_eq!(client.call("agent.permissions", id, None).await?, pending);
    let reply = json!({"id":h.id, "request_id":pending[0]["request_id"], "option_id":"accept"});
    client
        .call("agent.permission.respond", reply.clone(), None)
        .await?;
    ensure!(
        client
            .call("agent.permission.respond", reply, None)
            .await
            .is_err()
    );
    let agent = idle(&client, &h.id).await?;
    ensure!(agent.session_id.as_deref() == Some(h.session.as_str()));
    client.shutdown().await;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1);
    assert_eq!(count(&calls, "turn/interrupt"), 0);
    let turns = turn_texts(&calls);
    let expected = [FIRST, BLOCKED, QUEUED];
    ensure!(
        turns.len() == expected.len() && turns.iter().zip(expected).all(|(t, e)| t.contains(e)),
        "provider turns {turns:?}"
    );
    Ok(())
}

async fn fail(home: &Path) -> anyhow::Result<()> {
    let h = cut_over(home).await?;
    let bumped = h.protocol + 1;
    let candidate = candidate(home, bumped)?;
    let attempt = start_deploy(
        &h.bin,
        home,
        &candidate,
        "bump-then-fail",
        &["--skip-preflight", "--trial-secs", "600"],
    )
    .await?;
    record(home, &attempt, |r| r.outcome == UpgradeOutcome::Trial).await?;
    let theirs = holder_pid(home)?;
    ensure!(theirs != h.holder && alive(theirs) && !alive(h.holder));
    ensure!(endpoint_protocol(home)? == bumped);
    let trial = local(home).await?;
    let child = owner(home).context("trial candidate")?;
    ensure!(child != h.serving && command_of(child).contains("--child"));
    trial.shutdown().await;

    // The candidate's holder leaves a store this build does not read.
    {
        let store = rusqlite::Connection::open(home.join(STORE))?;
        store.busy_timeout(Duration::from_secs(5))?;
        store.pragma_update(None, "user_version", 1_000_000)?;
    }
    signal(child, "-KILL")?;
    let failed = record(home, &attempt, |r| r.outcome.finished()).await?;
    ensure!(failed.outcome == UpgradeOutcome::Fail, "{failed:?}");
    ensure!(
        failed.holder_bump
            == Some(HolderBump {
                from: h.protocol,
                to: bumped
            })
            && failed.agent_store_restored,
        "{failed:?}"
    );
    ensure!(
        !failed
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("handback")),
        "{failed:?}"
    );
    ensure!(
        home.join(format!("upgrade/{attempt}.failed.agents.db"))
            .exists()
    );
    ensure!(!home.join(format!("upgrade/{attempt}.agents.db")).exists());

    // The standby serves again with its own holder on the restored store.
    let client = local(home).await?;
    ensure!(owner(home) == Some(h.serving), "the standby does not serve");
    let ours = holder_pid(home)?;
    ensure!(ours != theirs && alive(ours) && !alive(theirs));
    ensure!(endpoint_protocol(home)? == h.protocol);
    let agent = get(&client, &h.id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(h.session.as_str()),
        "{agent:?}"
    );
    prompt(&client, &h.id, AFTER, "after-handback").await?;
    idle(&client, &h.id).await?;
    client.shutdown().await;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1, "one provider session");
    let turns = turn_texts(&calls);
    ensure!(
        turns.len() == 2 && turns[0].contains(FIRST) && turns[1].contains(AFTER),
        "provider turns {turns:?}"
    );
    // The holder the standby started on the handback resumed the session.
    let launches = mcp_urls_are_the_fronts(&calls, h.port)?;
    ensure!(launches >= 2, "{launches} provider session launches");
    ensure!(
        std::fs::read_to_string(&h.bin)?.contains(&format!("PROTOCOL={} ", h.protocol)),
        "the failed candidate was installed"
    );
    Ok(())
}
