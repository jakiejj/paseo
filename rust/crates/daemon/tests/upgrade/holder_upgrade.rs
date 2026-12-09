//! `daemon.upgrade.start` on a holder-attached daemon: a passive holder
//! probe of the candidate and the standby before the drain (also with
//! `skip_preflight`), a planned upgrade that passes, and a failed trial that
//! hands back after the host database is restored. One holder and one
//! provider process serve the same turn throughout.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use paseo_core::client::Client;
use paseo_daemon::upgrade::{HOLDER_PROBE_OK, UpgradeOutcome, UpgradeRecord};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

use super::holder_boot::{TIMEOUT, provider_pid, provider_requests};
use super::holder_prompt::{Fixture, count, queue, turn_texts};

pub(super) const UPGRADE: &str =
    "\n[upgrade]\ntrial_secs = 2\ndrain_secs = 1\nhealth_every_secs = 1\ncanary = false\n";
const BEFORE: &str = "queued before the upgrade";
// The fake provider scripts "fail", "hang", "crash", "question", "background" and "permission".
const TRIAL: &str = "queued during the rejected trial";
const AFTER: &str = "queued after the handback";
/// How long an upgrade may take to reach its outcome, and a daemon to answer
/// after one. The standby allows a candidate `trial_secs` plus three minutes
/// for its verdict, and a pass then hashes the candidate twice; under heavy
/// load, debug builds take minutes for that. Polls end as soon as it is done.
const OUTCOME_TIMEOUT: Duration = Duration::from_secs(600);
/// The rejected trial's window. The test ends it by killing the candidate,
/// so the window only has to outlast the steps before that, under load.
const REJECTED_TRIAL_SECS: u64 = 600;

pub(super) fn clean_env(command: &mut Command, home: &Path) {
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")))
        .env("HOME", home)
        .env("PASEO_RS_HOME", home);
}

pub(super) fn daemon(bin: &Path, home: &Path) -> anyhow::Result<Child> {
    let mut command = Command::new(bin);
    command.args(["daemon", "run", "--holder-fixture"]);
    clean_env(&mut command, home);
    Ok(command
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(home.join("daemon.out"))?)
        .stderr(std::fs::File::create(home.join("daemon.err"))?)
        .spawn()?)
}

pub(super) fn owner(home: &Path) -> Option<u32> {
    paseo_daemon::pidfile::running(home).ok().flatten()
}

#[cfg(target_os = "linux")]
pub(super) fn command_of(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
        .unwrap_or_default()
}

/// A process's command line (`ps`, where there is no `/proc`).
#[cfg(not(target_os = "linux"))]
pub(super) fn command_of(pid: u32) -> String {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The daemon that owns the home now, once it answers on the local socket.
pub(super) async fn local(home: &Path) -> anyhow::Result<Client> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            if let Ok(client) = Client::connect_unix(&home.join("paseo.sock")).await
                && client.call("daemon.status", json!({}), None).await.is_ok()
            {
                return anyhow::Ok(client);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("no daemon on the local socket")?
}

pub(super) async fn record(
    home: &Path,
    attempt: &str,
    done: impl Fn(&UpgradeRecord) -> bool,
) -> anyhow::Result<UpgradeRecord> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            if let Some(found) = paseo_daemon::upgrade::history(home)
                .into_iter()
                .rev()
                .find(|r| r.attempt == attempt)
                .filter(|r| done(r))
            {
                return anyhow::Ok(found);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("{attempt}: {:?}", paseo_daemon::upgrade::history(home)))?
}

async fn outcome(home: &Path, attempt: &str) -> anyhow::Result<UpgradeRecord> {
    record(home, attempt, |r| r.outcome.finished()).await
}

pub(super) async fn upgrade(local: &Client, params: Value) -> anyhow::Result<String> {
    let started = local.call("daemon.upgrade.start", params, None).await?;
    Ok(started["attempt"]
        .as_str()
        .context("upgrade attempt")?
        .to_owned())
}

async fn texts(client: &Client, id: &Value) -> anyhow::Result<Vec<String>> {
    Ok(queue(client, id)
        .await?
        .iter()
        .filter_map(|p| p["text"].as_str().map(str::to_owned))
        .collect())
}

pub(super) fn kill(pid: u32) -> anyhow::Result<()> {
    let status = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()?;
    ensure!(status.success(), "kill {pid}");
    Ok(())
}

/// The candidate migrated the host database past what the standby reads.
fn migrate_past_standby(home: &Path) -> anyhow::Result<()> {
    let db = rusqlite::Connection::open(home.join("paseo.db"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    let changed = db.execute(
        "UPDATE schema_migrations SET version = version + 1 WHERE owner = 'core'",
        [],
    )?;
    ensure!(changed == 1);
    ensure!(
        paseo_core::db::Db::check_readable(&home.join("paseo.db"), &paseo_daemon::migrations())
            .is_err()
    );
    Ok(())
}

pub async fn upgrades_and_hands_back() -> anyhow::Result<()> {
    let mut fixture = Fixture::start("pu", UPGRADE).await?;
    let result = run(&mut fixture).await;
    if result.is_err() {
        let home = &fixture.home;
        eprintln!("history: {:#?}", paseo_daemon::upgrade::history(home));
        for log in ["daemon.err", "daemon.log"] {
            let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(40).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    result
}

async fn run(fixture: &mut Fixture) -> anyhow::Result<()> {
    let home: PathBuf = fixture.home.clone();
    let home = home.as_path();
    let initial = fixture.initial.clone();
    let id = json!({"id": initial.id});
    let ws_url = format!("ws://127.0.0.1:{}/ws", fixture.port);
    let holder_pid = fixture.owner.id().context("holder pid")?;
    let holder_alive = |fixture: &mut Fixture| -> anyhow::Result<()> {
        ensure!(fixture.owner.try_wait()?.is_none(), "the holder exited");
        ensure!(fixture.owner.id() == Some(holder_pid));
        ensure!(provider_pid(&fixture.store, &initial)? == fixture.initial_provider);
        Ok(())
    };

    // The service's stable path, which a pass replaces.
    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let mut service = daemon(&bin, home)?;
    let first_pid = service.id().context("daemon pid")?;
    let client = local(home).await?;
    ensure!(owner(home) == Some(first_pid));

    // A restart in place cannot check the holder.
    let refused = client
        .call("daemon.update.apply", json!({"version": "99.0.0"}), None)
        .await
        .expect_err("a marked home refuses daemon.update.apply");
    assert_eq!(refused.code, "conflict");
    assert!(
        refused.message.contains("daemon.upgrade.start"),
        "{refused:?}"
    );

    // The probe authenticates but leaves the attached daemon's lease alone.
    let mut probe = Command::new(&bin);
    probe.args(["daemon", "holder-probe"]);
    clean_env(&mut probe, home);
    let probed = probe.output().await?;
    ensure!(probed.status.success(), "{probed:?}");
    assert!(String::from_utf8_lossy(&probed.stdout).starts_with(HOLDER_PROBE_OK));
    assert_eq!(
        client.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );

    let ws = Client::connect(&ws_url, &fixture.token).await?;
    let before = json!({"id": initial.id, "text": BEFORE, "op": "before-upgrade"});
    let accepted = ws.call("agent.prompt", before.clone(), None).await?;
    assert_eq!(accepted["position"], 2);
    let owner_queued = texts(&ws, &id).await?[0].clone();
    ws.shutdown().await;

    // A candidate that cannot attach stops before the drain, even when the
    // preflight is skipped. Nothing changes.
    let bad = home.join("bin/incompatible");
    std::fs::write(&bad, "#!/bin/sh\necho no holder support >&2\nexit 3\n")?;
    std::fs::set_permissions(&bad, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let attempt = upgrade(
        &client,
        json!({"candidate": bad, "install": bin, "skip_preflight": true, "force": true}),
    )
    .await?;
    let refused = outcome(home, &attempt).await?;
    assert_eq!(
        refused.outcome,
        UpgradeOutcome::PreflightFailed,
        "{refused:?}"
    );
    let reason = refused.reason.clone().unwrap_or_default();
    assert!(
        reason.contains("agent holder") && reason.contains("candidate"),
        "{reason}"
    );
    assert!(
        !paseo_daemon::upgrade::history(home)
            .iter()
            .any(|r| r.attempt == attempt && r.outcome == UpgradeOutcome::Draining)
    );
    ensure!(owner(home) == Some(first_pid));
    assert_eq!(
        client.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    holder_alive(fixture)?;

    // Planned upgrade, with the preflight: the candidate attaches to the
    // same holder, turn, approval and queue.
    let attempt = upgrade(
        &client,
        json!({
            "candidate": env!("CARGO_BIN_EXE_paseo"), "install": bin,
            "label": "holder-pass", "force": true,
        }),
    )
    .await?;
    let passed = outcome(home, &attempt).await?;
    assert_eq!(passed.outcome, UpgradeOutcome::Pass, "{passed:?}");
    client.shutdown().await;
    let client = local(home).await?;
    let serving = owner(home).context("upgraded daemon")?;
    ensure!(serving != first_pid, "the candidate serves after the pass");
    ensure!(command_of(serving).contains("--holder-fixture"));
    holder_alive(fixture)?;
    let ws = Client::connect(&ws_url, &fixture.token).await?;
    assert_eq!(
        ws.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    let pending = ws.call("agent.permissions", id.clone(), None).await?;
    ensure!(pending.as_array().is_some_and(|p| p.len() == 1));
    assert_eq!(
        ws.call("agent.prompt", before.clone(), None).await?,
        accepted
    );
    assert_eq!(texts(&ws, &id).await?, [owner_queued.as_str(), BEFORE]);
    ws.shutdown().await;

    // Failed trial: the candidate writes to the holder, migrates the host
    // database and dies. The standby restores the database and attaches again.
    let attempt = upgrade(
        &client,
        json!({
            "candidate": env!("CARGO_BIN_EXE_paseo"), "install": bin,
            "trial_secs": REJECTED_TRIAL_SECS, "skip_preflight": true, "force": true,
        }),
    )
    .await?;
    record(home, &attempt, |r| r.outcome == UpgradeOutcome::Trial).await?;
    client.shutdown().await;
    let trial = local(home).await?;
    let candidate = owner(home).context("trial candidate")?;
    ensure!(candidate != serving && command_of(candidate).contains("--child"));
    holder_alive(fixture)?;
    let ws = Client::connect(&ws_url, &fixture.token).await?;
    assert_eq!(
        ws.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    let during = json!({"id": initial.id, "text": TRIAL, "op": "during-trial"});
    let trial_accepted = ws.call("agent.prompt", during.clone(), None).await?;
    assert_eq!(trial_accepted["position"], 3);
    ws.shutdown().await;
    trial.shutdown().await;
    migrate_past_standby(home)?;
    kill(candidate)?;
    let failed = outcome(home, &attempt).await?;
    assert_eq!(failed.outcome, UpgradeOutcome::Fail, "{failed:?}");
    assert!(failed.db_restored, "{failed:?}");
    let client = local(home).await?;
    ensure!(owner(home) == Some(serving), "the standby serves again");
    holder_alive(fixture)?;

    let ws = Client::connect(&ws_url, &fixture.token).await?;
    assert_eq!(
        ws.call("agent.get", id.clone(), None).await?,
        json!(initial)
    );
    assert_eq!(
        ws.call("agent.permissions", id.clone(), None).await?,
        pending
    );
    assert_eq!(ws.call("agent.prompt", before, None).await?, accepted);
    assert_eq!(ws.call("agent.prompt", during, None).await?, trial_accepted);
    let after = ws
        .call(
            "agent.prompt",
            json!({"id": initial.id, "text": AFTER, "op": "after-handback"}),
            None,
        )
        .await?;
    assert_eq!(after["position"], 4);
    assert_eq!(
        texts(&ws, &id).await?,
        [owner_queued.as_str(), BEFORE, TRIAL, AFTER]
    );

    let answered = ws
        .call(
            "agent.permission.respond",
            json!({
                "id": initial.id,
                "request_id": pending[0]["request_id"],
                "option_id": "accept",
            }),
            None,
        )
        .await?;
    assert_eq!(answered["data"]["answered_by"], "holder-prompt");
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if ws.call("agent.get", id.clone(), None).await?["status"] == "idle"
                && queue(&ws, &id).await?.is_empty()
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("the turn and queue did not finish")??;

    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "initialize"), 1);
    assert_eq!(count(&calls, "thread/start"), 1);
    assert_eq!(count(&calls, "thread/resume"), 0);
    assert_eq!(count(&calls, "turn/interrupt"), 0);
    let turns = turn_texts(&calls);
    let expected = [
        "needs permission",
        owner_queued.as_str(),
        BEFORE,
        TRIAL,
        AFTER,
    ];
    ensure!(
        turns.len() == expected.len()
            && turns
                .iter()
                .zip(expected)
                .all(|(turn, text)| turn.contains(text)),
        "provider turns {turns:?}, expected {expected:?}"
    );
    holder_alive(fixture)?;
    ws.shutdown().await;
    client.shutdown().await;

    // The first process became the anchor; it exits with the daemon it
    // follows. It reads the last owner's clean stop from the pid file and its
    // exit record, so it need not have seen the standby that serves again.
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    let anchor = tokio::time::timeout(TIMEOUT, service.wait())
        .await
        .context("the anchor did not exit")??;
    if !anchor.success() {
        bail!("the anchor exited with {anchor}");
    }
    let host = rusqlite::Connection::open(home.join("paseo.db"))?;
    let tables: u64 = host.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('agents', 'prompt_ops')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 0);
    fixture.stop_owner().await
}
