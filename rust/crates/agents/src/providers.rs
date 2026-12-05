//! Provider catalog: the built-in ACP adapters (Claude Code and Codex here,
//! the rest from provider plugins) plus `[agents.providers.<id>]` from the
//! daemon config. Models and modes are whatever the adapter reported
//! for its last session (or a probe, before any), cached in SQLite.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_plugin::{ProviderLaunch, ProviderPlugin, ProviderPlugins};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::acp::{Adapter, Launch, which};
use crate::npx::NpxBins;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// After a restart, send [`AgentsConfig::resume_prompt`] to agents whose
    /// turn the restart interrupted. Off by default: they resume idle.
    #[serde(default)]
    pub resume_on_startup: bool,
    /// Default "Resume working.".
    #[serde(default)]
    pub resume_prompt: Option<String>,
    /// Stop an adapter after this long without activity (default 3600).
    #[serde(default)]
    pub idle_stop_secs: Option<u64>,
    /// Run a host command after an idle sweep releases the last runtime.
    #[serde(default)]
    pub idle_release_hook: Option<String>,
    /// Start an installed provider's adapter once to learn its models and
    /// modes when none are cached yet (default true).
    #[serde(default)]
    pub probe: Option<bool>,
    /// Largest seed transcript in characters (default 200000); over it the
    /// newest items stay verbatim and older ones are summarized or dropped.
    #[serde(default)]
    pub seed_max_chars: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Required for a provider that is not built in. For a built-in one it
    /// replaces the command; without it `env` and `name` apply on top.
    #[serde(default)]
    pub command: Option<String>,
    /// `acp` (default) or, for `codex` only, `native`: drive `codex
    /// app-server` directly (command default `codex`, args `app-server`),
    /// which adds background-task listing and `agent.task.stop`.
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Choice {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The adapter's current choice when it reported the list: for a catalog,
    /// what a new session starts with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
    /// Models only: the thinking (reasoning effort) levels, from the model's
    /// own `_meta.reasoningEfforts`, else the session's `thought_level` option.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_options: Vec<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking_option_id: Option<String>,
}

impl Choice {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Catalog {
    pub models: Vec<Choice>,
    pub modes: Vec<Choice>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub available: bool,
    /// What the provider's plugin reports about it: why it cannot run, or
    /// facts that help when it fails (several lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    pub models: Vec<Choice>,
    pub modes: Vec<Choice>,
}

struct Provider {
    name: String,
    /// Tried in order; the first whose command exists wins.
    candidates: Vec<Launch>,
    /// Listed until the adapter reports its own (the probe takes seconds).
    fallback: Catalog,
    /// The plugin that contributed it; kept when the config replaces the
    /// launch.
    plugin: Option<Arc<dyn ProviderPlugin>>,
}

/// What claude-agent-acp reports, minus the account-dependent models. Its
/// model ids are aliases, so this does not go stale with each release.
fn claude_fallback() -> Catalog {
    let c = |id: &str, name: &str, description: &str| Choice {
        description: Some(description.into()),
        ..Choice::new(id, name)
    };
    Catalog {
        models: vec![
            Choice {
                is_default: true,
                ..Choice::new("default", "Default (recommended)")
            },
            Choice::new("opus", "Opus"),
            Choice::new("sonnet", "Sonnet"),
            Choice::new("haiku", "Haiku"),
        ],
        modes: vec![
            c("default", "Manual", "Always ask before making changes"),
            c(
                "acceptEdits",
                "Accept edits",
                "Automatically accept all file edits",
            ),
            c("plan", "Plan", "Create a plan before making changes"),
            c("auto", "Auto", "Claude handles permission decisions"),
            c(
                "bypassPermissions",
                "Bypass permissions",
                "Accepts all permissions",
            ),
        ],
    }
}

/// A provider from `[agents.providers.<id>]`, over the built-in one of
/// that id if any.
fn configured(id: &str, p: ProviderConfig, builtin: Option<Provider>) -> anyhow::Result<Provider> {
    let adapter = match p.adapter.as_deref() {
        None | Some("acp") => Adapter::Acp,
        Some("native") if id == "codex" => Adapter::Codex,
        Some("native") => {
            anyhow::bail!(
                "[agents.providers.{id}] adapter = \"native\" is only available for codex"
            )
        }
        Some(other) => {
            anyhow::bail!("[agents.providers.{id}] unknown adapter {other:?} (acp or native)")
        }
    };
    let (name, fallback, candidates, plugin) = match builtin {
        Some(b) => (b.name, b.fallback, b.candidates, b.plugin),
        None => (id.to_string(), Catalog::default(), vec![], None),
    };
    let candidates = match (p.command, adapter) {
        (Some(command), _) => vec![Launch {
            command,
            args: p.args,
            env: p.env,
            adapter,
        }],
        (None, Adapter::Codex) => vec![Launch {
            command: "codex".into(),
            args: if p.args.is_empty() {
                vec!["app-server".into()]
            } else {
                p.args
            },
            env: p.env,
            adapter,
        }],
        (None, Adapter::Acp) if !candidates.is_empty() => candidates
            .into_iter()
            .map(|mut l| {
                l.env.extend(p.env.clone());
                l
            })
            .collect(),
        (None, Adapter::Acp) => {
            anyhow::bail!("[agents.providers.{id}] needs a command")
        }
    };
    Ok(Provider {
        name: p.name.unwrap_or(name),
        candidates,
        fallback,
        plugin,
    })
}

/// Table `provider_cache`: part of the crate's baseline step
/// ([`crate::store::MIGRATIONS`]).
pub(crate) fn init_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS provider_cache (provider TEXT PRIMARY KEY, json TEXT NOT NULL);",
    )?;
    Ok(())
}

pub struct Providers {
    list: BTreeMap<String, Provider>,
    cache: Mutex<HashMap<String, Catalog>>,
    bins: Arc<NpxBins>,
}

/// Pinned adapters, run through npx when not installed (npx only until
/// [`NpxBins`] has found the installed bin). Verified against
/// Claude Code 2.1.332 and Codex CLI 0.172.0 (the `@zed-industries/*`
/// packages are deprecated and no longer see the current models).
const CLAUDE_ACP: &str = "@agentclientprotocol/claude-agent-acp@0.113.0";
const CODEX_ACP: &str = "@agentclientprotocol/codex-acp@2.12.1";

fn launch(command: &str, args: &[&str]) -> Launch {
    Launch {
        command: command.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(),
        adapter: Default::default(),
    }
}

impl Providers {
    pub fn load(ctx: &Ctx) -> anyhow::Result<Self> {
        let cfg: AgentsConfig = ctx.config.section("agents")?;
        let mut list = BTreeMap::new();
        list.insert(
            "claude".to_string(),
            Provider {
                name: "Claude Code".into(),
                candidates: vec![
                    launch("claude-agent-acp", &[]),
                    launch("npx", &["-y", CLAUDE_ACP]),
                ],
                fallback: claude_fallback(),
                plugin: None,
            },
        );
        list.insert(
            "codex".to_string(),
            Provider {
                name: "Codex".into(),
                candidates: vec![launch("codex-acp", &[]), launch("npx", &["-y", CODEX_ACP])],
                fallback: Catalog::default(),
                plugin: None,
            },
        );
        let plugins = ctx.services.get::<ProviderPlugins>();
        for plugin in plugins.iter().flat_map(|p| p.0.iter()) {
            list.insert(
                plugin.id().to_string(),
                Provider {
                    name: plugin.name().to_string(),
                    candidates: plugin
                        .launches()
                        .into_iter()
                        .map(|l| Launch {
                            command: l.command,
                            args: l.args,
                            env: l.env,
                            adapter: Adapter::Acp,
                        })
                        .collect(),
                    fallback: Catalog::default(),
                    plugin: Some(plugin.clone()),
                },
            );
        }
        for (id, p) in cfg.providers {
            let builtin = list.remove(&id);
            let provider = configured(&id, p, builtin)?;
            list.insert(id, provider);
        }
        ctx.db.migrate(&[&crate::store::MIGRATIONS])?;
        let cache = ctx.db.with(|c| {
            let mut s = c.prepare("SELECT provider, json FROM provider_cache")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = HashMap::new();
            for row in rows {
                let (id, json) = row?;
                if let Ok(cat) = serde_json::from_str(&json) {
                    out.insert(id, cat);
                }
            }
            Ok(out)
        })?;
        Ok(Self {
            list,
            cache: Mutex::new(cache),
            bins: Arc::new(NpxBins::load(&ctx.db)?),
        })
    }

    /// The env a provider's adapter runs with on top of the daemon's (its
    /// first candidate's; the built-ins add none).
    pub fn env(&self, id: &str) -> BTreeMap<String, String> {
        self.list
            .get(id)
            .and_then(|p| p.candidates.first())
            .map(|l| l.env.clone())
            .unwrap_or_default()
    }

    pub fn ids(&self) -> Vec<String> {
        self.list.keys().cloned().collect()
    }

    pub fn exists(&self, id: &str) -> bool {
        self.list.contains_key(id)
    }

    /// The command to run for a provider, or `unavailable` when none is
    /// installed. A pinned npx package runs its installed bin directly once
    /// that is known. Skips the plugin's check; tests only.
    #[cfg(test)]
    pub fn resolve(&self, id: &str) -> ApiResult<Launch> {
        self.candidate(id).map(|launch| self.bins.launch(launch))
    }

    /// The command that starts a provider's adapter, or `unavailable` when
    /// none is installed or its plugin reports it unavailable (too old, say),
    /// with the plugin's report. A pinned npx package's bin is looked up if
    /// not known yet.
    pub async fn resolve_agent(&self, id: &str) -> ApiResult<Launch> {
        let launch = self.candidate(id)?;
        self.check(id, launch).await?;
        Ok(self.bins.launch_resolved(launch).await)
    }

    /// [`Providers::resolve_agent`] without the npx bin lookup: an npx
    /// package runs through npx until its bin is known.
    pub async fn resolve_checked(&self, id: &str) -> ApiResult<Launch> {
        let launch = self.candidate(id)?;
        self.check(id, launch).await?;
        Ok(self.bins.launch(launch))
    }

    async fn check(&self, id: &str, launch: &Launch) -> ApiResult<()> {
        let Some(plugin) = self.plugin(id) else {
            return Ok(());
        };
        let status = plugin.status(Some(&plugin_launch(launch))).await;
        if status.available {
            return Ok(());
        }
        Err(ApiError::unavailable(status.diagnostic.unwrap_or_else(
            || format!("provider {id} is not available"),
        )))
    }

    /// Side chats (`/btw`) on provider `id`'s sessions: Claude's and Codex's own, or its
    /// plugin's.
    pub fn side(&self, id: &str) -> Option<Arc<dyn paseo_plugin::SideConversations>> {
        match id {
            "claude" => Some(Arc::new(crate::btw::claude::Claude)),
            "codex" => Some(Arc::new(crate::btw::codex::Codex)),
            _ => self.plugin(id)?.side_conversations(),
        }
    }

    /// The background tasks of provider `id`'s sessions: Claude's and Codex's own, or its
    /// plugin's.
    pub fn tasks(&self, id: &str) -> Option<Arc<dyn paseo_plugin::BackgroundTasks>> {
        match id {
            "claude" => Some(Arc::new(crate::background::claude::Claude)),
            "codex" => Some(Arc::new(crate::background::codex::Codex)),
            _ => self.plugin(id)?.background_tasks(),
        }
    }

    /// The plugin that contributed provider `id`.
    pub fn plugin(&self, id: &str) -> Option<Arc<dyn ProviderPlugin>> {
        self.list.get(id).and_then(|p| p.plugin.clone())
    }

    fn candidate(&self, id: &str) -> ApiResult<&Launch> {
        let p = self
            .list
            .get(id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown provider {id}")))?;
        p.candidates
            .iter()
            .find(|l| which(&l.command).is_some())
            .ok_or_else(|| {
                let cmds: Vec<_> = p.candidates.iter().map(|l| l.command.as_str()).collect();
                ApiError::unavailable(format!(
                    "provider {id} is not installed (looked for {})",
                    cmds.join(", ")
                ))
            })
    }

    /// What the adapter last reported (empty before it ever did).
    pub fn catalog(&self, id: &str) -> Catalog {
        paseo_core::lock(&self.cache)
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// Remember what an adapter reported. Empty lists keep the previous value
    /// (an adapter that omits models on `session/load` still has them).
    ///
    /// For a plugin whose adapter lists thinking levels for the selected model
    /// only, the other models keep the levels learned while they were selected.
    pub async fn remember(&self, ctx: &Ctx, id: &str, mut cat: Catalog) -> ApiResult<()> {
        let per_model = self.plugin(id).is_some_and(|p| p.thinking_per_model());
        let changed = {
            let mut cache = paseo_core::lock(&self.cache);
            let old = cache.get(id).cloned().unwrap_or_default();
            if per_model {
                for m in cat.models.iter_mut().filter(|m| !m.is_default) {
                    if let Some(o) = old.models.iter().find(|o| o.id == m.id) {
                        m.thinking_options = o.thinking_options.clone();
                        m.default_thinking_option_id = o.default_thinking_option_id.clone();
                    }
                }
            }
            if cat.models.is_empty() {
                cat.models = old.models.clone();
            }
            if cat.modes.is_empty() {
                cat.modes = old.modes.clone();
            }
            let changed = old != cat;
            cache.insert(id.to_string(), cat.clone());
            changed
        };
        if changed {
            self.persist(ctx, id, &cat).await?;
        }
        Ok(())
    }

    /// The thinking levels of `model` as its session reported them, for an
    /// adapter that lists them for the selected model only.
    pub async fn remember_thinking(
        &self,
        ctx: &Ctx,
        id: &str,
        model: &str,
        levels: Vec<Choice>,
    ) -> ApiResult<()> {
        let mut cat = self.catalog(id);
        let Some(m) = cat.models.iter_mut().find(|m| m.id == model) else {
            return Ok(());
        };
        if m.thinking_options == levels {
            return Ok(());
        }
        m.default_thinking_option_id = levels.iter().find(|c| c.is_default).map(|c| c.id.clone());
        m.thinking_options = levels;
        // Stored as is: `remember` would put back the cached levels of a model
        // that is not the default.
        paseo_core::lock(&self.cache).insert(id.to_string(), cat.clone());
        self.persist(ctx, id, &cat).await
    }

    async fn persist(&self, ctx: &Ctx, id: &str, cat: &Catalog) -> ApiResult<()> {
        let (id, json) = (
            id.to_string(),
            serde_json::to_string(cat).map_err(internal)?,
        );
        ctx.db
            .call(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO provider_cache (provider, json) VALUES (?1, ?2)",
                    [id, json],
                )?;
                Ok(())
            })
            .await
            .map_err(internal)
    }

    /// Every provider. A plugin's status check runs for its provider (they
    /// run concurrently; plugins cache what is slow).
    pub async fn list(&self) -> Vec<ProviderInfo> {
        let statuses = futures::future::join_all(self.list.iter().map(|(id, p)| async move {
            let installed = p.candidates.iter().find(|l| which(&l.command).is_some());
            let status = match &p.plugin {
                Some(plugin) => {
                    let launch = installed.map(plugin_launch);
                    let s = plugin.status(launch.as_ref()).await;
                    (s.available, s.diagnostic)
                }
                None => (installed.is_some(), None),
            };
            (id, p, status)
        }))
        .await;
        statuses
            .into_iter()
            .map(|(id, p, (available, diagnostic))| {
                let mut cat = self.catalog(id);
                if cat.models.is_empty() {
                    cat.models = p.fallback.models.clone();
                }
                if cat.modes.is_empty() {
                    cat.modes = p.fallback.modes.clone();
                }
                ProviderInfo {
                    id: id.clone(),
                    name: p.name.clone(),
                    available,
                    diagnostic,
                    models: cat.models,
                    modes: cat.modes,
                }
            })
            .collect()
    }
}

/// What a plugin's status check gets: `command` resolved to a path, and the
/// complete environment the adapter runs with (the daemon's minus `PASEO_*`,
/// see `Conn::spawn`, plus the provider's).
pub(crate) fn plugin_launch(l: &Launch) -> ProviderLaunch {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PASEO_"))
        .collect();
    env.extend(l.env.clone());
    ProviderLaunch {
        command: which(&l.command)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| l.command.clone()),
        args: l.args.clone(),
        env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::config::Config;
    use paseo_core::db::Db;

    /// Set in the child process of [`path_adapter_beats_npx`]: what
    /// `resolve("claude")` must give with the `PATH` it was started with.
    const EXPECT: &str = "PASEO_TEST_RESOLVE_EXPECT";

    /// The installed adapter wins over the npx fallback, npx is used without
    /// it, and with neither the provider is `unavailable`. `PATH` is process
    /// state, so each case runs this test again in a child process with its
    /// own `PATH` (nothing here starts npx: there is no tokio runtime).
    #[test]
    #[cfg(unix)]
    fn path_adapter_beats_npx() -> anyhow::Result<()> {
        if let Ok(expect) = std::env::var(EXPECT) {
            return check_resolve(&expect);
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let bin = |name: &str| -> anyhow::Result<std::path::PathBuf> {
            let d = dir.path().join(name);
            std::fs::create_dir_all(&d)?;
            let f = d.join(name);
            std::fs::write(&f, "#!/bin/sh\nexit 1\n")?;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755))?;
            Ok(d)
        };
        let (adapter, npx) = (bin("claude-agent-acp")?, bin("npx")?);
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty)?;
        for (path, expect) in [
            (vec![&npx, &adapter], "claude-agent-acp"),
            (vec![&adapter, &npx], "claude-agent-acp"),
            (vec![&npx], "npx"),
            (vec![&empty], "unavailable"),
        ] {
            let out = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "providers::tests::path_adapter_beats_npx",
                    "--exact",
                    "--nocapture",
                ])
                .env("PATH", std::env::join_paths(path)?)
                .env(EXPECT, expect)
                .output()?;
            let log = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{expect}: {log}");
            assert!(log.contains("1 passed"), "{expect}: {log}");
        }
        Ok(())
    }

    fn check_resolve(expect: &str) -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let providers = Providers::load(&ctx)?;
        match (providers.resolve("claude"), expect) {
            (Ok(l), "claude-agent-acp") => {
                assert_eq!(l.command, "claude-agent-acp");
                assert!(l.args.is_empty());
            }
            (Ok(l), "npx") => {
                assert_eq!(l.command, "npx");
                assert_eq!(l.args, ["-y", CLAUDE_ACP]);
            }
            (Err(e), "unavailable") => {
                assert_eq!(e.code, "unavailable");
                assert!(e.message.contains("claude-agent-acp, npx"), "{}", e.message);
            }
            (got, _) => anyhow::bail!("expected {expect}, got {got:?}"),
        }
        Ok(())
    }

    fn provider(v: serde_json::Value) -> ProviderConfig {
        serde_json::from_value(v).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn adapter_picks_how_codex_runs() -> anyhow::Result<()> {
        use serde_json::json;
        let builtin = || {
            Some(Provider {
                name: "Codex".into(),
                candidates: vec![launch("codex-acp", &[]), launch("npx", &["-y", CODEX_ACP])],
                fallback: Catalog::default(),
                plugin: None,
            })
        };
        // Native without a command runs `codex app-server`.
        let p = configured("codex", provider(json!({"adapter": "native"})), builtin())?;
        assert_eq!(p.candidates.len(), 1);
        assert_eq!(p.candidates[0].command, "codex");
        assert_eq!(p.candidates[0].args, ["app-server"]);
        assert_eq!(p.candidates[0].adapter, Adapter::Codex);
        assert_eq!(p.name, "Codex");
        // ACP stays the default and keeps the built-in launch.
        let p = configured("codex", provider(json!({"env": {"A": "1"}})), builtin())?;
        assert_eq!(p.candidates.len(), 2);
        assert!(p.candidates.iter().all(|l| l.adapter == Adapter::Acp));
        assert!(
            p.candidates
                .iter()
                .all(|l| l.env.get("A").map(String::as_str) == Some("1"))
        );
        let p = configured(
            "codex",
            provider(json!({"adapter": "native", "command": "/opt/codex"})),
            builtin(),
        )?;
        assert_eq!(p.candidates[0].command, "/opt/codex");
        assert_eq!(p.candidates[0].adapter, Adapter::Codex);
        // Only Codex has a native adapter; unknown values are errors.
        assert!(configured("claude", provider(json!({"adapter": "native"})), None).is_err());
        assert!(configured("codex", provider(json!({"adapter": "grpc"})), builtin()).is_err());
        assert!(configured("mine", provider(json!({"name": "x"})), None).is_err());
        Ok(())
    }
}
