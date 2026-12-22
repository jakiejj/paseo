//! The storage cutover's copy: the agent runtime's tables from a drained,
//! closed host database into the agent session holder's store. Host-owned
//! and per-process tables stay behind ([`EXCLUDED_TABLES`]).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, ensure};
use paseo_core::db::Db;
use rusqlite::Connection;

/// Copied row for row; both stores carry the same schema.
pub const COPIED_TABLES: &[&str] = &[
    "agents",
    "timeline_items",
    "prompt_ops",
    "agent_subscriptions",
    "agent_subscription_outbox",
    "timeline_retirements",
    "external_sessions",
    "agent_seeds",
];

/// Not copied: live provider processes, caches, and host-owned profiles.
pub const EXCLUDED_TABLES: &[&str] = &[
    "agent_processes",
    "provider_profiles",
    "provider_cache",
    "npx_bins",
    "agent_commands",
];

/// This build's agent schema version; a source at another version is not copied.
pub fn schema_version() -> usize {
    super::MIGRATIONS.steps.len()
}

/// Attach `path` read-only as `legacy`.
pub(crate) fn attach_legacy(c: &Connection, path: &Path) -> anyhow::Result<()> {
    let uri_path = path
        .to_str()
        .context("database path must be UTF-8")?
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    c.execute(
        "ATTACH DATABASE ?1 AS legacy",
        [format!("file:{uri_path}?mode=ro")],
    )?;
    Ok(())
}

/// Copy [`COPIED_TABLES`] from the drained host database at `source` into
/// `target`, which this build migrated, in one transaction. Then verify
/// that each table matches row for row both ways, the retirement sequence
/// carried over, and the target passes `integrity_check`. Returns the row
/// count of each table.
pub fn copy_store(source: &Path, target: &Db) -> anyhow::Result<BTreeMap<String, i64>> {
    target.with(|c| {
        c.execute_batch("PRAGMA main.synchronous=FULL;")?;
        attach_legacy(c, source)?;
        let result = copy_and_verify(c);
        let detach = c.execute_batch("DETACH DATABASE legacy;");
        let counts = result?;
        detach?;
        Ok(counts)
    })
}

fn copy_and_verify(c: &mut Connection) -> anyhow::Result<BTreeMap<String, i64>> {
    let version: i64 = c.query_row(
        "SELECT version FROM legacy.schema_migrations WHERE owner='agents'",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        usize::try_from(version).ok() == Some(schema_version()),
        "the source has agent schema {version}, this build {}",
        schema_version()
    );
    let tx = c.transaction()?;
    for table in COPIED_TABLES {
        tx.execute_batch(&format!(
            "INSERT INTO main.{table} SELECT * FROM legacy.{table};"
        ))?;
    }
    // Preserve the runtime policy without transferring host credentials or other settings.
    tx.execute(
        "INSERT INTO main.kv SELECT * FROM legacy.kv WHERE k=?1",
        [crate::idle_cleanup::KEY],
    )?;
    // Agent deletion can leave the retirement sequence above all surviving IDs.
    tx.execute_batch(
        "DELETE FROM main.sqlite_sequence WHERE name='timeline_retirements';
         INSERT INTO main.sqlite_sequence SELECT * FROM legacy.sqlite_sequence
         WHERE name='timeline_retirements';",
    )?;
    tx.commit()?;
    let mut counts = BTreeMap::new();
    for table in COPIED_TABLES {
        for (left, right) in [("main", "legacy"), ("legacy", "main")] {
            let different: bool = c.query_row(
                &format!(
                    "SELECT EXISTS (SELECT * FROM {left}.{table} EXCEPT SELECT * FROM {right}.{table})"
                ),
                [],
                |r| r.get(0),
            )?;
            ensure!(!different, "{left}.{table} differs from {right}.{table}");
        }
        let rows: i64 = c.query_row(&format!("SELECT count(*) FROM main.{table}"), [], |r| {
            r.get(0)
        })?;
        counts.insert((*table).to_owned(), rows);
    }
    let sequence = |db: &str| -> rusqlite::Result<Option<i64>> {
        c.query_row(
            &format!("SELECT seq FROM {db}.sqlite_sequence WHERE name='timeline_retirements'"),
            [],
            |r| r.get(0),
        )
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
    };
    ensure!(
        sequence("main")? == sequence("legacy")?,
        "the retirement sequence did not carry over"
    );
    let integrity: String = c.query_row("PRAGMA main.integrity_check", [], |r| r.get(0))?;
    ensure!(
        integrity == "ok",
        "the copied store fails integrity_check: {integrity}"
    );
    Ok(counts)
}
