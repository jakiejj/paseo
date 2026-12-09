//! The plugin settings are the daemon's, and the agent runtime follows them
//! wherever it runs: `plugin.disable`/`plugin.enable` of a built-in provider
//! plugin on the daemon change the providers the runtime offers at once, in
//! process and in the agent session holder alike, and a runtime that starts
//! later (a restarted daemon, a new holder) starts with the saved setting.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, ensure};
use paseo_core::client::Client;
use serde_json::{Value, json};

use super::holder_boot::unix_client;
use super::holder_cutover::daemon as run_daemon;
use super::holder_start::{alive, daemon, holder_pid, marked_home, signal, stop, until};

/// A built-in plugin that contributes a provider of the same id.
const PLUGIN: &str = "antigravity";

pub async fn follows_plugin_settings() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pp").tempdir_in("/tmp")?;
    let root = temp.path().canonicalize()?;
    let (inproc, front) = (root.join("inproc"), root.join("front"));
    std::fs::create_dir(&inproc)?;
    std::fs::create_dir(&front)?;
    let result = run(&inproc, &front).await;
    if result.is_err() {
        for log in ["front/agent-runtime/holder.log", "front/daemon.log"] {
            let text = std::fs::read_to_string(root.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(40).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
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

/// Whether the runtime offers the plugin's provider.
async fn offered(client: &Client) -> anyhow::Result<bool> {
    let list = client
        .call("provider.list", json!({"probe": false}), None)
        .await?;
    let ids = list
        .as_array()
        .context("provider.list is a list")?
        .iter()
        .filter_map(|p| p["id"].as_str().map(String::from))
        .collect::<BTreeSet<_>>();
    ensure!(ids.contains("codex"), "provider.list: {list}");
    Ok(ids.contains(PLUGIN))
}

async fn switch(client: &Client, on: bool) -> anyhow::Result<()> {
    let method = if on {
        "plugin.enable"
    } else {
        "plugin.disable"
    };
    client.call(method, json!({"id": PLUGIN}), None).await?;
    let list = client.call("plugin.list", Value::Null, None).await?;
    let entry = list["plugins"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["id"] == PLUGIN)
        .with_context(|| format!("{PLUGIN} in plugin.list: {list}"))?;
    ensure!(
        entry["enabled"] == on,
        "plugin.list after {method}: {entry}"
    );
    Ok(())
}

/// Off, on and off again, each seen by the runtime at once.
async fn follows(client: &Client, who: &str) -> anyhow::Result<()> {
    ensure!(offered(client).await?, "{who}: on by default");
    for on in [false, true, false] {
        switch(client, on).await?;
        ensure!(
            offered(client).await? == on,
            "{who}: the runtime offers {PLUGIN} = {} after turning it {}",
            !on,
            if on { "on" } else { "off" }
        );
    }
    // The plugin's own state and `plugin.reload` agree with the settings.
    client.call("plugin.reload", json!({}), None).await?;
    ensure!(!offered(client).await?, "{who}: off after plugin.reload");
    Ok(())
}

/// A runtime started after the change has it off; turning it on reaches it.
async fn starts_with_saved(client: &Client, who: &str) -> anyhow::Result<()> {
    ensure!(!offered(client).await?, "{who}: the saved setting");
    switch(client, true).await?;
    ensure!(offered(client).await?, "{who}: on again");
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
    for run in ["inproc-1", "inproc-2"] {
        let mut child = run_daemon(inproc, run, &[])?;
        let client = unix_client(inproc, &mut child).await?;
        if run == "inproc-1" {
            follows(&client, "in process").await?;
        } else {
            starts_with_saved(&client, "a restarted in-process daemon").await?;
        }
        client.shutdown().await;
        stop(inproc, child).await?;
    }

    // The holder front: the holder runs the agents.
    let mut child = daemon(front, 1)?;
    let client = unix_client(front, &mut child).await?;
    let first = holder_pid(front)?;
    follows(&client, "the holder").await?;
    client.shutdown().await;
    stop(front, child).await?;

    // A new holder reads the settings the daemon saved.
    signal(first, "-KILL")?;
    until("the first holder to exit", || !alive(first)).await?;
    let mut child = daemon(front, 2)?;
    let client = unix_client(front, &mut child).await?;
    let second = holder_pid(front)?;
    ensure!(second != first, "a new holder");
    starts_with_saved(&client, "a new holder").await?;
    client.shutdown().await;
    stop(front, child).await?;
    Ok(())
}
