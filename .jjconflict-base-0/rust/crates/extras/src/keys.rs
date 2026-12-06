//! The Groq key behind dictation and the LLM. A key from the config file
//! (`api_key`, or the `api_key_env` variable) wins. Otherwise the app can store
//! one with `groq.key.set`; it lives in the OS keychain, or the kv table where
//! there is none (`paseo_core::secrets`), and takes effect without a restart.
//!
//! The stored key is per host and never replicates: a host without a key
//! already forwards dictation and LLM calls to a peer that has one, judged
//! live by `groq.key.own`. No response, error, log line or `Debug` output
//! carries the key.

use std::sync::{Arc, Mutex};

use paseo_core::secrets::SecretStore;
use paseo_core::{ApiError, Empty, MethodOpts, Registry, internal, lock};
use reqwest::header::HeaderValue;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::Secret;

const STORED_KEY: &str = "extras.groq_key";
/// How often a stored key the secret store would not give at start is tried again.
const RETRY: std::time::Duration = std::time::Duration::from_secs(30);

pub struct GroqKeys {
    dictation_cfg: Option<Secret>,
    llm_cfg: Option<Secret>,
    stored: Mutex<Option<Secret>>,
    secrets: Arc<dyn SecretStore>,
    /// Held across a `set`'s store and swap so concurrent sets end in the same state on disk and in memory.
    set_lock: tokio::sync::Mutex<()>,
    /// A `set` ran: a late load of the old stored key must not overwrite it.
    changed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for GroqKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroqKeys")
            .field("dictation_cfg", &self.dictation_cfg)
            .field("llm_cfg", &self.llm_cfg)
            .field("stored", &self.stored)
            .field("secrets", &self.secrets.kind())
            .finish()
    }
}

impl GroqKeys {
    /// Read the stored key. A store that fails (a macOS keychain whose
    /// access prompt nobody has answered yet: a differently signed build
    /// asks again) does not fail the daemon: it starts without the stored key
    /// and keeps trying every [`RETRY`] until the store answers.
    pub async fn load(
        secrets: Arc<dyn SecretStore>,
        dictation_cfg: Option<Secret>,
        llm_cfg: Option<Secret>,
    ) -> Arc<Self> {
        Self::load_retrying(secrets, dictation_cfg, llm_cfg, RETRY).await
    }

    async fn load_retrying(
        secrets: Arc<dyn SecretStore>,
        dictation_cfg: Option<Secret>,
        llm_cfg: Option<Secret>,
        every: std::time::Duration,
    ) -> Arc<Self> {
        let first = secrets.get(STORED_KEY).await;
        let keys = Arc::new(Self {
            dictation_cfg,
            llm_cfg,
            stored: Mutex::new(None),
            secrets,
            set_lock: tokio::sync::Mutex::new(()),
            changed: std::sync::atomic::AtomicBool::new(false),
        });
        match first {
            Ok(v) => *lock(&keys.stored) = v.and_then(|k| Secret::new(&k)),
            Err(e) => {
                tracing::warn!(
                    store = keys.secrets.kind(),
                    "the stored Groq key is unavailable ({e:#}); retrying every {}s \
                     (on macOS, allow access in the keychain prompt)",
                    every.as_secs()
                );
                tokio::spawn(retry(Arc::downgrade(&keys), every));
            }
        }
        keys
    }

    pub fn dictation(&self) -> Option<Secret> {
        self.dictation_cfg.clone().or_else(|| self.stored())
    }

    pub fn llm(&self) -> Option<Secret> {
        self.llm_cfg.clone().or_else(|| self.stored())
    }

    /// Fixed for the daemon's lifetime, so a static capability.
    pub fn dictation_in_config(&self) -> bool {
        self.dictation_cfg.is_some()
    }

    pub fn llm_in_config(&self) -> bool {
        self.llm_cfg.is_some()
    }

    /// Both capabilities have a config key, so a stored key would never be used.
    /// With only one, the other falls back to the stored key.
    pub fn in_config(&self) -> bool {
        self.dictation_cfg.is_some() && self.llm_cfg.is_some()
    }

    fn stored(&self) -> Option<Secret> {
        lock(&self.stored).clone()
    }

    fn status(&self) -> Status {
        let source = if self.in_config() {
            Source::Config
        } else if self.stored().is_some() {
            Source::Stored
        } else {
            Source::None
        };
        Status {
            set: source != Source::None,
            source,
        }
    }
}

/// Load the stored key once the store answers; ends with the keys.
async fn retry(keys: std::sync::Weak<GroqKeys>, every: std::time::Duration) {
    loop {
        tokio::time::sleep(every).await;
        let Some(k) = keys.upgrade() else { return };
        let Ok(v) = k.secrets.get(STORED_KEY).await else {
            continue;
        };
        let _g = k.set_lock.lock().await;
        if !k.changed.load(std::sync::atomic::Ordering::SeqCst) {
            *lock(&k.stored) = v.and_then(|s| Secret::new(&s));
        }
        tracing::info!("the stored Groq key is available again");
        return;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Source {
    /// `[dictation]` / `[llm]` `api_key`, or the `api_key_env` variable (default `GROQ_API_KEY`).
    Config,
    /// Stored with `groq.key.set`.
    Stored,
    None,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Status {
    /// Dictation and the LLM have a key on this host.
    set: bool,
    source: Source,
}

#[derive(Deserialize, JsonSchema)]
struct SetParams {
    /// The Groq API key; `""` clears the stored one.
    key: String,
}

/// What this host can serve with its own key; peers read it live.
#[derive(Serialize, JsonSchema)]
struct Own {
    dictation: bool,
    llm: bool,
}

pub fn register(reg: &mut Registry, keys: Arc<GroqKeys>) {
    let k = keys.clone();
    reg.method(
        "groq.key.status",
        MethodOpts::client(
            "Whether this host has a Groq key for dictation and the LLM, and where it comes from",
        ),
        move |_req, _: Empty| {
            let k = k.clone();
            async move { Ok(k.status()) }
        },
    );

    let k = keys.clone();
    reg.method(
        "groq.key.set",
        MethodOpts::client("Store this host's Groq key (\"\" clears it); a config.toml key wins and makes this a conflict"),
        move |_req, p: SetParams| {
            let k = k.clone();
            async move {
                let new = Secret::new(&p.key);
                if let Some(key) = &new
                    && HeaderValue::from_str(&format!("Bearer {}", key.expose())).is_err()
                {
                    return Err(ApiError::bad_request(
                        "the key has characters that cannot go in an HTTP header",
                    ));
                }
                if new.is_some() && k.in_config() {
                    return Err(ApiError::conflict(
                        "this host's Groq key comes from the daemon config (`api_key` or the `api_key_env` variable under [dictation] / [llm]); change it there",
                    ));
                }
                let _g = k.set_lock.lock().await;
                match &new {
                    Some(key) => k.secrets.set(STORED_KEY, key.expose()).await,
                    None => k.secrets.delete(STORED_KEY).await,
                }
                .map_err(internal)?;
                let cleared = new.is_none();
                *lock(&k.stored) = new;
                k.changed.store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::info!(cleared, "groq key {}", if cleared { "cleared" } else { "stored" });
                Ok(k.status())
            }
        },
    );

    let k = keys;
    reg.method(
        "groq.key.own",
        MethodOpts::internal("Whether this host has its own key for dictation and the LLM (read by peers looking for one)"),
        move |_req, _: Empty| {
            let k = k.clone();
            async move {
                Ok(Own {
                    dictation: k.dictation().is_some(),
                    llm: k.llm().is_some(),
                })
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::db::Db;
    use paseo_core::secrets::SqliteSecrets;

    fn sqlite() -> Arc<dyn SecretStore> {
        Arc::new(SqliteSecrets::new(
            Db::open_in_memory().expect("in-memory database"),
        ))
    }

    fn keys(dictation: Option<&str>, llm: Option<&str>, stored: Option<&str>) -> GroqKeys {
        GroqKeys {
            dictation_cfg: dictation.and_then(Secret::new),
            llm_cfg: llm.and_then(Secret::new),
            stored: Mutex::new(stored.and_then(Secret::new)),
            secrets: sqlite(),
            set_lock: tokio::sync::Mutex::new(()),
            changed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// `load` reads the key `groq.key.set` stored through the secret store.
    #[tokio::test]
    async fn load_reads_the_stored_key() -> anyhow::Result<()> {
        let secrets = sqlite();
        secrets.set(STORED_KEY, "gsk_saved").await?;
        let k = GroqKeys::load(secrets, None, None).await;
        assert_eq!(k.status().source, Source::Stored);
        assert_eq!(
            k.llm().map(|s| s.expose().to_string()).as_deref(),
            Some("gsk_saved")
        );
        Ok(())
    }

    /// A store that fails until the user allows access (a keychain prompt
    /// nobody has clicked yet), then answers.
    struct PromptedStore {
        inner: Arc<dyn SecretStore>,
        allowed: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl SecretStore for PromptedStore {
        fn kind(&self) -> &'static str {
            "keychain"
        }
        async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
            if !self.allowed.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("Platform secure storage failure: keychain did not answer");
            }
            self.inner.get(key).await
        }
        async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
            self.inner.set(key, value).await
        }
        async fn delete(&self, key: &str) -> anyhow::Result<()> {
            self.inner.delete(key).await
        }
    }

    /// A keychain that does not answer at start does not stop the daemon:
    /// the stored key is missing until it answers, then loads.
    #[tokio::test]
    async fn an_unanswered_keychain_loads_the_key_later() -> anyhow::Result<()> {
        let inner = sqlite();
        inner.set(STORED_KEY, "gsk_saved").await?;
        let store = Arc::new(PromptedStore {
            inner,
            allowed: std::sync::atomic::AtomicBool::new(false),
        });
        let k = GroqKeys::load_retrying(
            store.clone(),
            None,
            None,
            std::time::Duration::from_millis(20),
        )
        .await;
        assert_eq!(k.status().source, Source::None);
        store
            .allowed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while k.status().source != Source::Stored {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the key never loaded"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// A config key for one capability leaves the other on the stored key, so
    /// status reports the stored key and a set is allowed.
    #[test]
    fn one_config_key_reports_the_stored_key() {
        for (d, l) in [(Some("gsk_d"), None), (None, Some("gsk_l"))] {
            let k = keys(d, l, None);
            assert!(!k.in_config());
            assert_eq!(k.status().source, Source::None);
            assert!(!k.status().set);
            let k = keys(d, l, Some("gsk_s"));
            assert_eq!(k.status().source, Source::Stored);
            assert!(k.status().set);
            assert!(k.dictation().is_some() && k.llm().is_some());
        }
        let k = keys(Some("gsk_d"), Some("gsk_l"), Some("gsk_s"));
        assert!(k.in_config());
        assert_eq!(k.status().source, Source::Config);
    }

    #[test]
    fn debug_never_shows_a_key() {
        let keys = GroqKeys {
            dictation_cfg: Secret::new("gsk_cfg_LEAK"),
            llm_cfg: None,
            stored: Mutex::new(Secret::new("gsk_stored_LEAK")),
            secrets: sqlite(),
            set_lock: tokio::sync::Mutex::new(()),
            changed: std::sync::atomic::AtomicBool::new(false),
        };
        let shown = format!("{keys:?}");
        assert!(!shown.contains("LEAK"), "{shown}");
        assert_eq!(
            keys.llm().map(|k| k.expose().to_string()).as_deref(),
            Some("gsk_stored_LEAK")
        );
    }
}
