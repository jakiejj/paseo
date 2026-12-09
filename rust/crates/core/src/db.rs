//! SQLite (D3). One connection behind a mutex; every access runs on the
//! blocking pool. Crates create their own tables with `CREATE TABLE IF NOT EXISTS`.
//!
//! The database file and its `-wal` / `-shm` siblings are private (0600 on
//! Unix): they hold token hashes and agent transcripts.
//!
//! Schema (W2): every crate that owns tables keeps an ordered list of
//! migration steps ([`Migrations`]) next to its `CREATE TABLE` setup. Several
//! crates share this one file, so the `schema_migrations` table holds the
//! number of steps applied per owner; `PRAGMA user_version` holds
//! [`FORMAT_VERSION`], the layout of the file itself. [`Db::migrate`] applies
//! the missing steps in one transaction; the daemon runs it for every crate at
//! start, before anything else touches the file.
//!
//! A database from a newer build is never written: a higher format, or an
//! owner with more steps than this build knows, is an error that names the
//! version. A database from before v3.0 (format 2, or v1's unstamped file)
//! is renamed to `paseo.db.<version>.bak` and the daemon starts empty. That
//! is the last wipe; from v3.0 on, a schema change is a new step.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// The file layout this build writes in `PRAGMA user_version`. Files with a
/// lower format are from before migrations and are set aside; files with a
/// higher one are refused.
pub const FORMAT_VERSION: i32 = 3;

/// One migration step. It runs inside the migration transaction, so it must
/// not depend on statements that do not work in one (`PRAGMA journal_mode`,
/// `VACUUM`). Never edit a step once released: append a new one.
pub type Step = fn(&Connection) -> anyhow::Result<()>;

/// A crate's ordered migration steps. The number of steps applied is kept
/// under `owner` in `schema_migrations`; step 1 is the v3.0 baseline.
pub struct Migrations {
    pub owner: &'static str,
    pub steps: &'static [Step],
}

/// The `kv` table every crate shares.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "db",
    steps: &[|c| {
        c.execute_batch("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);")?;
        Ok(())
    }],
};

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    /// Open (or create) the database at `path` and apply [`MIGRATIONS`].
    /// Sets aside a file from before v3.0 and refuses one from a newer build.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let _first = first_open_lock(path)?;
        set_aside_pre_migrations(path)?;
        // Create the file 0600 before SQLite does; SQLite gives the -wal and
        // -shm files the main file's mode.
        crate::fsutil::private_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let conn = Connection::open(path)?;
        let db = Self::setup(conn)?;
        // Files made by an older build may be wider; tighten all three.
        for suffix in ["", "-wal", "-shm"] {
            let p = with_suffix(path, suffix);
            if p.exists() {
                crate::fsutil::restrict(&p, 0o600)?;
            }
        }
        Ok(db)
    }

    /// Whether a build with `sets` could open the database at `path`
    /// without a downgrade: its file format and every owner's step count are
    /// no newer than `sets` know. Reads only; a missing file is fine. The
    /// upgrade handback uses it to tell whether the candidate migrated the
    /// file past what the previous binary reads.
    pub fn check_readable(path: &Path, sets: &[&Migrations]) -> anyhow::Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let c = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let format: i32 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if format > FORMAT_VERSION {
            anyhow::bail!("database format {format} is newer than this build's {FORMAT_VERSION}");
        }
        let has_table: bool = c.query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
            [],
            |r| r.get(0),
        )?;
        if has_table {
            pending(&c, sets)?;
        }
        Ok(())
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::setup(Connection::open_in_memory()?)
    }

    fn setup(conn: Connection) -> anyhow::Result<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS schema_migrations (owner TEXT PRIMARY KEY, version INTEGER NOT NULL);",
        )?;
        conn.pragma_update(None, "user_version", FORMAT_VERSION)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate(&[&MIGRATIONS])?;
        Ok(db)
    }

    /// Apply the steps of `sets` this database lacks, all in one
    /// transaction. Fails, writing nothing, when an owner has more steps
    /// applied than its list holds (a newer build wrote the file). Cheap when
    /// nothing is missing, so each crate calls it for its own list before it
    /// first touches its tables.
    pub fn migrate(&self, sets: &[&Migrations]) -> anyhow::Result<()> {
        self.with(|c| {
            if pending(c, sets)?.is_none() {
                return Ok(());
            }
            // Take the write lock before reading the versions, so a second
            // process migrating at the same time waits and then sees ours.
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(todo) = pending(&tx, sets)? {
                for (m, from) in todo {
                    for (i, step) in m.steps.iter().enumerate().skip(from) {
                        step(&tx).map_err(|e| {
                            anyhow::anyhow!("migration {} step {} failed: {e:#}", m.owner, i + 1)
                        })?;
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_migrations (owner, version) VALUES (?1, ?2)",
                        params![m.owner, m.steps.len() as i64],
                    )?;
                    tracing::info!(
                        owner = m.owner,
                        from,
                        to = m.steps.len(),
                        "applied database migrations"
                    );
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Steps applied per owner, from `schema_migrations`.
    pub fn applied(&self) -> anyhow::Result<Vec<(String, usize)>> {
        self.with(|c| {
            let mut s = c.prepare("SELECT owner, version FROM schema_migrations ORDER BY owner")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (owner, v) = row?;
                out.push((owner, usize::try_from(v).unwrap_or(0)));
            }
            Ok(out)
        })
    }

    /// Run `f` with the connection on the blocking pool.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || f(&mut crate::lock(&conn))).await?
    }

    /// Synchronous access for init-time schema setup and tests.
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        f(&mut crate::lock(&self.conn))
    }

    // ---- key-value store ----
    //
    // One shared `kv` table for small per-host settings. Namespace keys by
    // crate: `cluster.link_secret`, `extras.ntfy_topic`, `skills.selection`.

    /// Read a value synchronously (init-time).
    pub fn kv_get_now(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.with(|c| kv_get(c, key))
    }

    pub async fn kv_get(&self, key: &str) -> anyhow::Result<Option<String>> {
        let key = key.to_string();
        self.call(move |c| kv_get(c, &key)).await
    }

    pub async fn kv_set(&self, key: &str, value: impl Into<String>) -> anyhow::Result<()> {
        let (key, value) = (key.to_string(), value.into());
        self.call(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
                params![key, value],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn kv_delete(&self, key: &str) -> anyhow::Result<()> {
        let key = key.to_string();
        self.call(move |c| {
            c.execute("DELETE FROM kv WHERE k=?1", [key])?;
            Ok(())
        })
        .await
    }

    /// The stored value, or `make()` stored and returned when there is none.
    pub async fn kv_get_or_insert_with(
        &self,
        key: &str,
        make: impl FnOnce() -> String + Send + 'static,
    ) -> anyhow::Result<String> {
        let key = key.to_string();
        self.call(move |c| {
            if let Some(v) = kv_get(c, &key)? {
                return Ok(v);
            }
            let v = make();
            c.execute("INSERT INTO kv (k, v) VALUES (?1, ?2)", params![key, v])?;
            Ok(v)
        })
        .await
    }
}

/// How long a statement waits for another process's lock. Generous: a
/// loaded host stalls fsync for over a minute, and a writer in another
/// process (the CLI minting a token, the holder) holds its lock that long.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Orders the opens of one database file across processes until it is set
/// up: setting aside an old file, creating it, switching it to WAL and
/// stamping it. Unordered, the CLI minting its bootstrap token and the
/// daemon's first start race on a new file: `PRAGMA journal_mode=WAL` fails
/// at once with `database is locked` while another connection has the file
/// open (SQLite does not wait on the busy handler for it), and an opener can
/// read the other's half-made file as one from before migrations and set it
/// aside. Held by a lock file beside the database, never by a lock on the
/// database itself, whose bytes SQLite locks.
fn first_open_lock(path: &Path) -> anyhow::Result<std::fs::File> {
    let lock = crate::fsutil::private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(with_suffix(path, "-open-lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// `path` with `suffix` appended (`paseo.db` + `-wal`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// The owners in `sets` with steps missing, each with the number already
/// applied; `None` when every one is current. Errors on an owner ahead of
/// its list.
fn pending<'a>(
    c: &Connection,
    sets: &[&'a Migrations],
) -> anyhow::Result<Option<Vec<(&'a Migrations, usize)>>> {
    let mut todo = Vec::new();
    for m in sets {
        let applied: i64 = c
            .query_row(
                "SELECT version FROM schema_migrations WHERE owner=?1",
                [m.owner],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let applied = usize::try_from(applied).unwrap_or(0);
        if applied > m.steps.len() {
            anyhow::bail!(
                "the database has {} schema version {applied} but this build knows only {}: \
                 it was written by a newer Paseo. Install that version (or newer) again; \
                 a downgrade cannot open it",
                m.owner,
                m.steps.len()
            );
        }
        if applied < m.steps.len() {
            todo.push((*m, applied));
        }
    }
    Ok((!todo.is_empty()).then_some(todo))
}

/// Check the format of an existing file before [`Db::open`] uses it. One
/// from a newer build is refused. One from before migrations (format 2, or
/// an unstamped file that holds tables, as v1 left it) is renamed with its
/// `-wal` / `-shm` to `<name>.<version>.bak`, so the daemon starts empty.
/// Returns the backup path when it renamed one.
fn set_aside_pre_migrations(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    if std::fs::metadata(path).map_or(true, |m| m.len() == 0) {
        return Ok(None);
    }
    let (version, has_tables): (i32, bool) = {
        // Read-write so a leftover WAL is applied, then checkpointed into
        // the main file when this connection closes.
        let c = Connection::open(path)?;
        c.busy_timeout(BUSY_TIMEOUT)?;
        let version = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let tables: i64 = c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )?;
        (version, tables > 0)
    };
    if version > FORMAT_VERSION {
        anyhow::bail!(
            "{} has database format {version} but this build reads format {FORMAT_VERSION}: \
             it was written by a newer Paseo. Install that version (or newer) again; \
             a downgrade cannot open it",
            path.display()
        );
    }
    if version == FORMAT_VERSION || (version == 0 && !has_tables) {
        return Ok(None);
    }
    let bak = with_suffix(path, &format!(".{version}.bak"));
    std::fs::rename(path, &bak)?;
    // Keep any WAL beside the main file under SQLite's names for it, so the
    // backup opens with its last transactions.
    for suffix in ["-wal", "-shm"] {
        let side = with_suffix(path, suffix);
        if side.exists() {
            std::fs::rename(&side, with_suffix(&bak, suffix))?;
        }
    }
    tracing::warn!(
        found = version,
        expected = FORMAT_VERSION,
        backup = %bak.display(),
        "database is from before v3.0 (no migrations): renamed it and starting empty; \
         re-create or re-join the cluster and re-issue tokens"
    );
    Ok(Some(bak))
}

fn kv_get(c: &Connection, key: &str) -> anyhow::Result<Option<String>> {
    Ok(
        c.query_row("SELECT v FROM kv WHERE k=?1", [key], |r| r.get(0))
            .optional()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kv_roundtrip() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        assert_eq!(db.kv_get("a.x").await?, None);
        db.kv_set("a.x", "1").await?;
        db.kv_set("a.x", "2").await?;
        assert_eq!(db.kv_get("a.x").await?.as_deref(), Some("2"));
        assert_eq!(db.kv_get_now("a.x")?.as_deref(), Some("2"));
        assert_eq!(
            db.kv_get_or_insert_with("a.y", || "made".into()).await?,
            "made"
        );
        assert_eq!(
            db.kv_get_or_insert_with("a.y", || "other".into()).await?,
            "made"
        );
        db.kv_delete("a.x").await?;
        assert_eq!(db.kv_get("a.x").await?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn database_files_are_private() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        // A file left wide open by an older build is tightened too.
        std::fs::write(&path, b"")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        let db = Db::open(&path)?;
        db.with(|c| Ok(c.execute_batch("CREATE TABLE t (v); INSERT INTO t VALUES (1);")?))?;
        for suffix in ["", "-wal", "-shm"] {
            let p = dir.path().join(format!("paseo.db{suffix}"));
            let mode = std::fs::metadata(&p)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", p.display());
        }
        Ok(())
    }

    /// A CLI minting its bootstrap token opens `paseo.db` while the daemon's
    /// first start creates it: every opener of a new file succeeds, and they
    /// agree on one host id.
    #[test]
    fn concurrent_first_opens_agree() -> anyhow::Result<()> {
        for round in 0..40 {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("paseo.db");
            let start = std::sync::Arc::new(std::sync::Barrier::new(6));
            let openers: Vec<_> = (0..6)
                .map(|_| {
                    let (path, start) = (path.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        let db = Db::open(&path)?;
                        crate::ctx::host_id(&db)
                    })
                })
                .collect();
            let mut ids = Vec::new();
            for opener in openers {
                let id = opener.join().expect("opener panicked");
                ids.push(id.map_err(|e| anyhow::anyhow!("round {round}: {e:#}"))?);
            }
            ids.dedup();
            assert_eq!(ids.len(), 1, "round {round}: host ids {ids:?}");
            assert!(
                std::fs::read_dir(dir.path())?
                    .flatten()
                    .all(|e| !e.file_name().to_string_lossy().contains(".bak")),
                "round {round}: a new database was set aside"
            );
        }
        Ok(())
    }

    #[test]
    fn new_database_is_stamped() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        let db = Db::open(&path)?;
        let v: i32 = db.with(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get(0))?))?;
        assert_eq!(v, FORMAT_VERSION);
        drop(db);
        // Reopening the same version keeps the data.
        let db = Db::open(&path)?;
        db.with(|c| Ok(c.execute("INSERT INTO kv VALUES ('a', '1')", [])?))?;
        drop(db);
        let db = Db::open(&path)?;
        assert_eq!(db.kv_get_now("a")?.as_deref(), Some("1"));
        assert!(
            !dir.path()
                .join(format!("paseo.db.{FORMAT_VERSION}.bak"))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn pre_migrations_format_is_renamed_and_starts_empty() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        // v2 stamped format 2.
        let old = 2;
        {
            let c = Connection::open(&path)?;
            c.execute_batch(&format!(
                "PRAGMA journal_mode=WAL; CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO kv VALUES ('old', 'data'); PRAGMA user_version={old};"
            ))?;
        }
        // A stray -shm beside it (a crashed daemon) is checkpointed away by
        // the version probe and never ends up beside the new database.
        std::fs::write(dir.path().join("paseo.db-shm"), b"")?;
        let db = Db::open(&path)?;
        assert_eq!(db.kv_get_now("old")?, None, "starts empty");
        let v: i32 = db.with(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get(0))?))?;
        assert_eq!(v, FORMAT_VERSION);
        let bak = dir.path().join(format!("paseo.db.{old}.bak"));
        assert!(bak.exists());
        assert!(!dir.path().join(format!("paseo.db.{old}.bak-wal")).exists());
        let c = Connection::open(&bak)?;
        let kept: String = c.query_row("SELECT v FROM kv WHERE k='old'", [], |r| r.get(0))?;
        assert_eq!(kept, "data", "the backup keeps the old rows");
        Ok(())
    }

    #[test]
    fn unstamped_database_with_tables_is_set_aside() -> anyhow::Result<()> {
        // v1 never stamped its database, so it reads as version 0.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        {
            let c = Connection::open(&path)?;
            c.execute_batch(
                "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL); INSERT INTO kv VALUES ('a', 'b');",
            )?;
        }
        let db = Db::open(&path)?;
        assert_eq!(db.kv_get_now("a")?, None);
        assert!(dir.path().join("paseo.db.0.bak").exists());
        Ok(())
    }
}
