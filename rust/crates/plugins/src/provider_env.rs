//! Configured providers for host usage discovery. A port of
//! `packages/server/src/server/plugins/usage-sources/provider-env.ts` and the
//! `listUsageProviders` half of `provider-snapshot-manager.ts`.
//!
//! A provider configured with its own environment (`[agents.providers.claude] env =
//! { CLAUDE_CONFIG_DIR = "/work" }`) can name a login the daemon's default environment does not.
//! The usage engine discovers it in a scope of its own, sent only to the sources that list the
//! provider, and carrying only non-secret locator variables.

use std::collections::{BTreeMap, BTreeSet};

use paseo_core::agent_api::PROVIDER_ACCOUNTS;
use paseo_core::{ApiResult, Ctx};
use paseo_plugin::ProviderPlugin;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// OS and XDG directory variables every configured-provider scope may carry. A source adds its
/// own locator variables through `UsageSourceMeta::locator_env_keys`.
pub const BASE_USAGE_DISCOVERY_LOCATOR_ENV_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "USER",
    "APPDATA",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// One enabled provider configured with its own environment or command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEnvironment {
    pub id: String,
    /// The provider id sources list in `providers`: what an account extends, else `id`.
    pub provider: String,
    /// The provider's display name; names the logins discovered through it.
    pub label: String,
    /// The provider's effective environment: the daemon's with the provider's own on top.
    pub env: BTreeMap<String, String>,
    /// The variables the provider's own configuration sets, when known.
    pub configured_env_keys: Option<Vec<String>>,
    /// How the provider's CLI is launched, for the source that owns the provider.
    pub launch: Option<(String, Vec<String>)>,
}

/// A provider as usage reports name the logins it runs on.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ProviderInstanceRef {
    /// Provider id.
    pub id: String,
    pub label: String,
}

/// The enabled providers of one configuration, as host usage discovery needs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageProviders {
    /// Providers configured with their own environment or command.
    pub environments: Vec<ProviderEnvironment>,
    /// Providers that launch with nothing of their own, so they run on the host's logins.
    pub host_providers: Vec<HostProvider>,
    /// Accounts that cannot start now. Their sessions are on no known login, so they must not be
    /// looked up on the host's.
    pub unresolved: BTreeSet<String>,
}

/// An enabled provider on the host's logins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProvider {
    pub instance: ProviderInstanceRef,
    /// What an account extends, else the provider itself.
    pub provider: String,
}

/// The locator variables of `env` a source may see: the base keys plus the source's own. `None`
/// when there are none, or when the provider configures none of them itself (its only
/// configuration is a token or another secret).
pub fn select_provider_usage_env(
    env: &BTreeMap<String, String>,
    configured_env_keys: Option<&[String]>,
    locator_env_keys: &[String],
) -> Option<BTreeMap<String, String>> {
    let allowed: BTreeSet<&str> = BASE_USAGE_DISCOVERY_LOCATOR_ENV_KEYS
        .iter()
        .copied()
        .chain(locator_env_keys.iter().map(String::as_str))
        .collect();
    if let Some(keys) = configured_env_keys
        && !keys
            .iter()
            .any(|k| env.contains_key(k) && allowed.contains(k.as_str()))
    {
        return None;
    }
    let filtered: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| allowed.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (!filtered.is_empty()).then_some(filtered)
}

/// Where the engine finds configured providers: the daemon's config in production, a fixed list
/// in tests.
#[async_trait::async_trait]
pub trait ProviderEnvironments: Send + Sync {
    /// The enabled providers, in provider order. `daemon_env` is the environment a provider's own
    /// is laid over.
    async fn usage_providers(
        &self,
        snapshot: &ProviderSnapshot<'_>,
        daemon_env: &BTreeMap<String, String>,
    ) -> UsageProviders;
}

/// The `[agents.providers]` fields usage discovery reads; the agents crate owns the rest.
#[derive(Debug, Default, Deserialize)]
struct AgentsSection {
    #[serde(default)]
    providers: BTreeMap<String, ConfiguredProvider>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ConfiguredProvider {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
pub(crate) struct ListedProvider {
    #[serde(default)]
    pub(crate) available: bool,
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    extends: Option<String>,
}

impl ListedProvider {
    /// What sources know the provider by.
    pub(crate) fn base(&self) -> &str {
        self.extends.as_deref().unwrap_or(&self.id)
    }
}

/// How an account launches ([`PROVIDER_ACCOUNTS`]): what the agents crate resolved from its
/// settings, with a placeholder for anything that may be a secret.
#[derive(Deserialize)]
struct AccountLaunch {
    id: String,
    /// `false` when it cannot start, as when its API key is missing.
    ready: bool,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    unset_env: Vec<String>,
    #[serde(default)]
    args: Vec<String>,
}

/// Discovery and report visibility share one provider listing, including when agents
/// live in the holder. Do not request a catalog refresh for a usage poll.
pub struct ProviderSnapshot<'a> {
    ctx: &'a Ctx,
    cell: tokio::sync::OnceCell<Option<BTreeMap<String, ListedProvider>>>,
}

impl<'a> ProviderSnapshot<'a> {
    pub fn new(ctx: &'a Ctx) -> Self {
        Self {
            ctx,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    pub(crate) async fn listed(&self) -> Option<&BTreeMap<String, ListedProvider>> {
        self.cell
            .get_or_init(|| async {
                let listed: ApiResult<Vec<ListedProvider>> = self
                    .ctx
                    .call_internal("provider.list", json!({ "probe": false }))
                    .await;
                match listed {
                    Ok(list) => Some(list.into_iter().map(|p| (p.id.clone(), p)).collect()),
                    Err(e) => {
                        tracing::debug!("usage provider list unavailable: {}", e.message);
                        None
                    }
                }
            })
            .await
            .as_ref()
    }
}

/// The accounts, by id. An older agent holder has none.
async fn accounts(ctx: &Ctx) -> BTreeMap<String, AccountLaunch> {
    let accounts: ApiResult<Vec<AccountLaunch>> =
        ctx.call_internal(PROVIDER_ACCOUNTS, json!({})).await;
    match accounts {
        Ok(list) => list.into_iter().map(|a| (a.id.clone(), a)).collect(),
        Err(e) => {
            tracing::debug!("usage account list unavailable: {}", e.message);
            BTreeMap::new()
        }
    }
}

// Registration lookup must not run the provider status hook (it can spawn a CLI).
fn resolve_launch(
    id: &str,
    provider: &ConfiguredProvider,
    plugin: Option<&dyn ProviderPlugin>,
    env: &mut BTreeMap<String, String>,
) -> Option<(String, Vec<String>)> {
    if let Some(command) = &provider.command {
        return Some((command.clone(), provider.args.clone()));
    }
    let Some(plugin) = plugin else {
        return Some((id.to_owned(), Vec::new()));
    };
    let Some(launch) = plugin.launches().into_iter().next() else {
        tracing::warn!(provider = id, "no usage launch registered");
        return None;
    };
    env.extend(launch.env);
    Some((launch.command, launch.args))
}

/// The providers `provider.list` reports enabled. Those whose `[agents.providers]` entry sets an
/// `env` or a `command` have an environment of their own; the rest run on the host's logins. An
/// environment's launch is the configured command; without one, the provider plugin's own launch,
/// else the provider id as the binary (TypeScript's `buildProviderUsageLaunch`).
pub struct ConfiguredProviders;

#[async_trait::async_trait]
impl ProviderEnvironments for ConfiguredProviders {
    async fn usage_providers(
        &self,
        snapshot: &ProviderSnapshot<'_>,
        daemon_env: &BTreeMap<String, String>,
    ) -> UsageProviders {
        let ctx = snapshot.ctx;
        let section: AgentsSection = match ctx.config.section("agents") {
            Ok(section) => section,
            Err(e) => {
                tracing::warn!("usage discovery skips configured providers: {e:#}");
                return UsageProviders::default();
            }
        };
        let Some(listed) = snapshot.listed().await else {
            return UsageProviders::default();
        };
        let accounts = accounts(ctx).await;
        let plugins = ctx
            .services
            .get::<crate::Plugins>()
            .map(|p| p.enabled_providers())
            .unwrap_or_default();
        let mut out = UsageProviders::default();
        for (id, listed) in listed {
            let base = listed.base();
            let account = accounts.get(id);
            // Never discovered under the host's environment: that names another login.
            if account.map_or(listed.extends.is_some(), |a| !a.ready) {
                out.unresolved.insert(id.clone());
                continue;
            }
            if listed.enabled == Some(false) {
                continue;
            }
            let own = section.providers.get(id).cloned().unwrap_or_default();
            let mut p = own.clone();
            if let Some(base) = listed
                .extends
                .as_ref()
                .and_then(|base| section.providers.get(base))
            {
                if own.command.is_none() {
                    p.command = base.command.clone();
                    p.args = [base.args.clone(), own.args].concat();
                }
                p.env = base.env.clone();
            }
            let account_env = account.map(|a| a.env.clone()).unwrap_or_default();
            if p.command.is_none()
                && p.env.is_empty()
                && own.env.is_empty()
                && account_env.is_empty()
            {
                out.host_providers.push(HostProvider {
                    instance: ProviderInstanceRef {
                        id: id.clone(),
                        label: listed.name.clone(),
                    },
                    provider: base.to_owned(),
                });
                continue;
            }
            let mut env = daemon_env.clone();
            let plugin = plugins.iter().find(|plugin| plugin.id() == base);
            let mut launch = resolve_launch(base, &p, plugin.map(|p| p.as_ref()), &mut env);
            env.extend(p.env.clone());
            if let Some(account) = account {
                for name in &account.unset_env {
                    env.remove(name);
                    p.env.remove(name);
                }
                if let Some((_, args)) = &mut launch {
                    args.extend(account.args.clone());
                }
            }
            p.env.extend(account_env);
            p.env.extend(own.env);
            env.extend(p.env.clone());
            out.environments.push(ProviderEnvironment {
                id: id.clone(),
                provider: base.to_owned(),
                label: listed.name.clone(),
                env,
                configured_env_keys: Some(p.env.into_keys().collect()),
                launch,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn usage_launch_uses_registration_without_probing_and_isolates_missing_launches() {
        struct Registration(bool);
        #[async_trait::async_trait]
        impl ProviderPlugin for Registration {
            fn id(&self) -> &str {
                "acme"
            }
            fn name(&self) -> &str {
                "Acme"
            }
            fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
                if !self.0 {
                    return vec![];
                }
                let mut launch = paseo_plugin::ProviderLaunch::new("acme-cli", &["--acp"]);
                launch.env = env(&[("STORE", "/registered")]);
                vec![launch]
            }
            async fn status(
                &self,
                _: Option<&paseo_plugin::ProviderLaunch>,
            ) -> paseo_plugin::ProviderStatus {
                panic!("usage discovery must not run status checks")
            }
        }
        let config = ConfiguredProvider::default();
        let mut vars = env(&[("HOME", "/alice")]);
        assert_eq!(
            resolve_launch("acme", &config, Some(&Registration(false)), &mut vars),
            None
        );
        assert_eq!(
            resolve_launch("acme", &config, Some(&Registration(true)), &mut vars),
            Some(("acme-cli".into(), keys(&["--acp"])))
        );
        assert_eq!(vars, env(&[("HOME", "/alice"), ("STORE", "/registered")]));
    }

    #[test]
    fn forwards_only_base_keys_and_the_sources_locator_keys() {
        let full = env(&[
            ("HOME", "/home/alice"),
            ("USER", "alice"),
            ("XDG_CONFIG_HOME", "/home/alice/.config"),
            ("CLAUDE_CONFIG_DIR", "/claude-work"),
            ("CODEX_HOME", "/codex-work"),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("MY_SECRET", "s"),
        ]);
        assert_eq!(
            select_provider_usage_env(&full, None, &keys(&["CLAUDE_CONFIG_DIR"])),
            Some(env(&[
                ("HOME", "/home/alice"),
                ("USER", "alice"),
                ("XDG_CONFIG_HOME", "/home/alice/.config"),
                ("CLAUDE_CONFIG_DIR", "/claude-work"),
            ]))
        );
        assert_eq!(
            select_provider_usage_env(&full, None, &[]),
            Some(env(&[
                ("HOME", "/home/alice"),
                ("USER", "alice"),
                ("XDG_CONFIG_HOME", "/home/alice/.config"),
            ]))
        );
    }

    #[test]
    fn a_provider_configuring_only_secrets_has_no_scope() {
        let full = env(&[
            ("HOME", "/home/alice"),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("MY_SECRET", "s"),
        ]);
        let locators = keys(&["CLAUDE_CONFIG_DIR"]);
        let configured = keys(&["ANTHROPIC_API_KEY", "MY_SECRET"]);
        assert_eq!(
            select_provider_usage_env(&full, Some(&configured), &locators),
            None
        );
        // A configured locator key, even a base one, keeps the scope.
        let configured = keys(&["ANTHROPIC_API_KEY", "HOME"]);
        assert_eq!(
            select_provider_usage_env(&full, Some(&configured), &locators),
            Some(env(&[("HOME", "/home/alice")]))
        );
        assert_eq!(select_provider_usage_env(&env(&[]), None, &locators), None);
    }
}
