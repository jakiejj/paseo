//! An upgrade from the previous build to this one on a holder home, as CI
//! deploys it: the previous build (`$PASEO_UPGRADE_FROM`, a `paseo` binary)
//! runs the home in process with `[holder] enabled = true`, an ordinary
//! deploy of itself cuts it over, and the deploy of this build then passes,
//! attached to the running holder or replacing it (a protocol bump, or a
//! refresh of the idle holder of another build).
//! The agent keeps its provider session and runs its next turn.
//!
//! Without `$PASEO_UPGRADE_FROM` the test reports itself skipped: build the
//! previous release (or take the installed binary) and point it there.

use std::path::Path;

use anyhow::{Context, ensure};
use paseo_daemon::upgrade::history;
use paseo_protocol::types::Agent;
use serde_json::json;

use super::holder_boot::{TIMEOUT, provider_requests};
use super::holder_enable::{ENABLED, cli, config, deploy, idle, isolated};
use super::holder_prompt::{count, turn_texts};
use super::holder_start::{alive, get, holder_pid};
use super::holder_upgrade::{local, owner};

pub const FROM: &str = "PASEO_UPGRADE_FROM";
const FIRST: &str = "a turn on the previous build";
const NEXT: &str = "a turn after the upgrade";

pub async fn upgrades_from_the_previous_build() -> anyhow::Result<()> {
    let Some(previous) = std::env::var_os(FROM) else {
        eprintln!("skipped: set {FROM} to the previous build's paseo binary");
        return Ok(());
    };
    let previous = std::path::PathBuf::from(previous);
    isolated(|home| Box::pin(async move { run(&home, &previous).await })).await
}

async fn run(home: &Path, previous: &Path) -> anyhow::Result<()> {
    let port = super::free_port()?;
    std::fs::create_dir(home.join("work"))?;
    config(home, port, ENABLED)?;
    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(previous, &bin)?;
    let mut service = cli(&bin, home, &["daemon", "run"])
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
                json!({"workspace_id": workspace, "provider": "codex", "prompt": FIRST}),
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

    // The previous build cuts the home over to its holder.
    let (attempt, passed) = deploy(&bin, home, previous, "cutover", &[]).await?;
    let records: Vec<_> = history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect();
    ensure!(passed, "the previous build did not cut over: {records:?}");
    let old_holder = holder_pid(home)?;

    // This build's deploy: the CI's upgrade from the running build.
    let (attempt, passed) = deploy(
        &bin,
        home,
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        "this-build",
        &[],
    )
    .await?;
    let records: Vec<_> = history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect();
    ensure!(
        passed,
        "the upgrade to this build did not pass: {records:?}"
    );
    // A bump, or a refresh of the idle holder of another build.
    let replaced = records
        .iter()
        .any(|r| r.holder_bump.is_some() || r.holder_refresh.is_some());
    let holder = holder_pid(home)?;
    ensure!(alive(holder), "no holder after the upgrade");
    ensure!(
        replaced == (holder != old_holder),
        "holder {old_holder} -> {holder}, replaced {replaced}: {records:?}"
    );

    let client = local(home).await?;
    ensure!(owner(home).is_some(), "nothing serves");
    let agent = get(&client, &id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(session.as_str()),
        "the provider session changed: {agent:?}"
    );
    client
        .call(
            "agent.prompt",
            json!({"id": id, "text": NEXT, "op": "after-upgrade"}),
            None,
        )
        .await?;
    idle(&client, &id).await?;
    let loads_before = count(&provider_requests(home)?, "thread/resume");
    let reloaded: Agent = serde_json::from_value(
        client
            .call("agent.session.reload", json!({"id": id}), None)
            .await?,
    )?;
    ensure!(
        reloaded.session_id.as_deref() == Some(session.as_str()),
        "reload changed the provider session: {reloaded:?}"
    );
    let requests = provider_requests(home)?;
    let loads_after = count(&requests, "thread/resume");
    ensure!(
        loads_after == loads_before + 1,
        "reload did not resume the provider"
    );
    let turns = turn_texts(&requests);
    ensure!(
        turns.last().is_some_and(|t| t.contains(NEXT)),
        "provider turns {turns:?}"
    );
    client.shutdown().await;

    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    let stopped = tokio::time::timeout(TIMEOUT, service.wait())
        .await
        .context("the service did not stop")??;
    ensure!(stopped.success(), "the service exited with {stopped}");
    Ok(())
}
