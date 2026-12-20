//! Step 0 of an upgrade: run the candidate `--sandbox` on a throwaway home,
//! twice, and check what the app opens with works.
//!
//! - `fresh`: an empty home (a new install).
//! - `copy`: a snapshot of this database, so the candidate runs its
//!   migrations on real rows (a column added to a baseline instead of a new
//!   step once broke every workspace read). Agents, terminals, schedules,
//!   heartbeats and cluster rows are deleted from the copy, and `--sandbox`
//!   turns off agent resume, adapter reaping, schedules, cluster dialing, ET,
//!   forge polling, catalog probes and agent hooks: macOS has no PID or
//!   network namespace to contain a daemon that acts on live rows.
//!
//! Each pass fails on a startup exit, a failed call, a missing terminal
//! output, a different workspace count (copy), or an ERROR, panic or
//! internal error in the candidate's log.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use paseo_core::Ctx;
use paseo_core::client::Client;
use serde_json::{Value, json};

/// How long the sandbox candidate may take to start and to answer a call:
/// while it runs and makes progress (a loaded host stalls a healthy start or
/// list for minutes), at most ten minutes, and three without any progress.
/// The upgrade bounds the whole preflight on top.
const PATIENCE: paseo_agents::holder::Patience = paseo_agents::holder::Patience::PROCESS;
/// How long a terminal in the sandbox may take to print.
const TERMINAL_OUTPUT: Duration = Duration::from_secs(120);

/// Tables a copy must not act on.
const WIPED: &[&str] = &[
    "agents",
    "agent_processes",
    "agent_commands",
    "prompt_ops",
    "terminals",
    "schedules",
    "schedule_runs",
    "heartbeats",
    "cluster_entries",
    "cluster_invites",
];

/// Lists the app opens with; a method this build lacks is skipped.
const LISTS: &[&str] = &[
    "agent.list",
    "workspace.list",
    "project.list",
    "terminal.list",
    "attention.list",
    "schedule.list",
    "thread.list",
];

pub async fn run(ctx: &Ctx, candidate: &Path) -> anyhow::Result<()> {
    pass(ctx, candidate, false).await.context("fresh home")?;
    pass(ctx, candidate, true).await.context("database copy")?;
    Ok(())
}

async fn pass(ctx: &Ctx, candidate: &Path, copy: bool) -> anyhow::Result<()> {
    let home = super::dir(&ctx.config.home).join(if copy { "pf-copy" } else { "pf-fresh" });
    let _ = std::fs::remove_dir_all(&home);
    paseo_core::fsutil::private_dir(&home)?;
    // The live config, so a key this build rejects fails here.
    let config = ctx.config.home.join("config.toml");
    if config.exists() {
        std::fs::copy(&config, home.join("config.toml"))?;
    }
    let expect_workspaces = if copy {
        Some(copy_db(ctx, &home).await?)
    } else {
        None
    };
    let mut child = tokio::process::Command::new(candidate)
        .args(["daemon", "run", "--sandbox", "--listen", "127.0.0.1:0"])
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| !k.starts_with("PASEO")))
        .env("PASEO_RS_HOME", &home)
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(home.join("run.log"))?)
        .stderr(std::fs::File::create(home.join("run.err"))?)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", candidate.display()))?;
    let res = check(&home, &mut child, expect_workspaces).await;
    stop(candidate, &home, &mut child).await;
    let res = res.and_then(|()| clean_log(&home));
    if res.is_ok() {
        let _ = std::fs::remove_dir_all(&home);
    }
    res
}

/// Snapshot the live database into `home`, wipe the rows a sandbox must not
/// act on, and return the active workspace count.
async fn copy_db(ctx: &Ctx, home: &Path) -> anyhow::Result<usize> {
    let dest = home.join("paseo.db");
    let d = dest.to_string_lossy().into_owned();
    ctx.db
        .call(move |c| {
            c.execute("VACUUM INTO ?1", [&d])?;
            Ok(())
        })
        .await?;
    paseo_core::fsutil::restrict(&dest, 0o600)?;
    tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
        let c = paseo_core::db::connect(&dest, rusqlite::OpenFlags::default())?;
        for t in WIPED {
            let exists: bool = c.query_row(
                "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                [t],
                |r| r.get(0),
            )?;
            if exists {
                c.execute(&format!("DELETE FROM {t}"), [])?;
            }
        }
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM workspaces WHERE archived=0",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(usize::try_from(n).unwrap_or(0))
    })
    .await?
}

async fn check(
    home: &Path,
    child: &mut tokio::process::Child,
    expect_workspaces: Option<usize>,
) -> anyhow::Result<()> {
    let sock = home.join(paseo_core::server::SOCKET_FILE);
    let pid = child.id();
    let mut starting = paseo_agents::holder::Progress::new(
        format!("the candidate, with no answer on {}", sock.display()),
        pid,
        Some(home.join(crate::logfile::LOG_FILE)),
        PATIENCE,
    );
    let client = loop {
        if let Some(status) = child.try_wait()? {
            bail!("the candidate exited at startup ({status}): {}", tail(home));
        }
        if let Ok(c) = Client::connect_unix(&sock).await {
            break c;
        }
        starting.check()?;
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let call = |m: &'static str, p: Value| {
        let client = &client;
        async move {
            paseo_agents::holder::patiently(
                &format!("the candidate answering {m}"),
                pid,
                PATIENCE,
                client.call(m, p, None),
            )
            .await?
            .map_err(|e| anyhow::anyhow!("{m}: {e}"))
        }
    };
    call("daemon.status", json!({})).await?;
    let methods = call("rpc.list", Value::Null).await?;
    let has = |m: &str| methods.to_string().contains(&format!("\"{m}\""));
    let mut workspaces = None;
    for m in LISTS {
        if !has(m) {
            continue;
        }
        // The database count includes background workspaces. Ask for them
        // explicitly so the check holds whatever the list's default is; a
        // build that ignores the field already returns them.
        let params = if *m == "workspace.list" {
            json!({ "include_background": true })
        } else {
            json!({})
        };
        let v = call(m, params).await?;
        if *m == "workspace.list" {
            workspaces = Some(active(&v));
        }
    }
    if let Some(expect) = expect_workspaces
        && workspaces != Some(expect)
    {
        bail!("workspace.list has {workspaces:?} active workspaces, the database {expect}");
    }
    let work = home.join("work");
    std::fs::create_dir_all(&work)?;
    let opened = call("project.open", json!({ "path": work })).await?;
    let ws = opened["workspace"]["id"]
        .as_str()
        .context("project.open returned no workspace")?
        .to_string();
    let t = call(
        "terminal.create",
        json!({
            "workspace_id": ws,
            "command": "sh",
            "args": ["-c", "echo preflight-$((6*7)); sleep 30"],
        }),
    )
    .await?;
    let id = t["id"]
        .as_str()
        .or_else(|| t["terminal"]["id"].as_str())
        .context("terminal.create returned no id")?
        .to_string();
    let deadline = tokio::time::Instant::now() + TERMINAL_OUTPUT;
    loop {
        let cap = call("terminal.capture", json!({ "id": id })).await?;
        if cap.to_string().contains("preflight-42") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("terminal output never arrived: {cap}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    client.shutdown().await;
    Ok(())
}

/// Unarchived entries of a list result (a bare array or `{<key>: [...]}`).
fn active(v: &Value) -> usize {
    let list = match v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o
            .values()
            .find_map(|x| x.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    list.iter().filter(|w| w["archived"] != json!(true)).count()
}

/// Stop the sandbox daemon the way an operator would, ending its terminals.
async fn stop(candidate: &Path, home: &Path, child: &mut tokio::process::Child) {
    let stopped = tokio::process::Command::new(candidate)
        .args(["daemon", "stop", "--kill-terminals", "--timeout", "20"])
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| !k.starts_with("PASEO")))
        .env("PASEO_RS_HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = tokio::time::timeout(Duration::from_secs(30), stopped).await;
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

fn logs(home: &Path) -> Vec<PathBuf> {
    ["daemon.log", "run.log", "run.err"]
        .iter()
        .map(|f| home.join(f))
        .collect()
}

/// Errors in the candidate's logs fail the pass.
fn clean_log(home: &Path) -> anyhow::Result<()> {
    let bad: Vec<String> = logs(home)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|s| s.lines().map(String::from).collect::<Vec<_>>())
        .filter(|l| is_error_line(l))
        .take(5)
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        bail!("errors in the candidate's log: {}", bad.join(" | "))
    }
}

pub fn is_error_line(l: &str) -> bool {
    l.contains(" ERROR ") || l.contains("panicked") || l.contains("internal error")
}

fn tail(home: &Path) -> String {
    logs(home)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|s| s.lines().map(String::from).collect::<Vec<_>>())
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_lines() {
        assert!(is_error_line(
            "2026-12-05T01:00:00Z ERROR paseo_agents: could not save"
        ));
        assert!(is_error_line("thread 'main' panicked at src/x.rs"));
        assert!(!is_error_line("2026-12-05T01:00:00Z  WARN paseo: slow"));
        assert_eq!(
            active(&json!([{"archived": false}, {"archived": true}, {}])),
            2
        );
        assert_eq!(active(&json!({"workspaces": [{}]})), 1);
    }
}
