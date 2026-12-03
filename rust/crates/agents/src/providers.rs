//! Provider catalog: the built-in ACP adapters plus `[agents.providers.<id>]`
//! from the daemon config. Models and modes are whatever the adapter reported
//! for its last session (or a probe, before any), cached in SQLite.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::acp::{Launch, which};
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
    /// Start an installed provider's adapter once to learn its models and
    /// modes when none are cached yet (default true).
    #[serde(default)]
    pub probe: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub command: String,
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
    pub models: Vec<Choice>,
    pub modes: Vec<Choice>,
}

struct Provider {
    name: String,
    /// Tried in order; the first whose command exists wins.
    candidates: Vec<Launch>,
    /// Listed until the adapter reports its own (the probe takes seconds).
    fallback: Catalog,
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
            },
        );
        list.insert(
            "codex".to_string(),
            Provider {
                name: "Codex".into(),
                candidates: vec![launch("codex-acp", &[]), launch("npx", &["-y", CODEX_ACP])],
                fallback: Catalog::default(),
            },
        );
        list.insert(
            "antigravity".into(),
            Provider {
                name: "Antigravity".into(),
                candidates: vec![launch("agy", &["acp"])],
                fallback: Catalog::default(),
            },
        );
        for (id, p) in cfg.providers {
            let name = p
                .name
                .clone()
                .or_else(|| list.get(&id).map(|b| b.name.clone()))
                .unwrap_or_else(|| id.clone());
            list.insert(
                id,
                Provider {
                    name,
                    candidates: vec![Launch {
                        command: p.command,
                        args: p.args,
                        env: p.env,
                    }],
                    fallback: Catalog::default(),
                },
            );
        }
        let cache = ctx.db.with(|c| {
            c.execute_batch("CREATE TABLE IF NOT EXISTS provider_cache (provider TEXT PRIMARY KEY, json TEXT NOT NULL);")?;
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
    /// that is known.
    pub fn resolve(&self, id: &str) -> ApiResult<Launch> {
        self.candidate(id).map(|launch| self.bins.launch(launch))
    }

    pub async fn resolve_agent(&self, id: &str) -> ApiResult<Launch> {
        Ok(self.bins.launch_resolved(self.candidate(id)?).await)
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
    pub async fn remember(&self, ctx: &Ctx, id: &str, mut cat: Catalog) -> ApiResult<()> {
        let changed = {
            let mut cache = paseo_core::lock(&self.cache);
            let old = cache.get(id).cloned().unwrap_or_default();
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
            let (id, json) = (
                id.to_string(),
                serde_json::to_string(&cat).map_err(internal)?,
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
                .map_err(internal)?;
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<ProviderInfo> {
        self.list
            .iter()
            .map(|(id, p)| {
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
                    available: p.candidates.iter().any(|l| which(&l.command).is_some()),
                    models: cat.models,
                    modes: cat.modes,
                }
            })
            .collect()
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
}
