//! Provider accounts: `[agents.providers.<id>]` entries that extend another provider, and the
//! accounts and edits made in the app, which live in the database. The folders, secrets and
//! provider hooks are `paseo_provider::instances`.
//!
//! App edits are not written to `config.toml`: an older daemon refuses to start on a key it does
//! not know, so a rollback would not come back up, and a rewrite would drop the user's comments.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paseo_core::{ApiError, ApiResult, Ctx, internal, lock};
use paseo_provider::acp::Launch;
use paseo_provider::instances::claude::{self, ClaudeHooks};
use paseo_provider::instances::codex::{self, CodexHooks};
use paseo_provider::instances::home::select_home;
use paseo_provider::instances::{
    InstanceError, InstanceHooks, InstancePort, InstanceResult, SettingsSnapshot, storage::valid_id,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::providers::{DISABLED_KEY, ENABLED_KEY, Provider, ProviderConfig, Providers, build};

const KEY: &str = "agents.provider_instances";

/// What the app saved for one provider, over `[agents.providers.<id>]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct AccountEdit {
    /// Another account of this built-in or plugin provider. Needed to add one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Replaces the saved values of the provider's settings form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_settings: Option<Map<String, Value>>,
}

pub(crate) type Saved = BTreeMap<String, AccountEdit>;

pub(crate) fn load(ctx: &Ctx) -> anyhow::Result<Saved> {
    Ok(match ctx.db.kv_get_now(KEY)? {
        Some(value) => serde_json::from_str(&value)?,
        None => Saved::new(),
    })
}

/// `[agents.providers]` with what the app saved on top.
pub(crate) fn merge(
    configured: &BTreeMap<String, ProviderConfig>,
    saved: &Saved,
) -> BTreeMap<String, ProviderConfig> {
    let mut out = configured.clone();
    for (id, edit) in saved.clone() {
        let entry = out.entry(id).or_default();
        entry.extends = edit.extends.or(entry.extends.take());
        entry.name = edit.name.or(entry.name.take());
        entry.description = edit.description.or(entry.description.take());
        if let Some(settings) = edit.instance_settings {
            entry.instance_settings = settings;
        }
    }
    out
}

/// What a base provider's accounts do on this host, by its id.
pub(crate) type HookSource = fn(&str) -> Option<Arc<dyn InstanceHooks>>;

pub(crate) fn system_hooks(base: &str) -> Option<Arc<dyn InstanceHooks>> {
    match base {
        "claude" => Some(Arc::new(ClaudeHooks::system())),
        "codex" => Some(Arc::new(CodexHooks::system())),
        _ => None,
    }
}

/// The folder an account selects, by its CLI's variable.
pub(crate) fn home(port: &InstancePort) -> Option<(String, String)> {
    let (variable, key) = match port.base() {
        "claude" => (claude::HOME_VARIABLE, claude::DIRECTORY_KEY),
        "codex" => (codex::HOME_VARIABLE, codex::DIRECTORY_KEY),
        _ => return None,
    };
    let home = select_home(port.env(), variable, port.directories().get(key)).path()?;
    Some((variable.to_owned(), home))
}

/// Make `launch`, which has the configured environment, start provider `id` as its account
/// (TS `applyInstanceRuntime`).
pub(crate) async fn apply(
    id: &str,
    provider: &Provider,
    launch: &mut Launch,
) -> InstanceResult<()> {
    if let Some(port) = &provider.instance {
        let runtime = port.resolve_runtime().await?;
        if !provider.is_native() && port.base() == "codex" && !runtime.args.is_empty() {
            return Err(InstanceError::configuration(format!(
                "Provider \"{id}\" signs in with an API key, which codex-acp cannot take. Use adapter = \"native\"."
            )));
        }
        for name in &runtime.unset_env {
            launch.env.remove(name);
        }
        launch.env.extend(runtime.env);
        launch.unset_env.extend(runtime.unset_env);
        launch.args.extend(runtime.args);
    }
    if provider.extends.as_deref() == Some("codex") && provider.is_native() {
        let endpoint = codex::custom_provider_args(id, &provider.name, &launch.env);
        launch.args.extend(endpoint);
    }
    Ok(())
}

/// A provider's account settings, for the app.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AccountInfo {
    pub id: String,
    pub name: String,
    /// The provider this one is another account of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Another account of it can be made.
    pub can_duplicate: bool,
    /// Made in the app, which can remove it. One in `config.toml` is removed there.
    pub removable: bool,
    /// The provider's settings form with its saved values, and which secrets are set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsSnapshot>,
    /// The line that signs this account in, to paste into a terminal on the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_in_command: Option<String>,
    /// The configured launch command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// The names in the configured `env`. Its values may be credentials.
    pub env: Vec<String>,
}

/// How an account's launch differs from its base's, for usage discovery.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AccountLaunch {
    pub id: String,
    /// `false` when it cannot start, as when its API key is missing.
    pub ready: bool,
    /// What the account adds. The value is given only for the variable that selects its folder:
    /// the others may be credentials.
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AccountList {
    pub providers: Vec<AccountInfo>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub(crate) struct AccountsPatch {
    /// Providers to add or edit. Fields left out stay as they are.
    #[serde(default)]
    pub providers: BTreeMap<String, AccountEdit>,
    /// Accounts to remove, with the folders and secrets Paseo keeps for them.
    #[serde(default)]
    pub remove: BTreeSet<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AccountSecretsParams {
    pub provider: String,
    /// A string stores a secret of the provider's settings form, null clears it.
    pub secrets: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AccountSecretsResult {
    pub provider: String,
    /// Which secrets are set.
    pub secret_status: BTreeMap<String, bool>,
}

impl Providers {
    /// The list for `saved`. A provider whose account did not change keeps its port, and with it
    /// what that already resolved.
    pub(crate) fn build_with(&self, saved: &Saved) -> anyhow::Result<BTreeMap<String, Provider>> {
        let mut list = build(&self.configured, saved, &lock(&self.plugins))?;
        let settings = merge(&self.configured, saved);
        let previous = self.current();
        for (id, provider) in &mut list {
            let base = provider.extends.as_deref().unwrap_or(id);
            // A plugin that replaces a built-in provider has accounts of its own.
            let Some(hooks) = provider.is_builtin().then(|| (self.hooks)(base)).flatten() else {
                continue;
            };
            let config = settings.get(id).cloned().unwrap_or_default();
            let (settings, env) = (config.instance_settings, config.env);
            let kept = previous
                .get(id)
                .and_then(|p| p.instance.clone())
                .filter(|port| port.is_for(base, &settings, &env));
            provider.instance = match kept {
                Some(port) => Some(port),
                None => {
                    let storage = self.accounts.clone();
                    let port = InstancePort::new(id, base, settings, env, Some(hooks), storage)?;
                    Some(port)
                }
            };
            if let Some(port) = &provider.instance {
                port.set_label(&provider.name);
            }
        }
        Ok(list)
    }

    pub(crate) async fn account_list(&self) -> AccountList {
        let list = self.current();
        let saved = lock(&self.saved).clone();
        let settings = merge(&self.configured, &saved);
        let infos = list.iter().map(|(id, provider)| {
            let config = settings.get(id).cloned().unwrap_or_default();
            let removable = provider.extends.is_some() && self.made_in_app(&saved, id);
            async move {
                let (form, sign_in) = match &provider.instance {
                    Some(port) => self.account_form(id, port).await,
                    None => (None, None),
                };
                AccountInfo {
                    id: id.clone(),
                    name: provider.name.clone(),
                    extends: provider.extends.clone(),
                    description: provider.description.clone(),
                    can_duplicate: provider.is_base() || provider.extends.is_some(),
                    removable,
                    settings: form,
                    sign_in_command: sign_in,
                    command: config
                        .command
                        .map(|command| std::iter::once(command).chain(config.args).collect()),
                    env: config.env.into_keys().collect(),
                }
            }
        });
        AccountList {
            providers: futures::future::join_all(infos).await,
        }
    }

    /// How each enabled account launches. A provider without settings of its own is left out.
    pub(crate) async fn account_launches(&self) -> Vec<AccountLaunch> {
        let list = self.current();
        let accounts = list.iter().filter_map(|(id, provider)| {
            let settled = provider
                .instance
                .as_ref()
                .is_some_and(|port| port.is_configured());
            (self.enabled(id) && (provider.extends.is_some() || settled)).then_some((id, provider))
        });
        let launches = accounts.map(|(id, provider)| async move {
            let mut out = AccountLaunch {
                id: id.clone(),
                ready: provider.error.is_none(),
                env: BTreeMap::new(),
                unset_env: vec![],
                args: vec![],
            };
            let Some(port) = &provider.instance else {
                return out;
            };
            match port.resolve_runtime().await {
                Ok(runtime) => {
                    let shown = home(port);
                    out.env = runtime
                        .env
                        .into_keys()
                        .map(|name| {
                            let value = shown.iter().find(|(variable, _)| *variable == name);
                            let value = value.map_or("(set)", |(_, path)| path).to_owned();
                            (name, value)
                        })
                        .collect();
                    out.unset_env = runtime.unset_env;
                    out.args = runtime.args;
                }
                Err(_) => out.ready = false,
            }
            out
        });
        futures::future::join_all(launches).await
    }

    async fn account_form(
        &self,
        id: &str,
        port: &InstancePort,
    ) -> (Option<SettingsSnapshot>, Option<String>) {
        let form = port.describe_settings().await.unwrap_or_else(|error| {
            tracing::warn!(provider = id, "reading the account settings: {error}");
            None
        });
        // A disabled provider prepares nothing. What keeps an enabled one from signing in is its
        // `config_error` in `provider.list`.
        let sign_in = match self.enabled(id) {
            true => port.sign_in_command().await.ok().flatten(),
            false => None,
        };
        (form, sign_in)
    }

    fn made_in_app(&self, saved: &Saved, id: &str) -> bool {
        saved.contains_key(id) && !self.configured.contains_key(id)
    }

    fn check_patch(&self, saved: &Saved, patch: &AccountsPatch) -> ApiResult<()> {
        let list = self.current();
        let refuse = |message: String| Err(ApiError::bad_request(message));
        for id in &patch.remove {
            if !list.contains_key(id) && !saved.contains_key(id) {
                return refuse(format!("unknown provider {id}"));
            }
            let account = saved.get(id).is_some_and(|edit| edit.extends.is_some());
            if !account || !self.made_in_app(saved, id) {
                return refuse(format!(
                    "provider {id} was not added in the app, so it cannot be removed here"
                ));
            }
        }
        for (id, edit) in &patch.providers {
            if edit
                .name
                .as_ref()
                .is_some_and(|name| name.trim().is_empty())
            {
                return refuse(format!("provider {id} needs a name"));
            }
            let current = list.get(id);
            let Some(extends) = &edit.extends else {
                if current.is_none() || patch.remove.contains(id) {
                    return refuse(format!("unknown provider {id}"));
                }
                continue;
            };
            if current.is_some_and(|p| p.extends.is_none()) || self.configured.contains_key(id) {
                return refuse(format!("provider {id} already exists"));
            }
            if !valid_id(id) {
                return refuse(format!(
                    "provider id {id:?} must have lowercase letters, digits and dashes, and start with a letter"
                ));
            }
            if current.is_none() && edit.name.is_none() {
                return refuse(format!("provider {id} needs a name"));
            }
            let unchanged = current.and_then(|p| p.extends.as_ref()) == Some(extends);
            if !unchanged && !list.get(extends).is_some_and(Provider::is_base) {
                return refuse(format!(
                    "Custom provider '{id}' extends unknown provider '{extends}'"
                ));
            }
        }
        Ok(())
    }

    /// Add, edit and remove accounts. Returns the providers whose running agents must stop (the
    /// removed ones, and those that became an account of something else), then the
    /// [`run_removals`] that follows.
    pub(crate) async fn patch_accounts(
        self: &Arc<Self>,
        ctx: &Ctx,
        patch: AccountsPatch,
    ) -> ApiResult<(BTreeSet<String>, Removals)> {
        let providers = self.clone();
        ctx.db
            .call(move |c| Ok(providers.patch_accounts_in(c, patch)))
            .await
            .map_err(internal)?
    }

    /// Runs on the database's own thread, so concurrent patches apply one after the other.
    fn patch_accounts_in(
        &self,
        c: &mut rusqlite::Connection,
        patch: AccountsPatch,
    ) -> ApiResult<(BTreeSet<String>, Removals)> {
        let _rebuilding = lock(&self.rebuilding);
        let mut saved = lock(&self.saved).clone();
        self.check_patch(&saved, &patch)?;
        let previous = self.current();
        for id in &patch.remove {
            saved.remove(id);
        }
        for (id, mut edit) in patch.providers {
            if let (Some(settings), Some(extends)) = (
                &mut edit.instance_settings,
                edit.extends
                    .clone()
                    .or_else(|| previous.get(&id)?.extends.clone())
                    .or_else(|| Some(id.clone())),
            ) && let Some(hooks) = (self.hooks)(&extends)
            {
                // Secrets have a store of their own and are never saved with the settings.
                for field in hooks.fields() {
                    if field.kind == paseo_provider::instances::fields::FieldKind::Secret {
                        settings.remove(&field.key);
                    }
                }
            }
            let entry = saved.entry(id).or_default();
            entry.extends = edit.extends.or(entry.extends.take());
            entry.name = edit
                .name
                .map(|name| name.trim().to_owned())
                .or(entry.name.take());
            entry.description = edit.description.or(entry.description.take());
            entry.instance_settings = edit.instance_settings.or(entry.instance_settings.take());
        }
        let list = self
            .build_with(&saved)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        let base = |list: &BTreeMap<String, Provider>, id: &str| {
            list.get(id).map(|p| p.extends.clone().unwrap_or(id.into()))
        };
        let gone: BTreeSet<String> = previous
            .keys()
            .chain(&patch.remove)
            .filter(|id| patch.remove.contains(*id) || base(&previous, id) != base(&list, id))
            .cloned()
            .collect();
        let mut disabled = lock(&self.disabled);
        let mut enabled = lock(&self.enabled);
        let (mut next_off, mut next_on) = (disabled.clone(), enabled.clone());
        for id in &patch.remove {
            next_off.remove(id);
            next_on.remove(id);
        }
        persist(c, &saved, &gone, &next_off, &next_on).map_err(internal)?;
        let mut removals = vec![];
        for id in &gone {
            // Before the replacement can be used, so that it waits for the removal.
            let port = match previous.get(id).and_then(|p| p.instance.clone()) {
                Some(port) => Ok(port),
                // Nothing runs its hooks, as when a plugin took its base over.
                None => self.saved_state(id, &previous),
            };
            match port.and_then(|port| port.retire()) {
                Ok(removal) => removals.push((id.clone(), removal)),
                Err(error) => tracing::warn!(provider = id, "retiring the account: {error}"),
            }
            lock(&self.cache).remove(id);
        }
        (*disabled, *enabled) = (next_off, next_on);
        *lock(&self.saved) = saved;
        *lock(&self.list) = Arc::new(list);
        Ok((gone, removals))
    }

    fn saved_state(
        &self,
        id: &str,
        previous: &BTreeMap<String, Provider>,
    ) -> InstanceResult<InstancePort> {
        let base = previous.get(id).and_then(|p| p.extends.clone());
        let (base, storage) = (base.unwrap_or_else(|| id.into()), self.accounts.clone());
        InstancePort::new(id, &base, Map::new(), BTreeMap::new(), None, storage)
    }

    pub(crate) async fn set_account_secrets(
        &self,
        p: AccountSecretsParams,
    ) -> ApiResult<AccountSecretsResult> {
        let port = match self.current().get(&p.provider) {
            None => {
                return Err(ApiError::bad_request(format!(
                    "unknown provider {}",
                    p.provider
                )));
            }
            Some(provider) => provider.instance.clone(),
        };
        let Some(port) = port else {
            return Err(ApiError::bad_request(format!(
                "provider {} has no settings",
                p.provider
            )));
        };
        let secret_status = port
            .set_secrets(&p.secrets)
            .await
            .map_err(|error| match error {
                InstanceError::Configuration(message) => ApiError::unavailable(message),
                InstanceError::Failed(message) => ApiError::bad_request(message),
            })?;
        Ok(AccountSecretsResult {
            provider: p.provider,
            secret_status,
        })
    }
}

type Removals = Vec<(String, paseo_provider::instances::port::Removal)>;

/// Delete what Paseo keeps for removed accounts, once their agents have stopped.
pub(crate) async fn run_removals(removals: Removals) {
    futures::future::join_all(removals.into_iter().map(|(id, removal)| async move {
        if let Err(error) = removal.run().await {
            tracing::warn!(provider = id, "removing the provider account: {error}");
        }
    }))
    .await;
}

fn persist(
    c: &mut rusqlite::Connection,
    saved: &Saved,
    gone: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
    enabled: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let tx = c.transaction()?;
    for (key, value) in [
        (KEY, serde_json::to_string(saved)?),
        (DISABLED_KEY, serde_json::to_string(disabled)?),
        (ENABLED_KEY, serde_json::to_string(enabled)?),
    ] {
        tx.execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
            [key, &value],
        )?;
    }
    for id in gone {
        tx.execute("DELETE FROM provider_cache WHERE provider = ?1", [id])?;
    }
    Ok(tx.commit()?)
}

#[cfg(test)]
#[path = "instances_tests.rs"]
mod tests;
