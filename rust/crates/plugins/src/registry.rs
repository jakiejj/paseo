//! The plugin registry: built-ins compiled into the daemon plus external plugins from
//! `[plugins.<id>] command = ...`.
//!
//! A plugin is enabled when `[plugins] enabled` is on and its own switch is on. Its own switch is
//! the `plugin.enable`/`plugin.disable` override if one was set, else `[plugins.<id>] enabled`,
//! else on. Overrides live in the db (kv `plugins.enabled`), not config.toml: nothing in the daemon
//! writes config.toml, and rewriting it would drop the user's comments.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, ApiResult, internal, lock};
use paseo_plugin::{Plugin, PluginInfo, UsageSource};
use schemars::JsonSchema;
use serde::Serialize;

use crate::config::{PluginConfig, PluginsConfig};
use crate::external::{External, ProxySource, Status, Timeouts, tail_log};
use crate::usage::SourceSet;

/// An external plugin and its configured command.
type ExternalRow = (Arc<External>, Option<String>);

const OVERRIDES_KEY: &str = "plugins.enabled";

struct Builtin {
    info: PluginInfo,
    sources: Vec<Arc<dyn UsageSource>>,
    providers: Vec<String>,
}

struct Inner {
    config: PluginsConfig,
    overrides: BTreeMap<String, bool>,
    externals: BTreeMap<String, Arc<External>>,
}

pub struct Plugins {
    home: PathBuf,
    db: Db,
    timeouts: Timeouts,
    builtins: Vec<Builtin>,
    inner: Mutex<Inner>,
}

/// One row of `plugin.list`.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    /// Unknown for an external plugin that has not started yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub builtin: bool,
    pub enabled: bool,
    /// `ok` (built-in, or external and running), `stopped` (external, not running: not used yet,
    /// idle or disabled), `failed` (see `error`) or `disabled` (built-in turned off).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// External plugins: the program run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub contributes: PluginContributes,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema, PartialEq)]
pub struct PluginContributes {
    /// Usage source ids. An external plugin's are known once it has started.
    pub usage_sources: Vec<String>,
    /// Provider ids (built-ins only).
    pub providers: Vec<String>,
}

impl Plugins {
    /// `plugins` are the built-ins; `config` the daemon's config.toml.
    pub fn load(
        config: &Config,
        db: Db,
        plugins: Vec<Arc<dyn Plugin>>,
        timeouts: Timeouts,
    ) -> anyhow::Result<Arc<Self>> {
        let builtins: Vec<Builtin> = plugins
            .iter()
            .map(|p| Builtin {
                info: p.info(),
                sources: p.usage_sources(),
                providers: p.providers().iter().map(|p| p.id().to_string()).collect(),
            })
            .collect();
        let ids: BTreeSet<String> = builtins.iter().map(|b| b.info.id.clone()).collect();
        let cfg = PluginsConfig::load(config, &ids)?;
        let overrides = match db.kv_get_now(OVERRIDES_KEY)? {
            Some(s) => serde_json::from_str(&s).unwrap_or_default(),
            None => BTreeMap::new(),
        };
        let me = Arc::new(Self {
            home: config.home.clone(),
            db,
            timeouts,
            builtins,
            inner: Mutex::new(Inner {
                config: PluginsConfig::default(),
                overrides,
                externals: BTreeMap::new(),
            }),
        });
        me.apply(cfg);
        Ok(me)
    }

    fn logs_dir(&self) -> PathBuf {
        self.home.join("logs").join("plugins")
    }

    /// Take a new `[plugins]` section: add, update and drop external plugins. Returns the
    /// externals that went away so the caller can stop them.
    fn apply(&self, cfg: PluginsConfig) -> Vec<(Arc<External>, Option<PluginConfig>)> {
        let mut inner = lock(&self.inner);
        let mut changed = Vec::new();
        let mut next = BTreeMap::new();
        for (id, spec) in &cfg.plugins {
            if spec.command.is_none() {
                continue;
            }
            let ext = match inner.externals.remove(id) {
                Some(e) => {
                    changed.push((e.clone(), Some(spec.clone())));
                    e
                }
                None => External::new(id, spec.clone(), &self.logs_dir(), self.timeouts.clone()),
            };
            next.insert(id.clone(), ext);
        }
        changed.extend(
            std::mem::take(&mut inner.externals)
                .into_values()
                .map(|e| (e, None)),
        );
        inner.externals = next;
        inner.config = cfg;
        changed
    }

    fn enabled_in(inner: &Inner, id: &str) -> bool {
        inner.config.enabled
            && inner.overrides.get(id).copied().unwrap_or_else(|| {
                inner
                    .config
                    .plugins
                    .get(id)
                    .and_then(|p| p.enabled)
                    .unwrap_or(true)
            })
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        Self::enabled_in(&lock(&self.inner), id)
    }

    fn exists(&self, id: &str) -> bool {
        self.builtins.iter().any(|b| b.info.id == id)
            || lock(&self.inner).externals.contains_key(id)
    }

    /// Provider ids of enabled built-ins, read once at startup by the agents crate.
    pub fn enabled_builtin_ids(&self) -> Vec<String> {
        let inner = lock(&self.inner);
        self.builtins
            .iter()
            .filter(|b| Self::enabled_in(&inner, &b.info.id))
            .map(|b| b.info.id.clone())
            .collect()
    }

    fn external(&self, id: &str) -> Option<Arc<External>> {
        lock(&self.inner).externals.get(id).cloned()
    }

    fn externals(&self) -> Vec<Arc<External>> {
        lock(&self.inner).externals.values().cloned().collect()
    }

    pub async fn list(&self) -> Vec<PluginEntry> {
        let mut out = Vec::new();
        let (enabled, externals): (BTreeMap<String, bool>, Vec<ExternalRow>) = {
            let inner = lock(&self.inner);
            let ids = self
                .builtins
                .iter()
                .map(|b| b.info.id.clone())
                .chain(inner.externals.keys().cloned());
            (
                ids.map(|id| {
                    let on = Self::enabled_in(&inner, &id);
                    (id, on)
                })
                .collect(),
                inner
                    .externals
                    .iter()
                    .map(|(id, e)| {
                        let cmd = inner.config.plugins.get(id).and_then(|p| p.command.clone());
                        (e.clone(), cmd)
                    })
                    .collect(),
            )
        };
        for b in &self.builtins {
            let on = enabled.get(&b.info.id).copied().unwrap_or(false);
            out.push(PluginEntry {
                id: b.info.id.clone(),
                name: b.info.name.clone(),
                version: Some(b.info.version.clone()),
                builtin: true,
                enabled: on,
                status: if on { "ok" } else { "disabled" }.into(),
                error: None,
                command: None,
                contributes: PluginContributes {
                    usage_sources: b.sources.iter().map(|s| s.meta().id).collect(),
                    providers: b.providers.clone(),
                },
            });
        }
        for (ext, command) in externals {
            let meta = ext.cached_meta().await;
            let (status, error) = match ext.status() {
                Status::Ok => ("ok", None),
                Status::Stopped => ("stopped", None),
                Status::Failed(e) => ("failed", Some(e)),
            };
            out.push(PluginEntry {
                id: ext.id.clone(),
                name: meta
                    .as_ref()
                    .map(|m| m.info.name.clone())
                    .unwrap_or_else(|| ext.id.clone()),
                version: meta.as_ref().map(|m| m.info.version.clone()),
                builtin: false,
                enabled: enabled.get(&ext.id).copied().unwrap_or(false),
                status: status.into(),
                error,
                command,
                contributes: PluginContributes {
                    usage_sources: meta
                        .map(|m| {
                            m.contributes
                                .usage_sources
                                .into_iter()
                                .map(|s| s.id)
                                .collect()
                        })
                        .unwrap_or_default(),
                    providers: Vec::new(),
                },
            });
        }
        out
    }

    /// Turn one plugin on or off and remember it in the db. Turning an external one off stops
    /// its process. A built-in provider plugin's change applies on the next daemon start.
    pub async fn set_enabled(&self, id: &str, on: bool) -> ApiResult<()> {
        if !self.exists(id) {
            return Err(ApiError::not_found(format!("no plugin {id}")));
        }
        let saved = {
            let mut inner = lock(&self.inner);
            if on && !inner.config.enabled {
                return Err(ApiError::conflict(
                    "plugins are off: set [plugins] enabled = true in config.toml",
                ));
            }
            inner.overrides.insert(id.into(), on);
            serde_json::to_string(&inner.overrides).map_err(internal)?
        };
        self.db
            .kv_set(OVERRIDES_KEY, saved)
            .await
            .map_err(internal)?;
        if !on && let Some(e) = self.external(id) {
            e.stop().await;
        }
        Ok(())
    }

    /// Re-read `[plugins]` from config.toml and restart external plugins: the one named, or all.
    pub async fn reload(&self, id: Option<&str>) -> ApiResult<()> {
        let config =
            Config::load(&self.home).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        let ids: BTreeSet<String> = self.builtins.iter().map(|b| b.info.id.clone()).collect();
        let cfg = PluginsConfig::load(&config, &ids)
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        if let Some(id) = id
            && !ids.contains(id)
            && !cfg.plugins.contains_key(id)
        {
            return Err(ApiError::not_found(format!("no plugin {id}")));
        }
        for (ext, spec) in self.apply(cfg) {
            match spec {
                Some(spec) if id.is_none_or(|i| i == ext.id) => ext.reload(spec).await,
                Some(_) => {}
                None => ext.stop().await,
            }
        }
        Ok(())
    }

    /// The last `tail` lines of an external plugin's stderr. Built-ins log to the daemon log.
    pub fn logs(&self, id: &str, tail: usize) -> ApiResult<Vec<String>> {
        if let Some(e) = self.external(id) {
            return tail_log(e.log_path(), tail).map_err(internal);
        }
        if self.exists(id) {
            return Ok(Vec::new());
        }
        Err(ApiError::not_found(format!("no plugin {id}")))
    }

    /// Stop external plugins idle past their limit.
    pub async fn reap_idle(&self) {
        for e in self.externals() {
            e.stop_if_idle().await;
        }
    }

    /// Daemon shutdown: kill every external plugin's process group.
    pub fn kill_all(&self) {
        for e in self.externals() {
            e.kill_now();
        }
    }
}

#[async_trait::async_trait]
impl SourceSet for Plugins {
    /// Sources of enabled plugins, built-ins first; a later duplicate id is dropped. External
    /// plugins start here when needed; one that cannot start contributes nothing this time.
    async fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        let mut out: Vec<Arc<dyn UsageSource>> = Vec::new();
        let mut seen = BTreeSet::new();
        for b in &self.builtins {
            if self.is_enabled(&b.info.id) {
                for s in &b.sources {
                    if seen.insert(s.meta().id) {
                        out.push(s.clone());
                    }
                }
            }
        }
        let externals: Vec<Arc<External>> = self
            .externals()
            .into_iter()
            .filter(|e| self.is_enabled(&e.id))
            .collect();
        let metas = futures::future::join_all(externals.iter().map(|e| e.meta())).await;
        for (ext, meta) in externals.into_iter().zip(metas) {
            match meta {
                Ok(m) => {
                    for meta in m.contributes.usage_sources {
                        if seen.insert(meta.id.clone()) {
                            out.push(Arc::new(ProxySource {
                                ext: ext.clone(),
                                meta,
                            }));
                        } else {
                            tracing::warn!(plugin = %ext.id, source = %meta.id, "duplicate usage source id; ignored");
                        }
                    }
                }
                Err(e) => tracing::warn!(plugin = %ext.id, "plugin unavailable: {e}"),
            }
        }
        out
    }
}
