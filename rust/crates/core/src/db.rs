//! SQLite (D3). One connection behind a mutex; every access runs on the
//! blocking pool. Crates create their own tables with `CREATE TABLE IF NOT EXISTS`.
//!
//! The database file and its `-wal` / `-shm` siblings are private (0600 on
//! Unix): they hold token hashes and agent transcripts.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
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
            let mut p = path.as_os_str().to_owned();
            p.push(suffix);
            let p = std::path::PathBuf::from(p);
            if p.exists() {
                crate::fsutil::restrict(&p, 0o600)?;
            }
        }
        Ok(db)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::setup(Connection::open_in_memory()?)
    }

    fn setup(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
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
}
