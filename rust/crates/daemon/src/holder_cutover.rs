//! The storage cutover of a home to the agent session holder. An upgrade
//! runs it ([`run_for_upgrade`], from the standby between its drain and the
//! candidate's start) when `[holder] enabled` is set; `paseo daemon
//! holder-cutover` runs it offline.
//!
//! Order, each step before the next:
//! 1. Take the daemon's pid lock for the whole cutover, so no daemon runs or
//!    starts, and refuse while an upgrade attempt is unfinished or a holder
//!    owns or published anything for the home.
//! 2. Fence what the holder cannot carry yet ([`fence`]): the front keeps
//!    the cluster, schedules, heartbeats, threads and provider profiles, not
//!    live agents of a provider route not yet qualified ([`QUALIFIED`]).
//! 3. Keep the legacy data: the host database keeps its agent rows, and a
//!    private snapshot of it goes to `agent-runtime/legacy-<ms>.db`.
//! 4. Stage the store next to its final path, pinned to the host id, copy
//!    and verify the agent tables ([`paseo_agents::cutover::copy_store`]),
//!    fsync it, rename it into place and fsync the directory.
//! 5. Publish the ownership marker last, by rename, and fsync the home.
//!
//! Until step 5 nothing reads the staged store and the legacy daemon starts
//! as before; a rerun replaces what an interrupted run left. After it, the
//! legacy build refuses the home and a fixture daemon starts the holder.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context as _, bail, ensure};
use paseo_agents::cutover::copy_store;
use paseo_core::db::Db;
use rusqlite::OpenFlags;
use serde::Serialize;

use crate::holder_owner::{check_store, claimed, host_id, pin_host_id};

const STORE: &str = "agent-runtime/paseo.db";
const STAGING: &str = "agent-runtime/paseo.db.staging";

/// What `holder-cutover` prints after `holder-cutover `.
#[derive(Debug, Serialize)]
pub struct Report {
    pub store: String,
    pub legacy_snapshot: String,
    pub rows: BTreeMap<String, i64>,
}

/// Run the cutover. `fail_before_marker` stops after the store is in place
/// and before the marker, as an interruption would.
pub fn run(home: &Path, fail_before_marker: bool) -> anyhow::Result<Report> {
    run_with(home, None, fail_before_marker)
}

/// The cutover inside upgrade `attempt`, whose unfinished record it allows.
/// The standby runs it after its own run stopped, before the candidate starts.
pub fn run_for_upgrade(home: &Path, attempt: &str) -> anyhow::Result<Report> {
    run_with(home, Some(attempt), false)
}

/// What the cutover would refuse now, without changing anything: run by a
/// daemon before its upgrade drains. Live provider processes are left to
/// the cutover itself, after the drain stopped them.
pub fn check(home: &Path) -> anyhow::Result<()> {
    let home = home.canonicalize()?;
    ensure!(
        !crate::agent_store_marked(&home)?,
        "{} is already cut over",
        home.display()
    );
    let (legacy, _) = sources(&home)?;
    fence(&legacy, false)
}

/// The home is free for a holder, and its host database and host id.
fn sources(home: &Path) -> anyhow::Result<(std::path::PathBuf, String)> {
    ensure!(
        !claimed(home)? && !home.join(paseo_agents::holder::DIRECTORY).exists(),
        "an agent holder owns or published an endpoint for this home"
    );
    let legacy = home.join("paseo.db");
    let owner = std::fs::metadata(home)?.uid();
    let meta = std::fs::symlink_metadata(&legacy).context("the host database")?;
    ensure!(
        meta.is_file() && meta.uid() == owner && meta.nlink() == 1,
        "the host database must be a single regular file owned by the home's owner"
    );
    let host = host_id(home)?;
    Ok((legacy, host))
}

fn run_with(
    home: &Path,
    attempt: Option<&str>,
    fail_before_marker: bool,
) -> anyhow::Result<Report> {
    let home = home.canonicalize()?;
    let marker = home.join(crate::AGENT_STORE_OWNER_FILE);
    if crate::agent_store_marked(&home)? {
        let (_, store) = crate::holder_fixture::marked_store(&home, &marker)?;
        check_store(&store, None)?;
        bail!(
            "{} is already cut over to {}",
            home.display(),
            store.display()
        );
    }
    let _daemon = crate::pidfile::acquire(&home, "agent-store-cutover")
        .context("the cutover needs the daemon stopped")?;
    if let Some(last) = crate::upgrade::history(&home).pop()
        && !last.outcome.finished()
        && Some(last.attempt.as_str()) != attempt
    {
        bail!(
            "upgrade {} is {:?}; finish it before the cutover",
            last.attempt,
            last.outcome
        );
    }
    paseo_core::fsutil::private_dir(&home.join("agent-runtime"))?;
    let (legacy, host) = sources(&home)?;
    fence(&legacy, true)?;

    // The legacy rows stay in the host database; this copy is for recovery
    // even if the host database moves on.
    let snapshot = home.join(format!(
        "agent-runtime/legacy-{}.db",
        crate::upgrade::now_ms()
    ));
    {
        let c = paseo_core::db::connect(&legacy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        c.execute("VACUUM INTO ?1", [snapshot.to_string_lossy()])?;
    }
    paseo_core::fsutil::restrict(&snapshot, 0o600)?;
    std::fs::File::open(&snapshot)?.sync_all()?;

    // Never owned: no marker named it, so no holder opened it.
    let store = home.join(STORE);
    let staging = home.join(STAGING);
    for path in [&store, &staging] {
        remove_database(path)?;
    }
    let rows = {
        let db = Db::open(&staging)?;
        paseo_core::fsutil::restrict(&staging, 0o600)?;
        pin_host_id(&db, &host)?;
        db.migrate(&[&paseo_agents::MIGRATIONS])?;
        let rows = copy_store(&legacy, &db)?;
        db.with(|c| {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })?;
        rows
    };
    // The last connection closed: everything is in the main file.
    for suffix in ["-wal", "-shm"] {
        let side = crate::upgrade::sibling(&staging, suffix);
        ensure!(
            std::fs::metadata(&side).map_or(true, |m| m.len() == 0),
            "{} kept data after the staged store closed",
            side.display()
        );
        let _ = std::fs::remove_file(side);
    }
    std::fs::File::open(&staging)?.sync_all()?;
    std::fs::rename(&staging, &store)?;
    sync_dir(&home.join("agent-runtime"))?;
    check_store(&store, Some(&host))?;
    verify_rows(&legacy, &store, &rows)?;

    if fail_before_marker {
        bail!("stopped before publishing the marker (fault injection)");
    }
    let publishing = crate::upgrade::sibling(&marker, ".publishing");
    let _ = std::fs::remove_file(&publishing);
    std::os::unix::fs::symlink(&store, &publishing)?;
    std::fs::rename(&publishing, &marker)?;
    sync_dir(&home)?;
    crate::holder_fixture::marked_store(&home, &marker)?;
    tracing::info!(store = %store.display(), "agent store cut over to the holder");
    Ok(Report {
        store: store.display().to_string(),
        legacy_snapshot: snapshot.display().to_string(),
        rows,
    })
}

/// The providers whose route passed holder qualification
/// (docs/agent-session-holder.md), with their names for the refusal. The
/// holder runs every provider through the same agent interface; this only
/// fences the cutover of a home with live agents of a route not yet
/// qualified. Upgrade test `holder_qualifies_<provider>` qualifies a route.
const QUALIFIED: &[(&str, &str)] = &[
    ("codex", "native Codex"),
    ("claude", "Claude Code"),
    ("antigravity", "Antigravity"),
];

/// "A, B or C" of [`QUALIFIED`].
fn qualified_names() -> String {
    let names: Vec<&str> = QUALIFIED.iter().map(|(_, name)| *name).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.join(""),
    }
}

/// Refuse homes whose agents depend on what the holder does not carry yet,
/// and, with `live`, homes where a legacy provider process still runs.
fn fence(legacy: &Path, live: bool) -> anyhow::Result<()> {
    let c = paseo_core::db::connect(legacy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let rows = |table: &str, filter: &str| -> anyhow::Result<i64> {
        let exists: bool = c.query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(0);
        }
        Ok(
            c.query_row(&format!("SELECT count(*) FROM {table} {filter}"), [], |r| {
                r.get(0)
            })?,
        )
    };
    let ids: Vec<String> = QUALIFIED.iter().map(|(id, _)| format!("'{id}'")).collect();
    let others = rows(
        "agents",
        &format!(
            "WHERE archived=0 AND json_extract(json, '$.provider') NOT IN ({})",
            ids.join(", ")
        ),
    )?;
    ensure!(
        others == 0,
        "{others} live agent(s) use a provider other than {}",
        qualified_names()
    );
    // Provider profiles stay in the host database: the front serves them,
    // and the holder reads them there when it creates an agent.
    // The front keeps the cluster record, links and routing when this build
    // has them; agent calls routed here reach the holder or a fence.
    if !cfg!(feature = "cluster") {
        let n = rows("cluster_entries", "")?;
        ensure!(
            n == 0,
            "{n} cluster_entries row(s) need a build with cluster"
        );
    }
    // Schedules, heartbeats and threads stay host-owned in the host
    // database. Their agent calls (agent.get, agent.queue_prompt, and for a
    // workspace schedule agent.create, agent.wait and agent.archive) go
    // through the front to the holder, for the caller they had.
    if !cfg!(feature = "extras") {
        let n = rows("schedules", "")?;
        ensure!(n == 0, "{n} schedules row(s) need a build with extras");
    }
    if !cfg!(feature = "threads") {
        let n = rows("threads", "")?;
        ensure!(n == 0, "{n} threads row(s) need a build with threads");
    }
    // A provider the legacy daemon left running would be a second owner.
    if !live {
        return Ok(());
    }
    let mut live = Vec::new();
    if rows("agent_processes", "")? > 0 {
        let mut q = c.prepare("SELECT pid FROM agent_processes")?;
        for pid in q.query_map([], |r| r.get::<_, i64>(0))? {
            let pid = pid?;
            if Path::new(&format!("/proc/{pid}")).exists() {
                live.push(pid);
            }
        }
    }
    ensure!(
        live.is_empty(),
        "provider processes {live:?} from the legacy daemon still run"
    );
    Ok(())
}

/// The final store, reopened, has the copied row counts and the source still has them.
fn verify_rows(legacy: &Path, store: &Path, rows: &BTreeMap<String, i64>) -> anyhow::Result<()> {
    for path in [legacy, store] {
        let c = paseo_core::db::connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        for (table, expected) in rows {
            let n: i64 = c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            ensure!(
                n == *expected,
                "{}: {table} has {n} rows, the copy {expected}",
                path.display()
            );
        }
    }
    Ok(())
}

fn remove_database(path: &Path) -> anyhow::Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let file = crate::upgrade::sibling(path, suffix);
        match std::fs::remove_file(&file) {
            Ok(()) => tracing::info!(file = %file.display(), "removed an unpublished store"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}
