//! Provider instances: several accounts of one provider, each with its own sign-in folder,
//! credentials and endpoint. A port of `packages/server/src/server/agent/provider-instances`.
//!
//! [`port::InstancePort`] is one configured instance. It owns sequencing; [`storage`] owns the
//! files under the daemon home, and a provider's [`InstanceHooks`] say what a launch adds.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Map, Value};

pub mod claude;
pub mod codex;
pub mod fields;
pub mod home;
pub mod links;
pub mod port;
pub mod secrets;
pub mod settings;
pub mod sign_in;
pub mod storage;

#[cfg(all(test, unix))]
mod hook_tests;

pub use fields::{ConfigField, SettingsSnapshot};
pub use home::{DirectoryMode, ResolvedDirectory};
pub use port::{InstancePort, InstanceRuntime};
pub use storage::InstanceStorage;

/// Why an instance could not do what was asked. Never carries a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceError {
    /// The instance cannot launch until the user fixes its configuration
    /// (`ProviderInstanceConfigurationError`).
    Configuration(String),
    Failed(String),
}

pub type InstanceResult<T> = Result<T, InstanceError>;

impl InstanceError {
    pub fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration(message.into())
    }
}

impl std::fmt::Display for InstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Configuration(message) | Self::Failed(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for InstanceError {}

impl From<std::io::Error> for InstanceError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// What a provider's hooks see (`ProviderInstanceContext`).
#[derive(Clone)]
pub struct InstanceContext {
    pub id: String,
    /// The value of each chosen directory field.
    pub directories: BTreeMap<String, ResolvedDirectory>,
    /// The saved settings as the provider's schema accepts them, defaults included.
    pub settings: Map<String, Value>,
    /// Only the secrets of visible fields.
    pub secrets: BTreeMap<String, String>,
    /// The instance's own configured `env`.
    pub env: BTreeMap<String, String>,
}

/// What the provider adds to a launch (`ResolvedProviderInstance`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ResolvedInstance {
    pub env: BTreeMap<String, String>,
    /// Removed from the inherited environment before `env` applies.
    pub unset_env: Vec<String>,
    pub args: Vec<String>,
}

/// A provider's settings form and what it does with it (`ProviderInstanceHooks`).
#[async_trait]
pub trait InstanceHooks: Send + Sync {
    fn fields(&self) -> Vec<ConfigField>;

    /// Validate the saved settings and fill in defaults. The error names the field.
    fn parse_settings(&self, settings: &Map<String, Value>) -> Result<Map<String, Value>, String>;

    async fn resolve(&self, ctx: &InstanceContext) -> InstanceResult<ResolvedInstance>;

    /// Write what the launch needs into a managed directory.
    async fn prepare(&self, _ctx: &InstanceContext) -> InstanceResult<()> {
        Ok(())
    }

    /// The command that signs the instance in, with leading `NAME=value` entries.
    async fn sign_in_command(
        &self,
        _ctx: &InstanceContext,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<Option<Vec<String>>> {
        Ok(None)
    }

    /// Delete what the instance owns outside its directory. `managed_dir` is set only when Paseo
    /// created the directory, whatever the settings now select.
    async fn cleanup(
        &self,
        _ctx: &InstanceContext,
        _managed_dir: Option<&str>,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<()> {
        Ok(())
    }
}

/// `String.prototype.trim`: JavaScript's whitespace, which has U+FEFF and lacks U+0085.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}
