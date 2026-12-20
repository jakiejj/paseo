//! W2: every crate's real migration list. Each step's resulting schema is
//! pinned in `migrations.lock`, so editing a released step (instead of
//! appending one) fails here, and a database built at every past version
//! upgrades to the current schema. After appending a step, record it with
//! `PASEO_UPDATE_MIGRATIONS=1 cargo test -p paseo-daemon --test migrations`.
//! Entries already in the lock are never rewritten.

use std::collections::BTreeMap;
use std::path::PathBuf;

use paseo_core::db::{Db, FORMAT_VERSION, Migrations};
use rusqlite::Connection;

fn lock_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/migrations.lock")
}

/// `(owner, version) -> hash`.
fn read_lock() -> anyhow::Result<BTreeMap<(String, usize), String>> {
    let text = std::fs::read_to_string(lock_path()).unwrap_or_default();
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let [owner, version, hash] = parts[..] else {
            anyhow::bail!("bad lock line: {line}");
        };
        out.insert((owner.to_string(), version.parse()?), hash.to_string());
    }
    Ok(out)
}

/// Comment-free, whitespace-collapsed `sqlite_master`, minus FTS shadow tables
/// (SQLite's own, they follow its version, not ours).
fn schema(c: &Connection) -> anyhow::Result<String> {
    let mut s = c.prepare(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )?;
    let rows: Vec<(String, String, String, String)> = s
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let virtuals: Vec<String> = rows
        .iter()
        .filter(|r| r.3.to_uppercase().starts_with("CREATE VIRTUAL TABLE"))
        .map(|r| format!("{}_", r.1))
        .collect();
    let mut out = String::new();
    for (ty, name, tbl, sql) in rows {
        if ty == "table" && virtuals.iter().any(|v| name.starts_with(v.as_str())) {
            continue;
        }
        let sql: String = sql
            .lines()
            .map(|l| l.split("--").next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!("{ty} {name} {tbl} {sql}\n"));
    }
    Ok(out)
}

/// Schema after the first `n` steps of `m` on an empty database.
fn schema_at(m: &Migrations, n: usize) -> anyhow::Result<String> {
    let c = Connection::open_in_memory()?;
    for step in &m.steps[..n] {
        step(&c)?;
    }
    schema(&c)
}

#[test]
fn released_steps_are_unchanged() -> anyhow::Result<()> {
    let update = std::env::var_os("PASEO_UPDATE_MIGRATIONS").is_some();
    let lock = read_lock()?;
    let mut problems = Vec::new();
    let mut added = Vec::new();
    for m in paseo_daemon::migrations() {
        for n in 1..=m.steps.len() {
            let hash = paseo_core::auth::hash(&schema_at(m, n)?);
            match lock.get(&(m.owner.to_string(), n)) {
                Some(h) if *h == hash => {}
                Some(_) => problems.push(format!(
                    "{} step {n} changed after release: append a new step instead",
                    m.owner
                )),
                None if update => added.push(format!("{} {n} {hash}", m.owner)),
                None => problems.push(format!(
                    "{} step {n} is not in migrations.lock: run with PASEO_UPDATE_MIGRATIONS=1",
                    m.owner
                )),
            }
        }
        for (owner, n) in lock.keys() {
            if owner == m.owner && *n > m.steps.len() {
                problems.push(format!("{owner} step {n} was removed"));
            }
        }
    }
    if !added.is_empty() {
        let mut text = std::fs::read_to_string(lock_path()).unwrap_or_else(|_| {
            "# W2: owner, step, sha256 of the schema after that step. Append only.\n".into()
        });
        for line in added {
            text.push_str(&line);
            text.push('\n');
        }
        std::fs::write(lock_path(), text)?;
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

#[test]
fn every_past_version_upgrades_to_the_current_schema() -> anyhow::Result<()> {
    let all = paseo_daemon::migrations();
    let fresh = {
        let db = Db::open_in_memory()?;
        db.migrate(&all)?;
        db.with(|c| schema(c))?
    };
    let longest = all.iter().map(|m| m.steps.len()).max().unwrap_or(0);
    for past in 0..longest {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        {
            // Db::open applies today's database-owned steps immediately.
            // Construct the older file before opening it with the new build.
            let mut connection = Connection::open(&path)?;
            let tx = connection.transaction()?;
            tx.pragma_update(None, "user_version", FORMAT_VERSION)?;
            tx.execute_batch(
                "CREATE TABLE schema_migrations (owner TEXT PRIMARY KEY, version INTEGER NOT NULL)",
            )?;
            for m in &all {
                // Even a v3 database opened before daemon initialization has
                // its first database-owned step, which creates the kv table.
                let n = if m.owner == "db" { past.max(1) } else { past }.min(m.steps.len());
                for step in &m.steps[..n] {
                    step(&tx)?;
                }
                if n > 0 {
                    tx.execute(
                        "INSERT INTO schema_migrations VALUES (?1, ?2)",
                        (m.owner, i64::try_from(n)?),
                    )?;
                }
            }
            tx.execute("INSERT INTO kv VALUES ('kept', 'yes')", [])?;
            tx.commit()?;
        }
        let db = Db::open(&path)?;
        db.migrate(&all)?;
        assert_eq!(db.with(|c| schema(c))?, fresh, "upgrading from step {past}");
        assert_eq!(db.kv_get_now("kept")?.as_deref(), Some("yes"));
        for m in &all {
            let applied = db.applied()?.into_iter().find(|(o, _)| o == m.owner);
            assert_eq!(applied.map(|(_, v)| v), Some(m.steps.len()), "{}", m.owner);
        }
    }
    Ok(())
}
