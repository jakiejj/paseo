//! One configured instance: storage, ownership and sequencing over the provider's hooks. A port
//! of `provider-instances/index.ts`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use paseo_core::lock;
use serde_json::{Map, Value};

use super::fields::{
    ConfigField, FieldKind, SettingsSnapshot, missing_required_secrets, missing_secrets_message,
    public_settings, visible_secrets,
};
use super::home::{DirectoryChoice, DirectoryMode, ResolvedDirectory, resolve_choice};
use super::sign_in::format_command;
use super::storage::{InstanceState, InstanceStorage, OwnedState, Retirement};
use super::{InstanceContext, InstanceError, InstanceHooks, InstanceResult, ResolvedInstance};

/// What the instance adds to a launch. `env` ends with the user's own configured `env`, so that
/// wins over what the provider resolved. The launcher layers it over what the launch inherits:
/// the process environment and the base provider's settings, then `unset_env`, then `env`.
#[derive(Clone, PartialEq, Eq)]
pub struct InstanceRuntime {
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub args: Vec<String>,
}

struct ResolvedRuntime {
    runtime: InstanceRuntime,
    resolved: ResolvedInstance,
    /// What this was resolved with.
    ctx: InstanceContext,
}

type Attempt = Shared<BoxFuture<'static, InstanceResult<Arc<ResolvedRuntime>>>>;

#[derive(Default)]
struct Pending {
    /// Moves on every secret change; what started under an earlier one is stale.
    version: u64,
    attempt: Option<Attempt>,
}

struct Inner {
    id: String,
    label: Mutex<String>,
    base: String,
    settings: Map<String, Value>,
    env: BTreeMap<String, String>,
    hooks: Option<Arc<dyn InstanceHooks>>,
    storage: Arc<InstanceStorage>,
    managed_dir: String,
    /// Claimed on first use: building a port must not displace the one in service for this id.
    state: OnceLock<InstanceState>,
    pending: Mutex<Pending>,
    /// Preparations write files, one at a time, so the newest secrets are the last ones written.
    preparing: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct InstancePort(Arc<Inner>);

impl InstancePort {
    /// `settings` and `env` are the instance's saved configuration. Without `hooks` it only adds
    /// `env`. Errs on an invalid id.
    pub fn new(
        id: &str,
        base: &str,
        settings: Map<String, Value>,
        env: BTreeMap<String, String>,
        hooks: Option<Arc<dyn InstanceHooks>>,
        storage: Arc<InstanceStorage>,
    ) -> InstanceResult<Self> {
        let managed_dir = storage.directory_path(id)?.to_string_lossy().into_owned();
        Ok(Self(Arc::new(Inner {
            id: id.to_owned(),
            label: Mutex::new(id.to_owned()),
            base: base.to_owned(),
            settings,
            env,
            hooks,
            storage,
            managed_dir,
            state: OnceLock::new(),
            pending: Mutex::default(),
            preparing: tokio::sync::Mutex::new(()),
        })))
    }

    /// Whether this port was built from the same base and saved configuration.
    pub fn is_for(
        &self,
        base: &str,
        settings: &Map<String, Value>,
        env: &BTreeMap<String, String>,
    ) -> bool {
        self.0.base == base && self.0.settings == *settings && self.0.env == *env
    }

    /// The provider's name as settings show it, for messages. A rename keeps the port.
    pub fn set_label(&self, label: &str) {
        *lock(&self.0.label) = label.to_owned();
    }

    pub fn base(&self) -> &str {
        &self.0.base
    }

    /// Whether the user saved any of its settings.
    pub fn is_configured(&self) -> bool {
        !self.0.settings.is_empty()
    }

    /// The instance's own configured `env`.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.0.env
    }

    /// The directories the saved settings choose. One that is not valid is left out, so it can
    /// be repaired in Settings.
    pub fn directories(&self) -> BTreeMap<String, ResolvedDirectory> {
        let saved = self.0.saved_settings();
        self.0
            .directory_choices(&saved)
            .filter_map(|(key, choice)| Some((key, resolve_choice(choice?, &self.0.managed_dir))))
            .collect()
    }

    /// Resolve how the instance launches. Runs once and is shared by every caller until a secret
    /// changes, and never answers with what was resolved for replaced secrets; a failure is not
    /// remembered.
    pub async fn resolve_runtime(&self) -> InstanceResult<InstanceRuntime> {
        Ok(self.0.resolve_current().await?.runtime.clone())
    }

    /// The line a user pastes into a terminal to sign this instance in, when the provider has
    /// one. A command that would carry a secret is never offered.
    pub async fn sign_in_command(&self) -> InstanceResult<Option<String>> {
        let Some(hooks) = &self.0.hooks else {
            return Ok(None);
        };
        let _work = self.0.state()?.track();
        let found = self.0.resolve_current().await?;
        let Some(argv) = hooks.sign_in_command(&found.ctx, &found.resolved).await? else {
            return Ok(None);
        };
        // The secrets the launch was resolved with, so what it carries is what gets looked for.
        let carries_secret = argv.iter().any(|entry| {
            let mut secrets = found.ctx.secrets.values().filter(|s| !s.is_empty());
            secrets.any(|secret| entry.contains(secret.as_str()))
        });
        Ok((!carries_secret)
            .then(|| format_command(&argv, cfg!(windows)))
            .flatten())
    }

    /// What a client needs to edit this instance. `None` when the provider declares no settings.
    pub async fn describe_settings(&self) -> InstanceResult<Option<SettingsSnapshot>> {
        let Some(hooks) = &self.0.hooks else {
            return Ok(None);
        };
        let fields = hooks.fields();
        let secret_status = self.0.state()?.secret_status(&secret_keys(&fields)).await?;
        let has_directory = fields.iter().any(|f| f.kind == FieldKind::Directory);
        Ok(Some(SettingsSnapshot {
            managed_dir_path: has_directory.then(|| self.0.managed_dir.clone()),
            values: public_settings(&fields, &self.0.settings),
            fields,
            secret_status,
        }))
    }

    /// Store (string) or clear (`None`) secrets of declared secret fields. Returns which are set.
    pub async fn set_secrets(
        &self,
        updates: &BTreeMap<String, Option<String>>,
    ) -> InstanceResult<BTreeMap<String, bool>> {
        let keys = secret_keys(&self.0.fields());
        let unknown: Vec<&str> = updates
            .keys()
            .filter(|key| !keys.contains(key))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Err(InstanceError::Failed(format!(
                "Provider \"{}\" has no secret fields named: {}.",
                self.0.id,
                unknown.join(", ")
            )));
        }
        let state = self.0.state()?;
        let _work = state.track();
        state.set_secrets(updates).await?;
        {
            let mut pending = lock(&self.0.pending);
            pending.version += 1;
            pending.attempt = None;
        }
        state.secret_status(&keys).await
    }

    /// Retire the instance: it launches nothing from here on, and a replacement under the same id
    /// waits for the returned removal. Run that: it calls the provider's cleanup, then deletes the
    /// directory and the secrets.
    pub fn retire(&self) -> InstanceResult<Removal> {
        // Read before the retirement starts: a launch that begins later must not hold it up.
        let in_flight = lock(&self.0.pending).attempt.clone();
        Ok(Removal {
            retirement: self.0.state()?.retire()?,
            in_flight,
            port: self.0.clone(),
        })
    }
}

/// See [`InstancePort::retire`].
pub struct Removal {
    retirement: Retirement,
    in_flight: Option<Attempt>,
    port: Arc<Inner>,
}

impl Removal {
    pub async fn run(self) -> InstanceResult<()> {
        let (port, in_flight) = (self.port, self.in_flight);
        self.retirement
            .run(|owned| async move {
                let result = port.run_cleanup(in_flight, owned).await;
                lock(&port.pending).attempt = None;
                result
            })
            .await
    }
}

fn secret_keys(fields: &[ConfigField]) -> Vec<String> {
    fields
        .iter()
        .filter(|f| f.kind == FieldKind::Secret)
        .map(|f| f.key.clone())
        .collect()
}

impl Inner {
    fn fields(&self) -> Vec<ConfigField> {
        self.hooks.as_ref().map_or(vec![], |hooks| hooks.fields())
    }

    fn state(&self) -> InstanceResult<&InstanceState> {
        if let Some(state) = self.state.get() {
            return Ok(state);
        }
        // Serialized: a second claim would replace the first.
        let _pending = lock(&self.pending);
        if self.state.get().is_none() {
            let state = self.storage.for_instance(&self.id, &self.base)?;
            let _ = self.state.set(state);
        }
        self.state
            .get()
            .ok_or_else(|| InstanceError::Failed("no provider instance state".into()))
    }

    /// Secrets reach hooks only through the context, so one saved in the settings is ignored.
    fn saved_settings(&self) -> Map<String, Value> {
        let secrets = secret_keys(&self.fields());
        self.settings
            .iter()
            .filter(|(key, _)| !secrets.contains(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    fn directory_choices<'a>(
        &self,
        settings: &'a Map<String, Value>,
    ) -> impl Iterator<Item = (String, Option<DirectoryChoice>)> + 'a {
        self.fields()
            .into_iter()
            .filter(|f| f.kind == FieldKind::Directory)
            .filter_map(|f| {
                let choice = DirectoryChoice::parse(settings.get(&f.key)?);
                Some((f.key, choice))
            })
    }

    fn context_for(&self, stored: &BTreeMap<String, String>) -> InstanceResult<InstanceContext> {
        let saved = self.saved_settings();
        let (settings, secrets) = match &self.hooks {
            None => (saved, BTreeMap::new()),
            Some(hooks) => {
                let settings = hooks.parse_settings(&saved).map_err(|invalid| {
                    InstanceError::configuration(format!(
                        "Provider \"{}\" has invalid settings: {invalid}",
                        self.id
                    ))
                })?;
                let secrets = visible_secrets(&hooks.fields(), &settings, stored);
                (settings, secrets)
            }
        };
        let directories = self
            .directory_choices(&settings)
            .map(|(key, choice)| {
                let Some(choice) = choice else {
                    return Err(InstanceError::configuration(format!(
                        "Provider \"{}\" has an invalid directory setting \"{key}\".",
                        self.id
                    )));
                };
                Ok((key, resolve_choice(choice, &self.managed_dir)))
            })
            .collect::<InstanceResult<_>>()?;
        Ok(InstanceContext {
            id: self.id.clone(),
            directories,
            settings,
            secrets,
            env: self.env.clone(),
        })
    }

    fn assert_launchable(&self, ctx: &InstanceContext) -> InstanceResult<()> {
        let missing = missing_required_secrets(&self.fields(), &ctx.settings, &ctx.secrets);
        if missing.is_empty() {
            return Ok(());
        }
        Err(InstanceError::configuration(missing_secrets_message(
            &lock(&self.label),
            &missing,
        )))
    }

    async fn resolve(&self, started_at: u64) -> InstanceResult<Arc<ResolvedRuntime>> {
        let state = self.state()?;
        let ctx = self.context_for(&state.read_secrets().await?)?;
        self.assert_launchable(&ctx)?;
        state.assert_not_retired()?;
        let managed = |dir: &ResolvedDirectory| dir.mode == DirectoryMode::Managed;
        if ctx.directories.values().any(managed) {
            state.ensure_directory().await?;
        }
        let resolved = match &self.hooks {
            Some(hooks) => hooks.resolve(&ctx).await?,
            None => ResolvedInstance::default(),
        };
        if let Some(hooks) = &self.hooks {
            let _turn = self.preparing.lock().await;
            state.assert_not_retired()?;
            let current = lock(&self.pending).version == started_at;
            if current {
                hooks.prepare(&ctx).await?;
            }
        }
        let mut env = resolved.env.clone();
        env.extend(self.env.clone());
        let runtime = InstanceRuntime {
            env,
            unset_env: resolved.unset_env.clone(),
            args: resolved.args.clone(),
        };
        Ok(Arc::new(ResolvedRuntime {
            runtime,
            resolved,
            ctx,
        }))
    }

    /// The attempt every caller shares, with the version it runs under. It runs to its end even
    /// when nobody waits, so a preparation is never cut short.
    fn resolve_once(self: &Arc<Self>) -> InstanceResult<(u64, Attempt)> {
        let state = self.state()?;
        state.assert_not_retired()?;
        let mut pending = lock(&self.pending);
        let version = pending.version;
        if let Some(attempt) = &pending.attempt {
            return Ok((version, attempt.clone()));
        }
        let (port, work) = (self.clone(), state.track());
        let task = tokio::spawn(async move {
            let _work = work;
            let result = port.resolve(version).await;
            if result.is_err() {
                // Not remembered, unless a newer attempt already took its place.
                let mut pending = lock(&port.pending);
                if pending.version == version {
                    pending.attempt = None;
                }
            }
            result
        });
        let attempt = async move {
            task.await
                .unwrap_or_else(|error| Err(InstanceError::Failed(error.to_string())))
        }
        .boxed()
        .shared();
        pending.attempt = Some(attempt.clone());
        Ok((version, attempt))
    }

    /// Resolve for the secrets stored now: an answer a secret change overtook is discarded.
    async fn resolve_current(self: &Arc<Self>) -> InstanceResult<Arc<ResolvedRuntime>> {
        loop {
            let (started_at, attempt) = self.resolve_once()?;
            let result = attempt.await;
            if lock(&self.pending).version == started_at {
                return result;
            }
        }
    }

    /// Run the provider's cleanup with what this instance owns. State recorded under another
    /// provider is not this instance's: the hook never sees its secrets or directory.
    async fn run_cleanup(
        &self,
        in_flight: Option<Attempt>,
        owned: OwnedState,
    ) -> InstanceResult<()> {
        let Some(hooks) = &self.hooks else {
            return Ok(());
        };
        let Some(stored) = owned.read_secrets()? else {
            return Ok(());
        };
        let mut ctx = self.context_for(&stored)?;
        // A managed selection can have failed exclusive creation over a user-owned folder.
        let managed_dir = owned.owns_directory()?.then_some(self.managed_dir.as_str());
        if managed_dir.is_none() {
            ctx.directories
                .retain(|_, dir| dir.mode == DirectoryMode::Custom);
        }
        // Cleanup also runs for an instance that can no longer launch, such as one whose required
        // key was cleared: its resolve hook is not run, and cleanup gets an empty result.
        let resolved = match in_flight {
            Some(attempt) => attempt.await.map(|found| found.resolved.clone()),
            None => match self.assert_launchable(&ctx) {
                Ok(()) => hooks.resolve(&ctx).await,
                Err(error) => Err(error),
            },
        };
        hooks
            .cleanup(&ctx, managed_dir, &resolved.unwrap_or_default())
            .await
    }
}

#[cfg(all(test, unix))]
#[path = "port_tests.rs"]
mod tests;
