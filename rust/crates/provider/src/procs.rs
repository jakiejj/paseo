//! Crash-safe registry of adapter processes (spec 5.4, for ACP adapters).
//!
//! Each adapter runs as the leader of its own process group. Its pid, group
//! and identity (start time and command line) are recorded in SQLite while it
//! runs. A daemon that crashed leaves the rows behind; the next start kills
//! those groups, but only after checking the pid still belongs to the process
//! we started (same start time and command line), so a reused pid is never
//! signalled.

use std::time::Duration;

use paseo_core::Ctx;
use paseo_core::ids::now_ms;
use rusqlite::{Connection, params};

/// How long a leftover group gets to exit after SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(5);

pub fn init_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_processes (
            pid INTEGER PRIMARY KEY,
            pgid INTEGER NOT NULL,
            agent_id TEXT NOT NULL,
            -- Identity: start time (clock ticks since boot on Linux, `ps -o lstart` elsewhere).
            started TEXT NOT NULL,
            cmdline TEXT NOT NULL,
            created_at INTEGER NOT NULL)",
    )?;
    Ok(())
}

/// Record each process an in-process adapter starts for `agent_id` later on, and
/// forget the one it replaces, until the adapter's connection is dropped.
pub async fn follow(
    ctx: Ctx,
    mut pids: tokio::sync::watch::Receiver<Option<u32>>,
    agent_id: String,
) {
    let mut recorded = None;
    loop {
        let pid = *pids.borrow_and_update();
        if pid != recorded {
            if let Some(old) = recorded {
                forget(&ctx, old).await;
            }
            if let Some(pid) = pid {
                record(&ctx, pid, &agent_id).await;
            }
            recorded = pid;
        }
        if pids.changed().await.is_err() {
            break;
        }
    }
    if let Some(old) = recorded {
        forget(&ctx, old).await;
    }
}

/// What a short command prints, or `None` when it fails.
///
/// It prints to a file. macOS cannot create a pipe that is close-on-exec from the start, so a
/// process started on another thread at that moment keeps a copy of the pipe. `Command::output`
/// would then wait for that process, often an agent that runs for hours, and block this thread.
pub fn stdout_of(command: &mut std::process::Command) -> Option<String> {
    use std::io::{Read, Seek};
    let mut out = tempfile::tempfile().ok()?;
    let status = command
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone().ok()?)
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    let mut bytes = Vec::new();
    out.rewind().ok()?;
    out.read_to_end(&mut bytes).ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&bytes).trim().to_owned())
}

/// `(start time, command line)` of a live process, `None` when it is gone
/// (or a zombie).
pub fn identity(pid: u32) -> Option<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may hold spaces and parens; fields follow the last ')'.
        let rest = &stat[stat.rfind(')')? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // fields[0] is field 3 (state); starttime is field 22.
        if fields.first() == Some(&"Z") {
            return None;
        }
        let started = fields.get(19)?.to_string();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| {
                b.split(|&c| c == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        Some((started, cmdline))
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let ps = |field: &str| -> Option<String> {
            let mut ps = std::process::Command::new("ps");
            stdout_of(ps.args(["-p", &pid.to_string(), "-o", field])).filter(|s| !s.is_empty())
        };
        let state = ps("state=")?;
        if state.starts_with('Z') {
            return None;
        }
        Some((ps("lstart=")?, ps("command=").unwrap_or_default()))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Record a freshly spawned adapter (leader of group `pid`).
pub async fn record(ctx: &Ctx, pid: u32, agent_id: &str) {
    let Some((started, cmdline)) = identity(pid) else {
        return;
    };
    let agent_id = agent_id.to_string();
    let res = ctx
        .db
        .call(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO agent_processes (pid, pgid, agent_id, started, cmdline, created_at)
                 VALUES (?1, ?1, ?2, ?3, ?4, ?5)",
                params![pid, agent_id, started, cmdline, now_ms()],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "paseo_agents::procs", "recording adapter process {pid}: {e}");
    }
}

/// Re-read the command line of a recorded adapter. A leader can still change
/// it after `spawn` returns (`#!/usr/bin/env node` execs node, npm sets its
/// process title), so callers refresh it once the adapter answered.
pub async fn refresh(ctx: &Ctx, pid: u32) {
    let Some((started, cmdline)) = identity(pid) else {
        return;
    };
    let res = ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE agent_processes SET cmdline=?3 WHERE pid=?1 AND started=?2",
                params![pid, started, cmdline],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(target: "paseo_agents::procs", "refreshing adapter process {pid}: {e}");
    }
}

/// The adapter exited (or was killed).
pub async fn forget(ctx: &Ctx, pid: u32) {
    let res = ctx
        .db
        .call(move |c| {
            c.execute("DELETE FROM agent_processes WHERE pid=?1", [pid])?;
            Ok(())
        })
        .await;
    if let Err(e) = res {
        tracing::debug!(target: "paseo_agents::procs", "forgetting adapter process {pid}: {e}");
    }
}

struct Row {
    pid: u32,
    pgid: u32,
    started: String,
    cmdline: String,
}

impl Row {
    /// The group is still the one we started: its leader has the recorded
    /// identity, or the leader is gone and the group lives on.
    fn ours(&self, live: &Option<(String, String)>) -> bool {
        match live {
            Some((started, cmdline)) => *started == self.started && *cmdline == self.cmdline,
            None => group_alive(self.pgid),
        }
    }
}

fn recorded(c: &Connection) -> rusqlite::Result<Vec<Row>> {
    let mut s = c.prepare("SELECT pid, pgid, started, cmdline FROM agent_processes")?;
    let rows = s.query_map([], |r| {
        Ok(Row {
            pid: r.get(0)?,
            pgid: r.get(1)?,
            started: r.get(2)?,
            cmdline: r.get(3)?,
        })
    })?;
    rows.collect()
}

/// The adapter process groups recorded in the database at `path` that
/// [`reap`] would stop now, read without changing it.
pub fn live_recorded(path: &std::path::Path) -> anyhow::Result<Vec<u32>> {
    let c = paseo_core::db::connect(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let table: bool = c.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='agent_processes'",
        [],
        |r| r.get(0),
    )?;
    if !table {
        return Ok(Vec::new());
    }
    Ok(recorded(&c)?
        .into_iter()
        .filter(|r| r.ours(&identity(r.pid)))
        .map(|r| r.pgid)
        .collect())
}

/// Kill adapter groups a previous daemon left running. Every row is removed;
/// a group is signalled only when its leader is still the process we started
/// (same start time and command line), or when the leader is gone but the group lives on (a
/// pid that leads a live group is never handed out again). Returns how many
/// groups were signalled.
pub async fn reap(ctx: &Ctx) -> anyhow::Result<usize> {
    reap_with(ctx, TERM_GRACE).await
}

/// [`reap`], giving the groups `grace` between SIGTERM and SIGKILL.
async fn reap_with(ctx: &Ctx, grace: Duration) -> anyhow::Result<usize> {
    let rows: Vec<Row> = ctx
        .db
        .call(|c| {
            let rows = recorded(c)?;
            c.execute("DELETE FROM agent_processes", [])?;
            Ok(rows)
        })
        .await?;
    let mut doomed = vec![];
    for r in rows {
        let live = identity(r.pid);
        if r.ours(&live) {
            doomed.push(r.pgid);
        } else if live.is_some() {
            tracing::info!(target: "paseo_agents::procs",
                "adapter pid {} was reused by another process; left alone",
                r.pid
            );
        }
    }
    if doomed.is_empty() {
        return Ok(0);
    }
    tracing::info!(target: "paseo_agents::procs",
        "stopping {} adapter process group(s) left by a previous daemon",
        doomed.len()
    );
    for &g in &doomed {
        signal_group(g, "TERM");
    }
    let deadline = tokio::time::Instant::now() + grace;
    while doomed.iter().any(|&g| group_alive(g)) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for &g in &doomed {
        if group_alive(g) {
            signal_group(g, "KILL");
        }
    }
    Ok(doomed.len())
}

/// Stop a process group we started: SIGTERM, then SIGKILL whatever is left
/// after `grace`.
pub async fn stop_group(pgid: u32, grace: Duration) {
    if !signal_group(pgid, "TERM") {
        return;
    }
    let deadline = tokio::time::Instant::now() + grace;
    while group_alive(pgid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if group_alive(pgid) {
        signal_group(pgid, "KILL");
    }
}

#[cfg(unix)]
pub fn signal_group(pgid: u32, sig: &str) -> bool {
    if pgid <= 1 {
        return false;
    }
    std::process::Command::new("kill")
        .args([&format!("-{sig}"), "--", &format!("-{pgid}")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(unix))]
pub fn signal_group(_pgid: u32, _sig: &str) -> bool {
    false
}

/// Some process in the group still exists (zombies count; a reaped group does not).
pub fn group_alive(pgid: u32) -> bool {
    signal_group(pgid, "0")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn sleeper() -> anyhow::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        Ok(std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()?)
    }

    fn running(child: &mut std::process::Child) -> bool {
        matches!(child.try_wait(), Ok(None))
    }

    async fn ctx() -> anyhow::Result<(tempfile::TempDir, Ctx)> {
        let dir = tempfile::tempdir()?;
        let config = paseo_core::config::Config::load(dir.path())?;
        let ctx = Ctx::with_db(config, paseo_core::db::Db::open_in_memory()?)?;
        ctx.db.with(|c| init_schema(c))?;
        Ok((dir, ctx))
    }

    async fn count(ctx: &Ctx) -> anyhow::Result<i64> {
        ctx.db
            .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM agent_processes", [], |r| r.get(0))?))
            .await
    }

    #[tokio::test]
    async fn reap_kills_recorded_groups_but_not_reused_pids() -> anyhow::Result<()> {
        let (_dir, ctx) = ctx().await?;
        let mut ours = sleeper()?;
        let mut stranger = sleeper()?;
        let mut renamed = sleeper()?;
        record(&ctx, ours.id(), "agt_1").await;
        record(&ctx, stranger.id(), "agt_2").await;
        record(&ctx, renamed.id(), "agt_3").await;
        // Same start time, other command line: not the process we started.
        let pid = renamed.id();
        ctx.db
            .call(move |c| {
                c.execute(
                    "UPDATE agent_processes SET cmdline='other' WHERE pid=?1",
                    [pid],
                )?;
                Ok(())
            })
            .await?;
        // The stranger's pid "was reused": the recorded start time is not its own.
        let pid = stranger.id();
        ctx.db
            .call(move |c| {
                c.execute("UPDATE agent_processes SET started='1' WHERE pid=?1", [pid])?;
                Ok(())
            })
            .await?;
        assert_eq!(count(&ctx).await?, 3);

        assert_eq!(reap(&ctx).await?, 1);
        // `kill` returns once the signal is sent; give the process a moment.
        for _ in 0..100 {
            if !running(&mut ours) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!running(&mut ours), "recorded adapter survived");
        assert!(running(&mut stranger), "a reused pid was killed");
        assert!(
            running(&mut renamed),
            "a pid with another command line was killed"
        );
        assert_eq!(count(&ctx).await?, 0);
        for mut p in [stranger, renamed] {
            let _ = p.kill();
            let _ = p.wait();
        }
        Ok(())
    }

    /// `sh -c script` leading its own group, its stdout piped, once it
    /// printed its first line.
    fn group_leader(script: &str) -> anyhow::Result<(std::process::Child, String)> {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()?;
        let mut line = String::new();
        if let Some(out) = child.stdout.take() {
            std::io::BufReader::new(out).read_line(&mut line)?;
        }
        Ok((child, line.trim().to_string()))
    }

    async fn until_group_gone(pgid: u32) -> bool {
        for _ in 0..200 {
            if !group_alive(pgid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn reap_kills_a_group_that_ignores_term_after_the_grace() -> anyhow::Result<()> {
        let (_dir, ctx) = ctx().await?;
        // Both the leader and its job ignore SIGTERM (an ignored signal stays
        // ignored across fork and exec).
        let (mut leader, ready) = group_leader("trap '' TERM; sleep 30 & echo ready; wait")?;
        assert_eq!(ready, "ready");
        let pgid = leader.id();
        record(&ctx, pgid, "agt_1").await;
        let grace = Duration::from_millis(300);
        let started = std::time::Instant::now();
        assert_eq!(reap_with(&ctx, grace).await?, 1);
        assert!(
            started.elapsed() >= grace,
            "SIGKILL before the grace ran out"
        );
        let status = leader.wait()?;
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9), "{status:?}");
        assert!(until_group_gone(pgid).await, "the job outlived SIGKILL");
        Ok(())
    }

    #[tokio::test]
    async fn reap_kills_a_group_whose_leader_is_gone() -> anyhow::Result<()> {
        let (_dir, ctx) = ctx().await?;
        // The leader exits at once; its background job keeps the group alive.
        let (mut leader, job) = group_leader("sleep 30 & echo $!")?;
        let pgid = leader.id();
        leader.wait()?;
        assert!(identity(pgid).is_none());
        assert!(group_alive(pgid), "job {job} gone already");
        let row_pgid = pgid;
        ctx.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO agent_processes (pid, pgid, agent_id, started, cmdline, created_at)
                     VALUES (?1, ?1, 'agt_1', '1', 'sh', 0)",
                    [row_pgid],
                )?;
                Ok(())
            })
            .await?;
        assert_eq!(reap_with(&ctx, Duration::from_secs(2)).await?, 1);
        assert!(until_group_gone(pgid).await, "job {job} survived");
        assert_eq!(count(&ctx).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn refresh_rereads_the_command_line() -> anyhow::Result<()> {
        let (_dir, ctx) = ctx().await?;
        let mut p = sleeper()?;
        record(&ctx, p.id(), "agt_1").await;
        let pid = p.id();
        ctx.db
            .call(move |c| {
                c.execute(
                    "UPDATE agent_processes SET cmdline='env sleep 30' WHERE pid=?1",
                    [pid],
                )?;
                Ok(())
            })
            .await?;
        refresh(&ctx, pid).await;
        let cmdline: String = ctx
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT cmdline FROM agent_processes WHERE pid=?1",
                    [pid],
                    |r| r.get(0),
                )?)
            })
            .await?;
        assert_eq!(cmdline, "sleep 30");
        // Refreshed, it is reaped as ours.
        assert_eq!(reap(&ctx).await?, 1);
        for _ in 0..100 {
            if !running(&mut p) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!running(&mut p));
        Ok(())
    }

    #[tokio::test]
    async fn forget_removes_the_row() -> anyhow::Result<()> {
        let (_dir, ctx) = ctx().await?;
        let mut p = sleeper()?;
        record(&ctx, p.id(), "agt_1").await;
        assert_eq!(count(&ctx).await?, 1);
        forget(&ctx, p.id()).await;
        assert_eq!(count(&ctx).await?, 0);
        assert_eq!(reap(&ctx).await?, 0);
        assert!(running(&mut p));
        let _ = p.kill();
        let _ = p.wait();
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod lookup_tests {
    use super::*;

    /// Agents start on other threads while a process is looked up. Reading `ps` through a pipe
    /// hung here on macOS until one of them exited.
    #[test]
    fn a_lookup_does_not_wait_for_a_process_started_beside_it() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let starters: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut started = vec![];
                    while !stop.load(Ordering::Relaxed) && started.len() < 100 {
                        started.extend(std::process::Command::new("sleep").arg("30").spawn());
                    }
                    started
                })
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..4 {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let me = std::process::id();
                let _ = tx.send((0..25).all(|_| identity(me).is_some()));
            });
        }
        let found: Vec<_> = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(20)))
            .collect();
        stop.store(true, Ordering::Relaxed);
        for starter in starters {
            for mut child in starter.join().expect("the starter thread ends") {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        assert_eq!(found, vec![Ok(true); 4]);
        Ok(())
    }
}
