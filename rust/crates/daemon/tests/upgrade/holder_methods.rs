//! A holder front serves every method and topic an in-process daemon of the
//! same build serves: what runs in the agent session holder is forwarded,
//! and the host's own services (plugin management, usage sources, skills,
//! forge) run on the front whichever runtime it has. Usage reports answer on
//! both.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use serde_json::{Value, json};

use super::holder_boot::unix_client;
use super::holder_cutover::daemon as run_daemon;
use super::holder_start::{alive, daemon, holder_pid, marked_home, signal, stop};

pub async fn serves_the_daemon_methods() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pq").tempdir_in("/tmp")?;
    let root = temp.path().canonicalize()?;
    let (inproc, front) = (root.join("inproc"), root.join("front"));
    std::fs::create_dir(&inproc)?;
    std::fs::create_dir(&front)?;
    let result = run(&inproc, &front).await;
    for home in [&inproc, &front] {
        if let Ok(Some(pid)) = paseo_daemon::pidfile::running(home) {
            let _ = signal(pid, "-KILL");
        }
    }
    if let Ok(pid) = holder_pid(&front)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    result
}

/// Every method and topic name `rpc.list` reports.
async fn names(client: &Client) -> anyhow::Result<BTreeSet<String>> {
    let list = client.call("rpc.list", Value::Null, None).await?;
    let names = list
        .as_array()
        .context("rpc.list is a list")?
        .iter()
        .filter_map(|m| m["name"].as_str().map(String::from))
        .collect::<BTreeSet<_>>();
    ensure!(!names.is_empty(), "rpc.list is empty: {list}");
    Ok(names)
}

async fn usage_reports(client: &Client) -> anyhow::Result<()> {
    let usage = client.call("usage.list", json!({}), None).await?;
    ensure!(usage["reports"].is_array(), "usage.list: {usage}");
    Ok(())
}

async fn run(inproc: &Path, front: &Path) -> anyhow::Result<()> {
    // The in-process daemon: an unmarked home with the same config.
    let (_, _) = marked_home(front, "").await?;
    let port = super::free_port()?;
    let config = std::fs::read_to_string(front.join("config.toml"))?;
    let listen = config
        .lines()
        .find(|l| l.starts_with("listen = "))
        .context("listen line")?;
    std::fs::write(
        inproc.join("config.toml"),
        config.replace(listen, &format!("listen = \"127.0.0.1:{port}\"")),
    )?;
    let mut child = run_daemon(inproc, "inproc", &[])?;
    let client = unix_client(inproc, &mut child).await?;
    let mut expected = names(&client).await?;
    // Only a daemon with a holder can report on it and restart it.
    expected.extend(["daemon.holder.restart", "daemon.holder.status"].map(String::from));
    usage_reports(&client).await?;
    client.shutdown().await;
    stop(inproc, child).await?;

    let mut child = daemon(front, 1)?;
    let client = unix_client(front, &mut child).await?;
    let served = names(&client).await?;
    usage_reports(&client).await?;
    client.shutdown().await;
    stop(front, child).await?;

    let missing: Vec<_> = expected.difference(&served).collect();
    let extra: Vec<_> = served.difference(&expected).collect();
    ensure!(
        missing.is_empty() && extra.is_empty(),
        "the holder front differs from the in-process daemon: missing {missing:?}, extra {extra:?}"
    );
    Ok(())
}
