//! W2: migrations keep data across upgrades. The mechanism, with lists made
//! up here; `crates/daemon/tests/migrations.rs` checks every crate's real list.

use paseo_core::db::{Db, FORMAT_VERSION, Migrations, Step};
use rusqlite::Connection;

const V1: &[Step] = &[|c| {
    c.execute_batch("CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL);")?;
    Ok(())
}];

const V2: &[Step] = &[
    V1[0],
    |c| {
        c.execute_batch(
            "ALTER TABLE notes ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
             UPDATE notes SET pinned = 1 WHERE text LIKE '!%';",
        )?;
        Ok(())
    },
    |c| {
        c.execute_batch("CREATE INDEX notes_pinned ON notes(pinned);")?;
        Ok(())
    },
];

static NOTES_V1: Migrations = Migrations {
    owner: "notes",
    steps: V1,
};
static NOTES_V2: Migrations = Migrations {
    owner: "notes",
    steps: V2,
};

fn version(db: &Db, owner: &str) -> anyhow::Result<Option<usize>> {
    Ok(db
        .applied()?
        .into_iter()
        .find(|(o, _)| o == owner)
        .map(|(_, v)| v))
}

#[test]
fn baseline_creates_tables_and_records_the_step() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paseo.db");
    let db = Db::open(&path)?;
    db.migrate(&[&NOTES_V1])?;
    assert_eq!(version(&db, "notes")?, Some(1));
    // `Db::open` applies the shared `kv` table's own list.
    assert_eq!(version(&db, "db")?, Some(1));
    let v: i32 = db.with(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get(0))?))?;
    assert_eq!(v, FORMAT_VERSION);
    // Running it again is a no-op (the baseline's CREATE has no IF NOT EXISTS).
    db.migrate(&[&NOTES_V1])?;
    Ok(())
}

#[test]
fn upgrade_keeps_rows_at_every_past_version() -> anyhow::Result<()> {
    for past in 1..=V2.len() {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        {
            let older = Migrations {
                owner: "notes",
                steps: &V2[..past],
            };
            let db = Db::open(&path)?;
            db.migrate(&[&older])?;
            db.with(|c| {
                Ok(c.execute_batch(
                    "INSERT INTO notes (text) VALUES ('!first'); INSERT INTO notes (text) VALUES ('second');",
                )?)
            })?;
        }
        let db = Db::open(&path)?;
        db.migrate(&[&NOTES_V2])?;
        assert_eq!(version(&db, "notes")?, Some(V2.len()), "from {past}");
        let rows: Vec<(String, i64)> = db.with(|c| {
            let mut s = c.prepare("SELECT text, pinned FROM notes ORDER BY id")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        let pinned_first = i64::from(past == 1);
        assert_eq!(
            rows,
            vec![("!first".into(), pinned_first), ("second".into(), 0)],
            "from {past}"
        );
    }
    Ok(())
}

#[test]
fn a_failing_step_rolls_back_every_step_of_the_run() -> anyhow::Result<()> {
    static BROKEN: Migrations = Migrations {
        owner: "notes",
        steps: &[V1[0], V2[1], |c| {
            c.execute_batch("CREATE INDEX nope ON missing(x);")?;
            Ok(())
        }],
    };
    let db = Db::open_in_memory()?;
    db.migrate(&[&NOTES_V1])?;
    let err = db.migrate(&[&BROKEN]).err().map(|e| e.to_string());
    assert!(
        err.as_deref().is_some_and(|e| e.contains("notes step 3")),
        "{err:?}"
    );
    assert_eq!(version(&db, "notes")?, Some(1));
    let has_pinned: bool = db.with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('notes') WHERE name='pinned'",
            [],
            |r| r.get(0),
        )?)
    })?;
    assert!(!has_pinned, "step 2 was rolled back with step 3");
    Ok(())
}

#[test]
fn an_owner_ahead_of_this_build_is_refused() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paseo.db");
    Db::open(&path)?.migrate(&[&NOTES_V2])?;
    let db = Db::open(&path)?;
    let err = db
        .migrate(&[&NOTES_V1])
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("notes schema version 3"), "{err}");
    assert!(err.contains("newer Paseo"), "{err}");
    // Nothing was written.
    assert_eq!(version(&db, "notes")?, Some(3));
    Ok(())
}

#[test]
fn a_newer_format_is_refused_and_left_alone() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paseo.db");
    let newer = FORMAT_VERSION + 1;
    {
        let c = Connection::open(&path)?;
        c.execute_batch(&format!(
            "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO kv VALUES ('a', 'b'); PRAGMA user_version={newer};"
        ))?;
    }
    let err = Db::open(&path)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains(&format!("database format {newer}")), "{err}");
    let c = Connection::open(&path)?;
    let v: i32 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(v, newer);
    let kept: String = c.query_row("SELECT v FROM kv WHERE k='a'", [], |r| r.get(0))?;
    assert_eq!(kept, "b");
    assert!(!dir.path().join(format!("paseo.db.{newer}.bak")).exists());
    Ok(())
}

#[test]
fn core_tables_survive_a_reopen() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("paseo.db");
    let host = paseo_core::ctx::host_id(&Db::open(&path)?)?;
    let db = Db::open(&path)?;
    assert_eq!(paseo_core::ctx::host_id(&db)?, host);
    assert_eq!(
        version(&db, "core")?,
        Some(paseo_core::ctx::MIGRATIONS.steps.len())
    );
    Ok(())
}
