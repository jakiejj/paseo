//! A cutover by a daemon whose running executable was moved away, as the
//! macOS deploy does: it runs a build from a staged app bundle with `--exe`
//! naming the installed one, and a pass moves the bundle into place. The next
//! upgrade's standby starts the holder from that stable path, not from the
//! running executable's old path. Here the staged copy is deleted, which is
//! what Linux reports for such a path (`<path> (deleted)`).
//!
//! `holder-status` then probes the running holder, which closes the probe's
//! connection after its answer: on macOS the probe failed with `ENOTCONN`
//! reading the peer's credentials after that.

use std::path::Path;

use anyhow::{Context, ensure};
use paseo_daemon::upgrade::history;
use serde_json::Value;

use super::holder_enable::{ENABLED, cli, config, deploy, isolated};
use super::holder_start::{alive, holder_pid};
use super::holder_upgrade::{command_of, local, owner};

pub async fn cuts_over_from_a_moved_binary() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { run(&home).await })).await
}

async fn run(home: &Path) -> anyhow::Result<()> {
    let port = super::free_port()?;
    std::fs::create_dir(home.join("work"))?;
    config(home, port, "")?;
    let installed = home.join("bin/paseo");
    let staged = home.join("stage/paseo");
    for path in [&installed, &staged] {
        std::fs::create_dir_all(path.parent().context("parent")?)?;
        std::fs::copy(env!("CARGO_BIN_EXE_paseo"), path)?;
    }
    let exe = installed.to_string_lossy();
    let service = cli(&staged, home, &["daemon", "run", "--exe", &exe])
        .stdout(std::fs::File::create(home.join("daemon.out"))?)
        .stderr(std::fs::File::create(home.join("daemon.err"))?)
        .kill_on_drop(false)
        .spawn()?;
    let first = service.id().context("daemon pid")?;
    local(home).await?.shutdown().await;
    ensure!(owner(home) == Some(first));
    // The pass that installed this build moved it away from where it runs.
    std::fs::remove_file(&staged)?;

    let client = local(home).await?;
    let workspace = super::workspace(&client, &home.join("work")).await?;
    client
        .call(
            "terminal.create",
            serde_json::json!({
                "workspace_id": workspace, "command": "/bin/sh", "args": ["-c", "exit 0"]
            }),
            None,
        )
        .await
        .context("starting a PTY holder after the staged binary was moved")?;
    client.shutdown().await;

    config(home, port, ENABLED)?;
    let (attempt, passed) = deploy(
        &installed,
        home,
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        "cutover",
        &["--skip-preflight"],
    )
    .await?;
    let records: Vec<_> = history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect();
    ensure!(passed, "the cutover deploy did not pass: {records:?}");
    let holder = holder_pid(home)?;
    ensure!(alive(holder), "no holder after the cutover");
    let command = command_of(holder);
    ensure!(
        command.contains(&*exe) && command.contains("holder-run"),
        "the holder runs {command:?}, not {exe}"
    );

    // The status probe answers from the running holder.
    let status = cli(&installed, home, &["daemon", "holder-status"])
        .output()
        .await?;
    let said = String::from_utf8_lossy(&status.stdout);
    let status: Value = said
        .lines()
        .find_map(|l| l.strip_prefix("holder-status "))
        .and_then(|j| serde_json::from_str(j).ok())
        .with_context(|| format!("holder-status said {said}"))?;
    ensure!(
        status["facts"]["probe_error"].is_null() && status["state"] != "unreachable",
        "{status}"
    );
    let client = local(home).await?;
    client
        .call("agent.list", serde_json::json!({}), None)
        .await?;
    client.shutdown().await;
    Ok(())
}
