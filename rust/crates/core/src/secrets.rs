use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::Ctx;
use crate::config::Config;
use crate::db::Db;

#[async_trait]
pub trait SecretStore: Send + Sync {
    fn kind(&self) -> &'static str;
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>>;
    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()>;
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretsConfig {
    pub store: StoreChoice,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreChoice {
    #[default]
    Auto,
    Sqlite,
}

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

pub async fn for_ctx(ctx: &Ctx) -> anyhow::Result<Arc<dyn SecretStore>> {
    if let Some(store) = ctx.services.get::<dyn SecretStore>() {
        return Ok(store);
    }
    let store = open(&ctx.config, &ctx.db).await?;
    tracing::info!(store = store.kind(), "host secrets");
    ctx.services.put(store.clone());
    Ok(store)
}

pub fn use_sqlite(ctx: &Ctx) {
    let store: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(ctx.db.clone()));
    ctx.services.put(store);
}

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
    const TIMEOUT: Duration = Duration::from_secs(10);

    pub struct KeychainSecrets {
        home: String,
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
