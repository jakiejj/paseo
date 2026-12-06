//! Host secrets (V3 W5): the stored Groq key and anything else a crate must
//! keep secret at rest. They go to the OS keychain where one answers (macOS
//! Keychain, the Secret Service on Linux, Credential Manager on Windows) and to
//! the `kv` table otherwise (headless Linux, `[secrets] store = "sqlite"`).
//!
//! The choice is made once at start: a keychain that fails later is an error,
//! not a silent switch to SQLite, so a value never splits across the two.
//! The probe reads a key that does not exist, so it never meets an access
//! prompt; the first read of a real item can (macOS asks again when the
//! binary's signature changed, and the read times out while nobody clicks).
//! A reader at start must not fail the daemon on that: `paseo_extras`'s Groq
//! key starts without the value and retries until the keychain answers.
//! With the keychain in use, a value still in the `kv` table from before moves
//! to the keychain on its first read.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::Ctx;
use crate::config::Config;
use crate::db::Db;

/// Where secrets live. Keys are namespaced like `kv` keys (`extras.groq_key`).
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// `"keychain"` or `"sqlite"`, for logs and tests.
    fn kind(&self) -> &'static str;
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()>;
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
}

/// `[secrets]` in config.toml.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretsConfig {
    pub store: StoreChoice,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreChoice {
    /// The OS keychain when it answers at start, else SQLite.
    #[default]
    Auto,
    /// Always the `kv` table (tests, hosts where a keychain prompt would block).
    Sqlite,
}

/// The `kv` table. The database file is 0600.
pub struct SqliteSecrets {
    db: Db,
}

impl SqliteSecrets {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait]
impl SecretStore for SqliteSecrets {
    fn kind(&self) -> &'static str {
        "sqlite"
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.db.kv_get(key).await
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.db.kv_set(key, value).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.db.kv_delete(key).await
    }
}

/// This host's secret store, opened (and the keychain probed) once per daemon
/// and kept in `ctx.services` for every crate that needs it.
pub async fn for_ctx(ctx: &Ctx) -> anyhow::Result<Arc<dyn SecretStore>> {
    if let Some(store) = ctx.services.get::<dyn SecretStore>() {
        return Ok(store);
    }
    let store = open(&ctx.config, &ctx.db).await?;
    tracing::info!(store = store.kind(), "host secrets");
    ctx.services.put(store.clone());
    Ok(store)
}

/// Pins this daemon's secrets to the `kv` table. Tests call it before the
/// crates' `init` so they never touch the OS keychain.
pub fn use_sqlite(ctx: &Ctx) {
    let store: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(ctx.db.clone()));
    ctx.services.put(store);
}

/// The store `[secrets] store` asks for: the keychain when it answers, else SQLite.
pub async fn open(config: &Config, db: &Db) -> anyhow::Result<Arc<dyn SecretStore>> {
    let cfg: SecretsConfig = config.section("secrets")?;
    let sqlite = SqliteSecrets::new(db.clone());
    if cfg.store == StoreChoice::Sqlite {
        return Ok(Arc::new(sqlite));
    }
    match keychain::open(config, sqlite).await {
        Ok(store) => Ok(store),
        Err((sqlite, why)) => {
            tracing::info!("OS keychain unavailable ({why}); secrets stay in the database");
            Ok(Arc::new(sqlite))
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod keychain {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use keyring::{Entry, Error};

    use super::{SecretStore, SqliteSecrets};
    use crate::config::Config;

    const SERVICE: &str = "sh.paseo.rs";
    /// A locked Secret Service can wait on an unlock prompt nobody sees.
    const TIMEOUT: Duration = Duration::from_secs(10);

    pub struct KeychainSecrets {
        /// Accounts end with the daemon home, so two daemons on one machine
        /// (dev and production, test homes) never share an item.
        home: String,
        /// Holds values from before the keychain was used; each moves on first read.
        legacy: SqliteSecrets,
    }

    pub async fn open(
        config: &Config,
        legacy: SqliteSecrets,
    ) -> Result<Arc<dyn SecretStore>, (SqliteSecrets, String)> {
        let home = config.home.display().to_string();
        let store = KeychainSecrets { home, legacy };
        match store.blocking("probe", |e| e.get_password()).await {
            Ok(_) | Err(Error::NoEntry) => Ok(Arc::new(store)),
            Err(e) => Err((store.legacy, e.to_string())),
        }
    }

    impl KeychainSecrets {
        async fn blocking<T: Send + 'static>(
            &self,
            key: &str,
            op: impl FnOnce(&Entry) -> keyring::Result<T> + Send + 'static,
        ) -> keyring::Result<T> {
            let account = format!("{key}@{}", self.home);
            let task = tokio::task::spawn_blocking(move || op(&Entry::new(SERVICE, &account)?));
            match tokio::time::timeout(TIMEOUT, task).await {
                Ok(Ok(r)) => r,
                Ok(Err(join)) => Err(Error::PlatformFailure(Box::new(join))),
                Err(_) => Err(Error::PlatformFailure("keychain did not answer".into())),
            }
        }
    }

    #[async_trait]
    impl SecretStore for KeychainSecrets {
        fn kind(&self) -> &'static str {
            "keychain"
        }

        async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
            match self.blocking(key, |e| e.get_password()).await {
                Ok(v) => return Ok(Some(v)),
                Err(Error::NoEntry) => {}
                Err(e) => return Err(e.into()),
            }
            let Some(old) = self.legacy.get(key).await? else {
                return Ok(None);
            };
            self.set(key, &old).await?;
            Ok(Some(old))
        }

        async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
            let value = value.to_string();
            self.blocking(key, move |e| e.set_password(&value)).await?;
            self.legacy.delete(key).await
        }

        async fn delete(&self, key: &str) -> anyhow::Result<()> {
            match self.blocking(key, |e| e.delete_credential()).await {
                Ok(()) | Err(Error::NoEntry) => {}
                Err(e) => return Err(e.into()),
            }
            self.legacy.delete(key).await
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod keychain {
    use std::sync::Arc;

    use super::{SecretStore, SqliteSecrets};
    use crate::config::Config;

    pub async fn open(
        _config: &Config,
        legacy: SqliteSecrets,
    ) -> Result<Arc<dyn SecretStore>, (SqliteSecrets, String)> {
        Err((legacy, "no keychain backend on this platform".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_store_round_trips() -> anyhow::Result<()> {
        let store = SqliteSecrets::new(Db::open_in_memory()?);
        assert_eq!(store.get("extras.groq_key").await?, None);
        store.set("extras.groq_key", "gsk_1").await?;
        assert_eq!(
            store.get("extras.groq_key").await?.as_deref(),
            Some("gsk_1")
        );
        store.delete("extras.groq_key").await?;
        assert_eq!(store.get("extras.groq_key").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_choice_never_probes_the_keychain() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[secrets]\nstore = \"sqlite\"\n",
        )?;
        let config = Config::load(dir.path())?;
        let store = open(&config, &Db::open_in_memory()?).await?;
        assert_eq!(store.kind(), "sqlite");
        Ok(())
    }

    #[test]
    fn unknown_store_is_refused() {
        let parsed: Result<SecretsConfig, _> = toml::from_str("store = \"vault\"");
        assert!(parsed.is_err());
    }
}
